// The fault catalogue of /faults/ (Pierre, 2026-12-03: the site shows every
// fault of moonpool). The families of three enums come from the code:
// `NetworkFault`, `StorageFault` and `RebootKind`. `NOTES` adds, by hand, the
// real failure a family models and the class of bug it finds. A variant with
// no note fails the build, so a new fault is on the site when it merges.
// `MORE` holds the faults that are not a variant of these enums: each names a
// symbol and its file, and the build fails when the symbol is gone.
import { repoFile } from "./source.mjs";
import { variantDocs } from "./rustdoc.mjs";

/** The real failure each family models, and the class of bug it finds. */
export const NOTES = {
  // NetworkFault
  Clog: ["A congested link: the data comes late, not never.", "A timeout that fires on a healthy peer. A retry that sends a request two times."],
  Partition: ["A cut between machines, also in one direction only.", "Split brain. A leader that serves without its quorum."],
  BitFlip: ["Damage on the wire that the checksum of TCP does not see.", "A message that is trusted without a checksum of its own."],
  RandomClose: ["A connection that is reset or closed in the middle of a request.", "A request that is lost at the reconnect. A request that is applied two times."],
  ConnectFailure: ["A peer that refuses a connection, or a connect that hangs until it times out.", "A start or a reconnect with no timeout and no backoff."],
  ClockDrift: ["The clock that the code reads runs ahead of the clock that fires its timers.", "A lease or a deadline that compares a timer with the clock."],
  BuggifiedDelay: ["A timer that fires late, as on a loaded machine.", "An order of events that is correct only when each timer is on time."],
  PairLatency: ["One slow path between two machines.", "A slow peer that holds a quorum round back. A timeout that is tuned for the fast path."],
  BlackHole: ["A connection that stays open and delivers nothing: a half-open connection, a dead middlebox.", "A wait with no timeout. A peer that is believed alive with no heartbeat."],
  // StorageFault
  Corruption: ["Bit rot and bad sectors.", "A record that is read without a checksum."],
  Eio: ["A disk that reports an I/O error.", "An error path that goes on as if the write landed."],
  Misdirect: ["Firmware that reads or writes the wrong sector.", "A checksum that does not cover the position of its record."],
  PhantomWrite: ["A lost write: the disk says yes and stores nothing.", "Data that is trusted with no read back and no chain of checksums."],
  SyncFailure: ["A sync that reports an error. The data stays dirty, so a new sync can still write it.", "A sync result that is not checked: data that is acknowledged as durable and is not."],
  ShortTransfer: ["A read or a write that moves fewer bytes than asked.", "A caller that takes one read or one write for the whole buffer, with no loop."],
  DirEntryLoss: ["A new or renamed file that is gone after a crash: its directory was not synced.", "A create or a rename with no sync of the directory."],
  CrashDamage: ["Power loss: each sector written after the last sync is kept, lost or torn.", "A recovery that trusts data it did not sync. A torn record that is read as a whole one."],
  Degradation: ["A disk that stalls, or one that becomes slow.", "A timeout or a queue that is correct only on a fast disk."],
  DiskFailure: ["A disk that dies: no operation returns.", "A wait on I/O with no timeout. A replica that keeps a role it cannot do."],
  DroppedMutationDiscard: ["A write, a sync or a change of length that the code stopped waiting for, and that never reaches the device.", "Code that cancels an operation and then counts on it. Without this family the operation lands, which finds the opposite bug: code that takes a cancelled write as not written."],
  WritebackError: ["fsyncgate: a writeback fails, the kernel marks the pages clean and reports the error one time, and a new sync succeeds.", "A sync that is tried again after an error, with its success taken as proof that the data is durable."],
  // RebootKind
  Graceful: ["A deploy or a planned restart.", "A shutdown path that loses the work in flight."],
  Crash: ["A power cut: the memory is gone, and the disk goes through the crash model.", "State that is only in memory. A reply that is sent before the sync."],
  KillKeepCache: ["A killed process on a machine that stays up: the page cache survives.", "A restart that reads back bytes it did not sync and acknowledges them as durable."],
  CrashAndWipe: ["A machine that is replaced: its disk is empty.", "A replica that comes back empty and answers as if it remembered."],
};

/** `CamelCase` as the words of a card title: `BlackHole` is "black hole". */
export const words = (name) => name.replace(/([a-z0-9])([A-Z])/g, "$1 $2").toLowerCase();

/**
 * The faults that are not a variant of the three enums, by group:
 * `[title, symbol, file, models, finds]`.
 */
export const MORE = {
  disk: [
    ["disk full", "pub fn set_disk_capacity", "crates/moonpool-sim/src/runner/fault_injector.rs", "A disk with no space left: a write that grows a file fails.", "A write path that takes free space as given. A node that cannot start because it cannot write."],
    ["lost synced write", "pub barrier_violation_probability", "crates/moonpool-sim/src/storage/config.rs", "A disk that loses data after it said that the data was safe. Off by default: you turn it on.", "Code that has one copy only of the data it must keep."],
  ],
  machines: [
    ["outage", "Outage {", "crates/moonpool-sim/src/runner/config.rs", "A whole zone loses power at one instant. Each machine comes back at its own time.", "A system that starts well machine by machine, and not all at once."],
    ["self crash", "pub fn crash_self", "crates/moonpool-sim/src/runner/context.rs", "A process that stops itself, as on a fatal error.", "A restart path that the tests never take."],
    ["reboot at a named moment", "macro_rules! hint", "crates/moonpool-buggify/src/lib.rs", "A crash at the moment that the code names as dangerous, for example between a write and its sync.", "A window of a few instructions that a random crash almost never hits."],
  ],
  time: [
    ["clocks", "Clocks(ChaosMode)", "crates/moonpool-sim/src/runner/config.rs", "Each machine has its own clock, and it runs fast or slow.", "A lease or an order of events that trusts two clocks to agree."],
    ["cpu time", "Cpu(ChaosMode)", "crates/moonpool-sim/src/runner/config.rs", "Work takes time on the one core of a machine.", "A busy loop that starves a heartbeat. A timeout that is correct only on an idle machine."],
    ["slow cpu", "pub cpu: bool", "crates/moonpool-sim/src/runner/gray_failure.rs", "A machine that is alive and slow: its CPU does less work.", "A slow node that no failure detector removes."],
    ["slow disk", "pub disk: bool", "crates/moonpool-sim/src/runner/gray_failure.rs", "A machine that is alive and slow: its disk answers late.", "A quorum that waits for its slowest disk."],
    ["slow network", "pub network: bool", "crates/moonpool-sim/src/runner/gray_failure.rs", "A machine that is alive and slow: its messages come late.", "A leader that keeps its role and serves nobody in time."],
  ],
};

/**
 * The faults that the transfer of the engine can show, by the name of their
 * variant: `STRIKES` of crates/moonpool-wasm-demo/src/strike.rs. A card of
 * such a fault has a button that runs seeds in the browser until the fault
 * strikes.
 */
export function strikes(text = repoFile("crates/moonpool-wasm-demo/src/strike.rs")) {
  const from = text.indexOf("pub const STRIKES");
  if (from < 0) throw new Error("no `pub const STRIKES` in strike.rs");
  const to = text.indexOf("\n];", from);
  if (to < 0) throw new Error("`STRIKES` of strike.rs does not end");
  const list = text.slice(from, to);
  return [...list.matchAll(/(?:strike\(\s*|fault:\s*)"([A-Za-z]+)"/g)].map((m) => m[1]);
}

function family(variant, live) {
  const note = NOTES[variant.name];
  if (!note) throw new Error(`${variant.name}: no entry in NOTES (src/lib/faults.mjs)`);
  return { id: words(variant.name).replace(/ /g, "-"), name: words(variant.name), models: note[0], finds: note[1], strike: live.includes(variant.name) ? variant.name : null };
}

function more(key) {
  return MORE[key].map(([name, symbol, file, models, finds]) => {
    if (!repoFile(file).includes(symbol)) throw new Error(`${name}: no "${symbol}" in ${file} (MORE of src/lib/faults.mjs)`);
    return { id: name.replace(/ /g, "-"), name, models, finds };
  });
}

/** The groups of the catalogue, by the place where a fault strikes, each with its faults. */
export function catalogue() {
  const live = strikes();
  const variants = (file, type) => variantDocs(repoFile(file), type).map((v) => family(v, live));
  const groups = groupsOf(variants);
  const shown = groups.flatMap((g) => g.faults.map((f) => f.strike)).filter(Boolean);
  const lost = live.filter((s) => !shown.includes(s));
  if (lost.length) throw new Error(`STRIKES names faults with no card: ${lost.join(", ")}`);
  if (shown.length !== live.length) throw new Error("a fault of STRIKES has two cards: two enums share a variant name");
  return groups;
}

function groupsOf(variants) {
  return [
    { key: "network", name: "Network", faults: variants("crates/moonpool-sim/src/network/config.rs", "NetworkFault") },
    { key: "disk", name: "Disk", faults: [...variants("crates/moonpool-sim/src/storage/config.rs", "StorageFault"), ...more("disk")] },
    { key: "machines", name: "Machines", faults: [...variants("crates/moonpool-sim/src/runner/process.rs", "RebootKind"), ...more("machines")] },
    { key: "time", name: "Time and CPU", faults: more("time") },
  ];
}

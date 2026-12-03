// The fault catalogue of /faults/ (Pierre, 2026-12-03: the site shows the
// faults of moonpool). The families come from the code: the variants of
// `NetworkFault`, `StorageFault` and `RebootKind`. What a family does comes
// from the table of the Guide's fault reference (network, storage) or from
// the doc comment of the variant (reboots). `NOTES` adds, by hand, the real
// failure a family models and the class of bug it finds. A variant with no
// row or no note fails the build, so a new fault is on the site when it
// merges.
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

/** `CamelCase` as the `snake_case` name the fault events and the masks use. */
export const snake = (name) => name.replace(/([a-z0-9])([A-Z])/g, "$1_$2").toLowerCase();

/** The "What happens" cell of each row of a fault table of the reference, by variant. */
export function referenceRows(markdown, heading) {
  const at = markdown.indexOf(`## ${heading}`);
  if (at < 0) throw new Error(`no "## ${heading}" in the fault reference`);
  const next = markdown.indexOf("\n## ", at + 1);
  const rows = {};
  const what = (line) => line.split("|").map((c) => c.trim());
  const lines = markdown.slice(at, next < 0 ? undefined : next).split("\n").filter((l) => l.startsWith("|"));
  const col = what(lines[0] ?? "").indexOf("What happens");
  if (col < 0) throw new Error(`no "What happens" column under "## ${heading}"`);
  for (const line of lines.slice(1)) {
    const cells = what(line);
    const name = /^`(\w+)`$/.exec(cells[1] ?? "");
    if (name) rows[name[1]] = cells[col];
  }
  return rows;
}

function family(variant, what, alone) {
  const note = NOTES[variant.name];
  if (!note) throw new Error(`${variant.name}: no entry in NOTES (src/lib/faults.mjs)`);
  if (!what) throw new Error(`${variant.name}: no row in book/src/appendix/04-fault-reference.md`);
  return { variant: variant.name, name: snake(variant.name), what, models: note[0], finds: note[1], alone };
}

/** The surfaces of the catalogue, each with its families in the order of the code. */
export function catalogue() {
  const reference = repoFile("book/src/appendix/04-fault-reference.md");
  const network = referenceRows(reference, "Network Faults");
  const storage = referenceRows(reference, "Storage Faults");
  const firstParagraph = (doc) => doc.split("\n\n")[0].replace(/\s+/g, " ").replace(/\[`([^`\]]+)`\]\([^)]*\)/g, "`$1`");
  return [
    {
      key: "network", name: "Network", type: "NetworkFault", page: "faults/network/",
      families: variantDocs(repoFile("crates/moonpool-sim/src/network/config.rs"), "NetworkFault")
        .map((v) => family(v, network[v.name], `faults/network/?only=${snake(v.name)}`)),
    },
    {
      key: "storage", name: "Storage", type: "StorageFault", page: "faults/storage/",
      families: variantDocs(repoFile("crates/moonpool-sim/src/storage/config.rs"), "StorageFault").map((v) => family(v, storage[v.name])),
    },
    {
      key: "processes", name: "Processes", type: "RebootKind", page: "faults/reboots/",
      families: variantDocs(repoFile("crates/moonpool-sim/src/runner/process.rs"), "RebootKind").map((v) => family(v, firstParagraph(v.doc))),
    },
  ];
}

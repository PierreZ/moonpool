// The extras (Pierre, 2026-12-03: a section with the rpc, the walk and the
// journal; then the tla; the hyper adapter after a check of the site). An extra is a crate that is built on the simulator, or beside
// it, and that you can use alone. Each has one page, which answers one
// question: its title. The top bar, the index of the section and the pager
// of a page read this list.
import { moonpoolReadmeCrates } from "./source.mjs";

export const EXTRAS = [
  { name: "RPC", crate: "moonpool-rpc", path: "extras/rpc/", chapter: "part4-networking/02-rpc.html", title: "No reply. Did the call run?", line: "Typed calls where each error says what it proves." },
  { name: "Journal", crate: "moonpool-journal", path: "extras/journal/", chapter: "part5-building-on-top/08-journal.html", title: "A bad checksum. Crash or rot?", line: "A write-ahead log that names its damage." },
  { name: "Walk", crate: "moonpool-walk", path: "extras/walk/", chapter: "part5-building-on-top/09-walk.html", title: "Test the protocol before the I/O.", line: "A seeded schedule over pure state machines. No simulator." },
  { name: "TLA+", crate: "moonpool-tla", path: "extras/tla/", chapter: "part3-building/35-trace-checking.html", title: "The run passed. Does the spec allow it?", line: "The events of a run, followed by TLC on your TLA+ spec." },
  { name: "hyper", crate: "moonpool-hyper", path: "extras/hyper/", chapter: "part4-integration/08-hyper-stack.html", title: "Your gRPC server, in the simulation.", line: "hyper, tonic and axum on the providers. No Tokio runtime inside." },
];

/** A page of the extras and the pages before and after it. */
export function extraStop(path) {
  const i = EXTRAS.findIndex((e) => e.path === path);
  if (i < 0) throw new Error(`${path} is not a page of EXTRAS (src/lib/extras.mjs)`);
  return { stop: EXTRAS[i], prev: EXTRAS[i - 1], next: EXTRAS[i + 1] };
}

/** The extras whose crate is not in the "Extras" table of the README: none, or the build fails. */
export function unknownExtras(crates = moonpoolReadmeCrates()) {
  return EXTRAS.filter((e) => !crates.some((c) => c.name === e.crate && c.group === "extras")).map((e) => e.crate);
}

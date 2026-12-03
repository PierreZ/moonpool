// The extras (Pierre, 2026-12-03): the crates that are built on moonpool or
// work beside it, and are not the simulator. One entry per subject, in the
// order of the page. `path` is set when the extra has its own page in depth;
// `chapter` is its first chapter of the book (a file of book/src/): the link of an
// extra with no page, and a chapter that its page must list.
export const EXTRAS = [
  { name: "moonpool-journal, byte by byte", crate: "moonpool-journal", kind: "built", path: "extras/journal/", chapter: "part5-building-on-top/08-journal.md", line: "The CLSTORE journal: its files, its records, its two commit protocols and how recovery tells a crash from corruption." },
  { name: "moonpool-rpc, call by call", crate: "moonpool-rpc", kind: "built", path: "extras/rpc/", chapter: "part4-networking/02-rpc.md", line: "Typed RPC between dynamic endpoints: its frames, its call rules, admission and security." },
  { name: "moonpool-walk", crate: "moonpool-walk", kind: "built", chapter: "part5-building-on-top/09-walk.md", line: "A seeded random walk over a sans-I/O state machine: deliver, drop, duplicate, reorder, crash and restart, with no simulator." },
  { name: "moonpool-tla", crate: "moonpool-tla", kind: "built", chapter: "part3-building/35-trace-checking.md", line: "The events of a run as a TLA+ module, and TLC as the judge: a run checked against a specification. The simulator uses it to write the trace." },
  { name: "moonpool-hyper", crate: "moonpool-hyper", kind: "integration", chapter: "part4-integration/08-hyper-stack.md", line: "hyper 1.x, tonic and axum on the providers: HTTP/2 and gRPC in a simulation." },
  { name: "moonpool-prometheus", crate: "moonpool-prometheus", kind: "integration", chapter: "part3-building/25-metrics.md", line: "Your Prometheus metrics in the report of a simulation." },
];

/** The groups of the extras page, in order. */
export const EXTRA_KINDS = [
  { kind: "built", name: "Libraries", line: "They use the providers, test a protocol with no simulator, or check a run against a specification." },
  { kind: "integration", name: "Integrations", line: "Adapters between moonpool and a library that you use." },
];

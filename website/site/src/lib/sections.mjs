// The three sections of the site and their pages (Pierre, 2026-12-03: the
// site shows the technology and the faults of moonpool; an example never
// names a page). The section indexes, the home page and the layout of a
// page (src/layouts/Technique.astro) read this list. `path` is set when the
// page exists: nothing links to a page that does not.
export const SECTIONS = [
  {
    key: "simulation",
    name: "Simulation",
    path: "simulation/",
    line: "How a run becomes exact, and why the same code ships.",
    lede: "moonpool runs your system in one thread, on a simulated network, disk and clock. One seed gives one exact run, and the code under test is the code you ship.",
    pages: [
      { name: "One thread, one clock, one seed", path: "simulation/determinism/", line: "Run a seed twice and compare the two runs." },
      { name: "Same code in production and simulation", path: "simulation/same-code/", line: "One function, two sets of providers." },
      { name: "Simulated time", path: "simulation/time/", line: "A wait takes no real time: the clock jumps to the next event." },
    ],
  },
  {
    key: "faults",
    name: "Faults",
    path: "faults/",
    line: "What moonpool does to your system while it runs.",
    lede: "While your system runs, moonpool breaks the network, the disk and the processes under it. The seed decides when each fault starts and where it strikes, and the same seed decides the same again.",
    pages: [
      { name: "Network faults", path: "faults/network/", line: "Cut a link, clog it, close a connection." },
      { name: "Storage faults", path: "faults/storage/", line: "What a crash does to each sector after the last sync." },
      { name: "Reboots", path: "faults/reboots/", line: "A process starts again with fresh memory." },
      { name: "Swarm testing", path: "faults/swarm/", line: "Each seed draws its own set of faults." },
      { name: "Faults inside your code", path: "faults/in-your-code/", line: "The code names where it can break." },
    ],
  },
  {
    key: "bugs",
    name: "Bug finding",
    path: "bugs/",
    line: "How a run becomes a found bug, and then a fix.",
    lede: "A fault finds nothing alone. Assertions say what must never happen and what must happen at least one time, the explorer goes after the states that plain seeds do not reach, and a red seed replays until the bug is fixed.",
    pages: [
      { name: "Invariants", path: "bugs/invariants/", line: "A property of the whole system, checked after each step." },
      { name: "Assertions that must fire", path: "bugs/assertions/", line: "The coverage fills seed after seed." },
      { name: "Timeline exploration", path: "bugs/exploration/", line: "The run forks at each discovery." },
      { name: "From a red seed to the bug", path: "bugs/replay/", line: "Replay, then walk back to the first wrong event." },
    ],
  },
];

/** The section of a page, and the pages before and after it there. */
export function placeOf(path) {
  for (const section of SECTIONS) {
    const i = section.pages.findIndex((p) => p.path === path);
    if (i >= 0) return { section, prev: section.pages[i - 1], next: section.pages[i + 1] };
  }
  throw new Error(`${path} is not a page of SECTIONS (src/lib/sections.mjs)`);
}

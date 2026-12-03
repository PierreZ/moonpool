// The sections of the site, in the order of the top bar (Pierre, 2026-12-03:
// the technology and the faults first): Simulation, Faults, Bug finding
// (src/lib/sections.mjs), with Start in front, then Playground, Reference,
// Extras. The book has no entry: each chapter is in one of these places
// (src/lib/places.mjs). The crate list is a page of Extras. A section
// that has no page yet has no link; the change that adds the page adds its link.
export const NAV = [
  { name: "Start", path: "start/" },
  { name: "Simulation", path: "simulation/" },
  { name: "Faults", path: "faults/" },
  { name: "Bug finding", path: "bugs/" },
  { name: "Playground", path: "playground/" },
  { name: "Reference", path: "reference/" },
  { name: "Extras", path: "extras/" },
] as const;

export const REPO = "https://github.com/PierreZ/moonpool";

/** A link inside the site, with the base path in front. */
export function url(path = ""): string {
  const base = import.meta.env.BASE_URL.replace(/\/?$/, "/");
  return base + path.replace(/^\//, "");
}

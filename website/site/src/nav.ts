// The top bar (Pierre, 2026-12-03): the five pages of the tour, in the order
// a reader who is new to simulation takes them (src/lib/tour.mjs), then the
// fault catalogue, the extras (src/lib/extras.mjs) and the documentation. The book has no entry of its own: it
// is behind Docs, with its own sidebar.
import { TOUR } from "./lib/tour.mjs";

export const NAV = [
  ...TOUR.map((t: { name: string; path: string }) => ({ name: t.name, path: t.path })),
  { name: "Faults", path: "faults/" },
  { name: "Extras", path: "extras/" },
  { name: "Docs", path: "docs/" },
];

export const REPO = "https://github.com/PierreZ/moonpool";

/** A link inside the site, with the base path in front. */
export function url(path = ""): string {
  const base = import.meta.env.BASE_URL.replace(/\/?$/, "/");
  return base + path.replace(/^\//, "");
}

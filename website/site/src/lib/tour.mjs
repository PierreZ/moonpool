// The tour: the five pages that take a reader who is new to simulation from
// the idea to the search for rare bugs (Pierre, 2026-12-03). Each page
// answers one question, which is its title. The top bar, the home page and
// the pager of a page read this list.
export const TOUR = [
  { name: "Simulation", path: "simulation/", title: "What is simulation?", line: "Your code, in a world that you control." },
  { name: "How it works", path: "how-it-works/", title: "Everything is a wait.", line: "When each task waits, the clock jumps." },
  { name: "Providers", path: "providers/", title: "Write the code once.", line: "Six traits between your code and the system." },
  { name: "Your own fake", path: "fakes/", title: "Write a fake. It is easier than you think.", line: "Simulate the things that are yours." },
  { name: "Guide the search", path: "search/", title: "Random is not enough.", line: "Your code tells the simulator where to look." },
];

/** A page of the tour, its number from 1, and the pages before and after it. */
export function tourStop(path) {
  const i = TOUR.findIndex((t) => t.path === path);
  if (i < 0) throw new Error(`${path} is not a page of TOUR (src/lib/tour.mjs)`);
  return { stop: TOUR[i], number: i + 1, prev: TOUR[i - 1], next: TOUR[i + 1] };
}

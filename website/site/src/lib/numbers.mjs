// The numbers of the pages (site rebuild, step 6): what each fault surface
// changes over the same seeds. A Rust test writes each file of
// src/runs/numbers/ (crates/moonpool-wasm-demo/tests/site_numbers.rs); no
// figure of a page is typed by hand.
import { readFileSync } from "node:fs";
import { ROOT } from "./book.mjs";

/** One file of the numbers, by name ("network", "determinism"). */
export function numbers(name) {
  return JSON.parse(readFileSync(`${ROOT}website/site/src/runs/numbers/${name}.json`, "utf8"));
}

/** `1234` -> `"1,234"`. */
export function count(n) {
  return n.toLocaleString("en-US");
}

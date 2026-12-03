// The book behind Docs (Pierre, 2026-12-03: the book is one link, with its
// own navigation). Each chapter of book/src/SUMMARY.md keeps its address, and
// SUMMARY.md stays the one source of the order and of the parts.
import { chapters, GUIDE_INDEX, pathOf } from "./book.mjs";

/** The pages of Docs that are not chapters. */
export const DOCS_PAGES = [
  { title: "Docs", path: "docs/" },
  { title: "Quick start", path: "docs/quick-start/" },
];

/** The chapters that have a page, in the order of SUMMARY.md. */
export function bookChapters(list = chapters()) {
  return list.filter((c) => !GUIDE_INDEX.includes(c.file));
}

/** The chapters before and after a chapter. */
export function neighbours(file, list = bookChapters()) {
  const i = list.findIndex((c) => c.file === file);
  if (i < 0) throw new Error(`${file} is not a chapter of SUMMARY.md`);
  return { prev: list[i - 1], next: list[i + 1] };
}

/**
 * The sidebar of the book: its parts in order, each with its chapters as a tree.
 * @returns {{ part: string, chapters: { title: string, path: string, children: any[] }[] }[]}
 */
export function shelf(list = bookChapters()) {
  const parts = [];
  for (const c of list) {
    if (!parts.length || parts.at(-1).part !== c.part) parts.push({ part: c.part, chapters: [] });
    let level = parts.at(-1).chapters;
    for (let d = 0; d < c.depth && level.length; d++) level = level.at(-1).children;
    level.push({ title: c.title, path: pathOf(c.file), children: [] });
  }
  return parts;
}

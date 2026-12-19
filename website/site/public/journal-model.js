// The journal page (/extras/journal/), as drawings. Each run comes from the
// engine (crates/moonpool-wasm-demo/src/journal.rs): the real moonpool-journal
// on the simulated disk. This file only places what the run holds; no rule
// of the journal is here.

const esc = (v) => String(v).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
const KIB = (n) => `${Math.round(n / 1024)} KiB`;

/** The pairs of a snapshot, oldest first: `{ pair, data, hint }` sizes in bytes. */
export function pairsOf(snapshot) {
  const pairs = new Map();
  for (const f of snapshot.files) {
    if (f.pair === null || f.pair === undefined) continue;
    const p = pairs.get(f.pair) ?? { pair: f.pair, data: 0, hint: 0 };
    p[f.kind] = f.bytes;
    pairs.set(f.pair, p);
  }
  return [...pairs.values()].sort((a, b) => a.pair - b.pair);
}

const same = (a, b) => a.pair === b.pair && a.entry[0] === b.entry[0];

/**
 * The entries in the files of a snapshot: every entry that a commit wrote or
 * that a merge copied, in a pair that is still there, and whether the keydir
 * points at it.
 */
export function entriesOf(run, snapshot) {
  const kept = new Set(pairsOf(snapshot).map((p) => p.pair));
  const all = run.writes.filter((w) => kept.has(w.pair));
  for (const k of snapshot.keydir) if (!all.some((w) => same(w, k))) all.push(k);
  return all.map((w) => ({ ...w, live: snapshot.keydir.some((k) => same(k, w)) }));
}

const W = 420;
const LEFT = 34;
const BAR = 15;
const PAIR = 58;

/** The two files of each pair as bars, the entries on them; the scale is shared by the two snapshots. */
export function filesSvg(run, snapshot) {
  const scale = Math.max(...[run.before, run.merge.after].flatMap((s) => pairsOf(s).map((p) => p.data)), 1);
  const x = (b) => LEFT + (b / scale) * (W - LEFT - 4);
  const pairs = pairsOf(snapshot);
  const entries = entriesOf(run, snapshot);
  const out = [];
  pairs.forEach((p, i) => {
    const top = i * PAIR;
    const data = top + 6;
    const hint = data + BAR + 3;
    out.push(`<text class="mu small" x="0" y="${top + 2}">pair ${p.pair}</text>`);
    out.push(`<text class="mu small" x="0" y="${data + 11}">data</text>`);
    out.push(`<text class="mu small" x="0" y="${hint + 9}">hint</text>`);
    out.push(`<rect class="bx" x="${LEFT}" y="${data}" width="${(x(p.data) - LEFT).toFixed(1)}" height="${BAR}" />`);
    out.push(`<rect class="bx" x="${LEFT}" y="${hint}" width="${(x(p.hint) - LEFT).toFixed(1)}" height="${BAR - 4}" />`);
    for (const e of entries.filter((e) => e.pair === p.pair)) {
      const x0 = x(e.entry[0]);
      const w = Math.max(1.5, x(e.entry[1]) - x0 - 0.8);
      const cls = e.live ? "jl" : "jd";
      out.push(`<rect class="${cls}" x="${x0.toFixed(1)}" y="${data}" width="${w.toFixed(1)}" height="${BAR}"><title>position ${e.position}, version ${e.version}${e.live ? "" : " (dead)"}</title></rect>`);
      if (w > (e.position > 9 ? 14 : 10)) out.push(`<text class="${e.live ? "jt" : "mu"} small" x="${(x0 + w / 2).toFixed(1)}" y="${data + 11}" text-anchor="middle">${e.position}</text>`);
      out.push(`<rect class="${cls}" x="${x(e.hint[0]).toFixed(1)}" y="${hint}" width="2" height="${BAR - 4}" />`);
    }
  });
  const key = pairs.length * PAIR + 4;
  out.push(`<rect class="jl" x="0" y="${key - 8}" width="10" height="10" /><text class="small" x="14" y="${key + 1}">live: the keydir points here</text>`);
  out.push(`<rect class="jd" x="210" y="${key - 8}" width="10" height="10" /><text class="small" x="224" y="${key + 1}">dead: overwritten</text>`);
  return { width: W, height: key + 6, body: out.join("") };
}

/** One sentence under a drawing of the files. */
export function filesSay(run, snapshot) {
  const pairs = pairsOf(snapshot);
  const entries = entriesOf(run, snapshot);
  const live = entries.filter((e) => e.live).length;
  const bytes = pairs.reduce((n, p) => n + p.data + p.hint, 0);
  return `${pairs.length} ${pairs.length === 1 ? "pair" : "pairs"} of files, ${KIB(bytes)}. ${entries.length} entries, ${live} live: the keydir points at them.`;
}

function figure(svg, label) {
  return `<svg viewBox="0 -8 ${svg.width} ${svg.height + 8}" role="img" aria-label="${esc(label)}">${svg.body}</svg>`;
}

/** The text of each live part of the page, by its `data-journal` name. */
export function journalHtml(run) {
  const { merge, crash, rot, twins } = run;
  const before = filesSvg(run, run.before);
  const after = filesSvg(run, merge.after);
  const chips = crash.positions
    .map((p) => `<li><code>${p}</code></li>`)
    .join("");
  const crashStep = crash.acknowledged
    ? `The commit returned after ${crash.events} disk events. Then the machine crashes.`
    : `The machine crashes after ${crash.events} disk ${crash.events === 1 ? "event" : "events"} of the commit. The commit had not returned.`;
  const rebuiltSay = crash.rebuilt
    ? ` No hint record was written, but every entry read back whole: the open kept the batch and wrote its ${crash.rebuilt} hint records.`
    : "";
  const crashSay =
    crash.verdict === "refused"
      ? `The open refused: ${esc(crash.open_error)}.`
      : `After the open, ${crash.found} of ${crash.positions.length} positions hold version ${crash.version}: the batch is <strong class="${crash.verdict === "half" ? "j-bad" : "j-ok"}">${esc(crash.verdict)}</strong>.${rebuiltSay}`;
  const notRun = "<p class=\"j-step\">Not run: the open after the crash refused.</p>";
  const rotSay = rot.named
    ? `The read says: <q>${esc(rot.read)}</q>, with the id of version ${rot.version}.`
    : `The read says: <q>${esc(rot.read)}</q>.`;
  const scrubSay = rot.after_read === "corrupt" && !rot.scrub_damaged.includes(rot.position)
    ? `The journal now holds position ${rot.position} as corrupt, so a scrub pass does not report it again.`
    : rot.scrub_damaged.includes(rot.position)
      ? `A scrub pass reports position ${rot.position} again.`
      : "The journal does not hold the position as corrupt.";
  const hintFix = twins.hints_rewritten
    ? "The open rebuilt the hint record from its entry and wrote it back."
    : twins.scrub_hints_repaired
      ? "The open rebuilt the hint record from its entry, in memory. A scrub pass wrote it back."
      : twins.rebuilt
        ? "The open rebuilt the hint record from its entry, in memory. The scrub left it for the next open: a torn rewrite of its block could lose more."
        : "The open did not rebuild the hint record.";
  return {
    seed: String(run.seed),
    before: figure(before, filesSay(run, run.before)),
    beforeSay: esc(filesSay(run, run.before)),
    after: figure(after, filesSay(run, merge.after)),
    afterSay: esc(
      `The merge copied ${merge.copied} live ${merge.copied === 1 ? "entry" : "entries"} forward and deleted ${merge.pairs_removed} ${merge.pairs_removed === 1 ? "pair" : "pairs"}. ${filesSay(run, merge.after)}`,
    ),
    crash: `<p class="j-step">The batch writes positions</p><ul class="j-chips">${chips}</ul><p class="j-step"><span class="j-ft">⚡</span> ${crashStep}</p><p class="j-say">${crashSay}</p>`,
    rot: crash.verdict === "refused" ? notRun : `<p class="j-step"><span class="j-ft">⚡</span> One bit of position ${rot.position} flips: byte ${rot.byte} of <code>${esc(rot.file)}</code>, in batch ${rot.batch}.</p><p class="j-step">A log that cuts at the first bad checksum loses the ${rot.later_batches} batches after it.</p><p class="j-say">${rotSay} ${scrubSay} ${rot.others_read ? "The other entries read back." : "Another entry did not read back."}</p><p class="j-step">${rot.repaired ? `<span class="j-ok">✓</span> The entry is written again, as a peer would send it, and the read returns it.` : "The entry is written again, and the read still fails."}</p>`,
    twins: crash.verdict === "refused" ? notRun : `<p class="j-step"><span class="j-ft">⚡</span> One bit of the hint record of position ${twins.position} flips (byte ${twins.hint_byte} of <code>${esc(twins.hint_file)}</code>), and one bit of the first metainfo copy (byte ${twins.meta_byte}).</p><p class="j-say">${twins.meta_repaired ? `<span class="j-ok">✓</span> The open rewrote the metainfo copy from its twin.` : "The open did not repair the metainfo."} ${hintFix}</p><p class="j-step">${twins.all_read ? `<span class="j-ok">✓</span> Every live position reads back its last version.` : "Some position did not read back."}</p>`,
  };
}

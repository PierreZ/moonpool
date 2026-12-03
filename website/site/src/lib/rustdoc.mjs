// What the pages read from the Rust code beyond a plain excerpt: the
// variants of an enum with their doc comments (the fault catalogue).

/** The index of the brace that closes the one at `open`. */
function closing(text, open) {
  let depth = 0;
  for (let i = open; i < text.length; i++) {
    if (text[i] === "{") depth++;
    if (text[i] === "}" && --depth === 0) return i;
  }
  throw new Error("a block does not close");
}

/**
 * The variants of `enum Name` with their doc comments, in order:
 * `{ name, doc, fields, value }`, where `fields` holds the doc of each named
 * field and `value` is the discriminant of `Name = 3` (undefined without one).
 */
export function variantDocs(text, name) {
  const at = text.search(new RegExp(`enum ${name} \\{`));
  if (at < 0) throw new Error(`no enum ${name}`);
  const open = text.indexOf("{", at);
  const body = text.slice(open + 1, closing(text, open));
  const out = [];
  let doc = [];
  let depth = 0;
  let current;
  for (const line of body.split("\n")) {
    const d = /^\s*\/\/\/ ?(.*)$/.exec(line);
    if (d) {
      doc.push(d[1]);
      continue;
    }
    if (depth === 0) {
      const v = /^\s*([A-Z]\w*)\b(?:\s*=\s*(\d+))?/.exec(line);
      if (v) {
        current = { name: v[1], doc: doc.join("\n").trim(), fields: {}, value: v[2] === undefined ? undefined : Number(v[2]) };
        out.push(current);
      }
    } else {
      const f = /^\s*(\w+):/.exec(line);
      if (f && current && doc.length) current.fields[f[1]] = doc.join(" ").trim();
    }
    depth += (line.match(/\{/g) ?? []).length - (line.match(/\}/g) ?? []).length;
    if (!/^\s*#\[/.test(line)) doc = [];
  }
  return out;
}

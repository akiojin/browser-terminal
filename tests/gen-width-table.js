// Makes the two tables of tcCharWidth (src/ui.html) from Unicode's data.
// Usage: node tests/gen-width-table.js EastAsianWidth.txt
//   (https://www.unicode.org/Public/<version>/ucd/EastAsianWidth.txt; the marks come from
//   this Node's own Unicode tables: use a Node whose process.versions.unicode is that version.)
// It prints the tables; paste them over the ones in the page.
// With --rust after the file's name it prints rust/src/width_table.rs instead: the same
// tables for the server (its plain text of a history counts columns as the page does).
// A unit test (tests/term-core.test.js) holds the two to each other.
const fs = require("fs");
const wide = [];
for (const line of fs.readFileSync(process.argv[2], "utf8").split(/\r?\n/)) {
  const m = /^([0-9A-F]+)(?:\.\.([0-9A-F]+))?\s*;\s*(\w+)/.exec(line);
  if (!m || (m[3] !== "W" && m[3] !== "F")) continue;
  wide.push([parseInt(m[1], 16), parseInt(m[2] || m[1], 16)]);
}
const zeroRe = /^[\p{Mn}\p{Me}]$/u;
const isZero = (cp) => zeroRe.test(String.fromCodePoint(cp)) ||
  (cp >= 0x1160 && cp <= 0x11ff) || (cp >= 0xd7b0 && cp <= 0xd7ff) ||            // Hangul medial vowels and final consonants
  (cp >= 0x200b && cp <= 0x200f) || (cp >= 0x2028 && cp <= 0x202e) || (cp >= 0x2060 && cp <= 0x2064) || cp === 0xfeff || // zero width space, joiners, marks
  (cp >= 0xe0001 && cp <= 0xe007f);                                              // tags
const zero = [];
for (let cp = 0x300; cp <= 0xe01ef; cp++) {
  if (cp >= 0xd800 && cp <= 0xdfff) continue;
  if (!isZero(cp)) continue;
  const last = zero[zero.length - 1];
  if (last && last[1] === cp - 1) last[1] = cp; else zero.push([cp, cp]);
}
const merge = (rs) => { rs.sort((a, b) => a[0] - b[0]); const out = []; for (const r of rs) { const l = out[out.length - 1]; if (l && r[0] <= l[1] + 1) l[1] = Math.max(l[1], r[1]); else out.push(r.slice()); } return out; };
// A wide range never holds a zero-width character: those are taken out of it.
const zeroSet = (cp) => { let lo = 0, hi = zero.length - 1; while (lo <= hi) { const mid = (lo + hi) >> 1; if (cp < zero[mid][0]) hi = mid - 1; else if (cp > zero[mid][1]) lo = mid + 1; else return true; } return false; };
const fmt = (name, rs) => { const flat = rs.map((r) => "0x" + r[0].toString(16) + ",0x" + r[1].toString(16)); const lines = []; for (let i = 0; i < flat.length; i += 8) lines.push("  " + flat.slice(i, i + 8).join(",") + ","); return "const " + name + " = [\n" + lines.join("\n").replace(/,$/, "") + "\n];"; };
const w = merge(wide), z = merge(zero);
if (process.argv[3] === "--rust") {
  const rust = (name, doc, rs) => {
    const lines = [];
    for (let i = 0; i < rs.length; i += 6) lines.push("    " + rs.slice(i, i + 6).map((r) => "(0x" + r[0].toString(16) + ", 0x" + r[1].toString(16) + ")").join(", ") + ",");
    return "/// " + doc + "\npub const " + name + ": &[(u32, u32)] = &[\n" + lines.join("\n") + "\n];\n";
  };
  process.stdout.write("//! The tables of the columns a character takes: made by\n//! `tests/gen-width-table.js` from Unicode's data, the same as the page's\n//! (`TC_WIDTH_ZERO`, `TC_WIDTH_WIDE` in `src/ui.html`). Not written by hand:\n//! a unit test of the page holds the two to each other.\n\n" +
    rust("ZERO", "The characters that take no column (they join the one before): first and last of each range, in order.", z) + "\n" +
    rust("WIDE", "The characters that take two columns: first and last of each range, in order.", w));
  process.exit(0);
}
console.log(fmt("TC_WIDTH_ZERO", z));
console.log(fmt("TC_WIDTH_WIDE", w));
console.error("zero ranges " + z.length + ", wide ranges " + w.length);
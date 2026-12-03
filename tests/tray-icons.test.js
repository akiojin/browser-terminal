// Tests for the committed tray icon assets (assets/tray-icon*.png /
// .ico, produced by scripts/generate-tray-icons.js). The point is to
// pin the platform conventions so they cannot silently regress:
//
//   - macOS (tray-icon-macos.png) is a template image: 36x36 px
//     (@2x for the 18x18 pt the Swift helper sets), RGB black
//     everywhere and the artwork — the ">_" glyph inside a
//     rounded-rectangle frame — carried by the alpha channel only,
//     with anti-aliased (partial-alpha) edges. The helper marks it
//     isTemplate = true; any colour in the RGB channels or a fully
//     transparent image would break the menu bar appearance.
//   - The colour icon (tray-icon.png, Linux/systray2) and the
//     Windows .ico stay colour: the glyph is green on a dark square,
//     fully opaque.
//
// The PNG decoder here only understands what our own generator
// emits (8-bit RGBA, filter "none" rows) — enough to audit the
// committed assets; run the generator to refresh them.
const fs = require("fs");
const path = require("path");
const zlib = require("zlib");

let failures = 0;
function eq(actual, expected, name) {
  if (actual === expected) console.log("PASS: " + name);
  else { failures++; console.log("FAIL: " + name + "\n  expected: " + JSON.stringify(expected) + "\n  actual:   " + JSON.stringify(actual)); }
}
function ok(cond, name) { eq(!!cond, true, name); }

function decodePng(file) {
  const buf = fs.readFileSync(file);
  let off = 8;
  let width = 0;
  let height = 0;
  const idat = [];
  while (off < buf.length) {
    const len = buf.readUInt32BE(off);
    const type = buf.toString("ascii", off + 4, off + 8);
    const data = buf.subarray(off + 8, off + 8 + len);
    if (type === "IHDR") { width = data.readUInt32BE(0); height = data.readUInt32BE(4); }
    if (type === "IDAT") idat.push(data);
    off += 12 + len;
  }
  const raw = zlib.inflateSync(Buffer.concat(idat));
  const px = Buffer.alloc(width * height * 4);
  for (let y = 0; y < height; y++) {
    const row = y * (width * 4 + 1);
    if (raw[row] !== 0) throw new Error("unexpected PNG filter " + raw[row]);
    raw.copy(px, y * width * 4, row + 1, row + 1 + width * 4);
  }
  return { width, height, px };
}

const assets = path.join(__dirname, "..", "assets");

// --- macOS template icon -------------------------------------------------------
{
  const { width, height, px } = decodePng(path.join(assets, "tray-icon-macos.png"));
  eq(width, 36, "macos icon: 36 px wide (@2x for 18 pt)");
  eq(height, 36, "macos icon: 36 px high");
  let nonBlack = 0;
  let opaque = 0;
  let partial = 0;
  let transparent = 0;
  for (let i = 0; i < px.length; i += 4) {
    if (px[i] !== 0 || px[i + 1] !== 0 || px[i + 2] !== 0) nonBlack++;
    if (px[i + 3] === 255) opaque++;
    else if (px[i + 3] === 0) transparent++;
    else partial++;
  }
  eq(nonBlack, 0, "macos icon: RGB is black everywhere (template image)");
  ok(opaque > 0, "macos icon: glyph has fully opaque pixels");
  ok(partial > 0, "macos icon: glyph edges are anti-aliased (partial alpha)");
  ok(transparent > 0, "macos icon: background is transparent");

  // The rounded frame around the glyph: all four edge midpoints are
  // opaque (the outline is present and unbroken), the corners are
  // cut away (transparent, i.e. rounded rather than square), and
  // the interior away from the glyph stays transparent (an outline,
  // not a filled square).
  const alpha = (x, y) => px[(y * width + x) * 4 + 3];
  eq(alpha(18, 2), 255, "macos icon: frame top edge present");
  eq(alpha(18, 33), 255, "macos icon: frame bottom edge present");
  eq(alpha(2, 18), 255, "macos icon: frame left edge present");
  eq(alpha(33, 18), 255, "macos icon: frame right edge present");
  eq(alpha(2, 2), 0, "macos icon: frame corner is rounded (cut away)");
  eq(alpha(18, 10), 0, "macos icon: frame interior is transparent (outline only)");
}

// --- colour icon + ICO stay colour ----------------------------------------------
{
  const { width, height, px } = decodePng(path.join(assets, "tray-icon.png"));
  eq(width, 32, "colour icon: 32 px wide");
  eq(height, 32, "colour icon: 32 px high");
  let transparent = 0;
  let greenGlyph = 0;
  for (let i = 0; i < px.length; i += 4) {
    if (px[i + 3] === 0) transparent++;
    if (px[i + 1] > 150 && px[i] < 150) greenGlyph++; // the green ">_" glyph
  }
  eq(transparent, 0, "colour icon: fully opaque (dark square)");
  ok(greenGlyph > 0, "colour icon: green glyph present");

  const ico = fs.readFileSync(path.join(assets, "tray-icon.ico"));
  eq(ico.readUInt16LE(2), 1, "ico: type is icon");
  eq(ico.readUInt16LE(4), 1, "ico: one image entry");
  eq(ico.subarray(ico.readUInt32LE(18)).equals(fs.readFileSync(path.join(assets, "tray-icon.png"))), true,
    "ico: embeds the colour PNG");
}

// --- update-badge variants ---------------------------------------------------------
{
  // macOS template badge: same template rules (RGB black, alpha
  // artwork), plus a solid disc in the top-right with the "!"
  // knocked out of it (transparent pixels inside the disc area).
  const base = decodePng(path.join(assets, "tray-icon-macos.png"));
  const badged = decodePng(path.join(assets, "tray-icon-macos-update.png"));
  eq(badged.width, 36, "macos badge icon: 36 px wide");
  let nonBlack = 0;
  for (let i = 0; i < badged.px.length; i += 4) {
    if (badged.px[i] !== 0 || badged.px[i + 1] !== 0 || badged.px[i + 2] !== 0) nonBlack++;
  }
  eq(nonBlack, 0, "macos badge icon: RGB is black everywhere (template image)");
  const aB = (x, y) => badged.px[(y * badged.width + x) * 4 + 3];
  const aBase = (x, y) => base.px[(y * base.width + x) * 4 + 3];
  // Badge centre is around (27, 9) at 36 px: the disc's left part is
  // solid there while the base icon is transparent at that spot.
  ok(aB(23, 9) === 255 && aBase(23, 9) === 0, "macos badge icon: solid disc appears in the top-right");
  // The knocked-out bang: some pixel inside the disc is transparent
  // in the badged icon.
  let hole = 0;
  for (let y = 4; y <= 14; y++) for (let x = 24; x <= 30; x++) if (aB(x, y) === 0) hole++;
  ok(hole > 0, "macos badge icon: the bang is knocked out of the disc");

  // Colour badge: opaque, with orange disc pixels the base lacks.
  const cBase = decodePng(path.join(assets, "tray-icon.png"));
  const cBadged = decodePng(path.join(assets, "tray-icon-update.png"));
  eq(cBadged.width, 32, "colour badge icon: 32 px wide");
  const isOrange = (px, i) => px[i] > 200 && px[i + 1] >= 80 && px[i + 1] <= 180 && px[i + 2] < 80 && px[i + 3] === 255;
  let orangeBase = 0;
  let orangeBadged = 0;
  let whiteBang = 0;
  for (let i = 0; i < cBase.px.length; i += 4) if (isOrange(cBase.px, i)) orangeBase++;
  for (let i = 0; i < cBadged.px.length; i += 4) {
    if (isOrange(cBadged.px, i)) orangeBadged++;
    if (cBadged.px[i] === 255 && cBadged.px[i + 1] === 255 && cBadged.px[i + 2] === 255) whiteBang++;
  }
  eq(orangeBase, 0, "colour icon: base has no orange (badge colour is unique)");
  ok(orangeBadged > 20, "colour badge icon: orange disc present");
  ok(whiteBang > 0, "colour badge icon: white bang present");

  const ico = fs.readFileSync(path.join(assets, "tray-icon-update.ico"));
  eq(ico.readUInt16LE(2), 1, "badge ico: type is icon");
  eq(ico.subarray(ico.readUInt32LE(18)).equals(fs.readFileSync(path.join(assets, "tray-icon-update.png"))), true,
    "badge ico: embeds the badged colour PNG");
}

console.log(failures === 0 ? "\nALL TRAY-ICON TESTS PASSED" : "\n" + failures + " TRAY-ICON TEST(S) FAILED");
process.exit(failures === 0 ? 0 : 1);

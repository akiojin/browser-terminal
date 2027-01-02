// The recorded state of a terminal (BT-009 FR-51/52), held to the page's own
// terminal. rust/src/supervisor/terminal.rs follows a session's output with
// the rules of TermCore in src/ui.html; the cases here are read by both.
//
//   node tests/terminal-state.test.js            check TermCore against the cases
//   node tests/terminal-state.test.js --write    make them anew from TermCore, then
//     (in rust/) BT_WRITE_CASES=1 cargo test --lib supervisor::terminal
//   node tests/terminal-state.test.js --fuzz SEED COUNT DIR   more of them, for
//     (in rust/) BT_FUZZ_CASES=DIR cargo test --release --lib supervisor::terminal
//
// When this fails because the page's terminal has learned something: teach it
// to the Rust side, add it to the state (another version), then --write.
"use strict";
const fs = require("fs");
const path = require("path");
const { createHash } = require("crypto");
const assert = require("assert");

const root = path.join(__dirname, "..");
const html = fs.readFileSync(path.join(root, "src", "ui.html"), "utf8");
const src = html.slice(html.indexOf("/* === TERM-CORE-BEGIN === */"), html.indexOf("/* === TERM-CORE-END === */"));
const TermCore = new Function(src + "\nreturn TermCore;")();
const at = (name) => path.join(root, "rust", "src", "supervisor", "terminal", name);

// --- the state, as Rust writes it (state.rs) --------------------------------
// Every field TermCore has is one of these. In the state:
const STATE = ("cols rows grid altGrid altActive keepScreen cx cy wrapPending style saved altSaved scrollTop scrollBottom " +
  "insertMode wrapMode originMode cursorShape cursorBlink focusReport appKeypad tabStops appCursor cursorVisible bracketedPaste " +
  "syncUpdate mouseModes g0 g1 gl link lastCell lastChar").split(" ");
// Only the history's, or this page's own: the replay brings them, or the page sets them.
const PAGE = ("scrollback scrollbackLimit termFg termBg bells syncClosed lastCellRow sbFolds sbAdded sbDropped sbEpoch histMarks " +
  "histBroken histOldest fed whole rowVer replayGuard onResponse onClipboard onImageRefused onCellSize " +
  "printed escapes").split(" ");
// Where a sequence stands. The state is taken where none is begun.
const PARSER = "state escBuf csiPrefix csiInter oscBuf oscMax oscOver".split(" ");

function dump(t) {
  assert.strictEqual(t.state, "ground");
  for (const row of [...t.grid, ...(t.altGrid || []), ...(t.grid.resizeTail || [])]) row.forEach((c, x) => {
    // The second half of a wide character is drawn as the first.
    if (c.w === 0) assert(x > 0 && row[x - 1].w === 2 && c.t === "" && sgr(c.s) === sgr(row[x - 1].s) && c.l === row[x - 1].l, "half a character");
  });
  return t.stateNow();
}
const sgr = (s) => JSON.stringify([s.fg, s.bg, ...["bold", "dim", "italic", "underline", "blink", "reverse", "conceal", "strike"].map((k) => !!s[k])]);
const digest = (state) => createHash("sha256").update(JSON.stringify(state)).digest("hex");

// --- running a case ---------------------------------------------------------
// A step is output (text, or { hex }), or another size [columns, rows].
const bytesOf = (step) => (typeof step === "string" ? Buffer.from(step, "utf8") : Buffer.from(step.hex, "hex"));
function run(c, cut) {
  const t = new TermCore(c.size[0], c.size[1]);
  if (c.cell) t.onCellSize = () => c.cell;
  const decoder = new TextDecoder("utf-8");
  let fed = [], safe = 0;
  const feed = (bytes) => {
    if (!bytes.length) return;
    t.feed(decoder.decode(bytes, { stream: true }));
    fed.push(bytes);
  };
  for (const step of c.steps) {
    if (Array.isArray(step)) { t.resize(step[0], step[1]); continue; }
    const bytes = bytesOf(step);
    if (cut === undefined || c.steps.length > 1) feed(bytes);
    else { feed(bytes.subarray(0, cut)); feed(bytes.subarray(cut)); }
  }
  // Where the output can go on: before the sequence, or the character, that is open.
  const all = Buffer.concat(fed);
  safe = all.length;
  const open = t.state !== "ground";
  if (open) {
    const probe = new TermCore(2, 1, { scrollbackLimit: 1 }), d = new TextDecoder("utf-8");
    safe = 0;
    for (let i = 0; i < all.length; i++) {
      // (Two at once: a character that broke off before this byte, and this one.)
      const chars = [...d.decode(all.subarray(i, i + 1), { stream: true })];
      if (!chars.length && probe.state === "ground") safe = i + 1;
      chars.forEach((ch, k) => { probe.feed(ch); if (probe.state === "ground") safe = i + 1 - (chars.length - 1 - k); });
    }
    // (The sequence ends nowhere: what it did so far is nothing.)
    t.state = "ground";
  }
  for (let k = open ? 0 : Math.min(3, safe); k > 0; k--) {
    const tail = all.subarray(safe - k, safe);
    try {
      if (new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(tail, { stream: true }) === "") { safe -= k; break; }
    } catch { /* not the beginning of a character */ }
  }
  return { t, safe };
}

// --- random output ----------------------------------------------------------
function random(seed) { // (mulberry32)
  let a = seed >>> 0;
  return (n) => {
    a = (a + 0x6d2b79f5) >>> 0;
    let x = Math.imul(a ^ (a >>> 15), 1 | a);
    x = (x + Math.imul(x ^ (x >>> 7), 61 | x)) ^ x;
    return ((x ^ (x >>> 14)) >>> 0) % n;
  };
}
function randomCase(seed, images) {
  const r = random(seed), pick = (list) => list[r(list.length)];
  const large = seed % 10 === 9;
  const cols = large ? 40 + r(80) : 2 + r(r(4) ? 14 : 3), rows = large ? 10 + r(30) : 1 + r(r(4) ? 8 : 3);
  const num = () => String(r(6) === 0 ? 0 : 1 + r(Math.max(cols, rows) + 2));
  const E = "\x1b";
  const token = () => {
    switch (r(24)) {
      case 0: case 1: case 2: { let s = ""; for (let n = 1 + r(cols + 3); n > 0; n--) s += pick(["a", "b", "q", "x", " ", "あ", "漢", "e\u0301"]); return s; }
      case 3: return pick(["\r\n", "\r\n", "\n", "\r", "\b", "\t", "\x0b", "\x0e", "\x0f", "\x07", "\x00", "\x7f"]);
      case 4: return pick(["\u0301", "\u200d", "😀", "│", "\u0085", "\ufeff", "x", " "]);
      case 5: return E + pick(["7", "8", "D", "E", "M", "H", "=", ">", "(0", "(B", ")0", ")B", "#8", "7", "8", "M", "D"]);
      case 6: case 7: return E + "[" + num() + ";" + num() + pick(["H", "H", "f"]);
      case 8: case 9: return E + "[" + (r(3) ? num() : "") + pick([..."ABCDEFGae`dLMP@XSTZIb"]);
      case 10: return E + "[" + pick(["", "0", "1", "2", "3"]) + pick(["J", "K", "K"]);
      case 11: return E + "[" + num() + ";" + num() + "r";
      case 12: return E + "[" + pick(["", "3"]) + "g";
      case 13: return E + "[" + pick(["s", "u", "4h", "4l", "r", "3g"]);
      case 14: case 15: return E + "[" + pick(["0", "1", "4", "7", "31", "44", "8", "28", "38;5;200", "48;2;1;2;3", "39;49", "9;3", "", "38;5", "48;2;1", "95;104", "22", "24;27"]) + "m";
      case 16: case 17: return E + "[?" + pick(["1", "6", "7", "7", "25", "66", "1004", "47", "1047", "1048", "1049", "1049", "2004", "2026", "1000", "1002", "1003", "1006", "1005", "9001", "6;7"]) + pick(["h", "h", "l"]);
      case 18: return E + "]" + pick(["8;;https://a.example/" + r(3), "8;;", "8;;x", "133;A", "133;D;1", "133;D;0", "133;D", "133;B", "7373;bt;keep-screen", "0;title", "52;c;YQ=="]) + pick(["\x07", E + "\\"]);
      case 19: {
        if (!r(3)) return E + "[" + r(8) + " q";
        const cell = () => 1 + r(cols + 2) + (r(4) ? "" : pick(["%", "0%"]));
        const box = images && r(2) ? [pick(["auto", "3", "9px", "50%", ""]), pick(["auto", "2", "20px", "30%", ""]), pick(["1", "0"])] : [cell(), cell(), "0"];
        return E + "]7373;bt;image;" + [1 + r(9), 1 + r(90), 1 + r(90), ...box, r(2)].join(";") + "\x07";
      }
      case 20:
        // (Only where the cases are not kept: how strings and sequences are cut off, BT-009 FR-54.)
        if (images && r(2)) return pick([E + "]0;t", E + "]8;;https://a.example/x", E + "]133;A", E + "Pq", E + "X", E + "^", E + "_x", E, E + "[3", E + "[?25", E + "(", E + ")", E + "#", E + "%", E + "(%"]) +
          pick(["\x07", "\x18", "\x1a", E, E + E + "\\", E + "\\", E + "[31m", E + "]8;;\x07", E + "(0", "\u65e5", "\u009c", "\r", "0", "8", ""]);
        return pick([E + "[>4;1m", E + "[>1u", E + "[<u", E + "[?u", E + "[!p", E + "[?2026$p", E + "P1$r0m" + E + "\\", E + "_G" + E + "\\", E + "[1\x07;2H", E + "[2" + E + "[H", E + "c"]);
      case 21: return E + "[1;1H" + pick(["", "x"]);
      case 22: return pick(["wide wide wide 漢字 text ", "0123456789abcdefghij"]);
      default: return { hex: pick(["c3", "e3", "e381", "f09f98", "ff", "80", "c328", "e381c3a9", "eda080", "f48fbfbf", "c0af"]) };
    }
  };
  const steps = [];
  for (let n = 4 + r(28); n > 0; n--) {
    if (r(18) === 0) { steps.push(large ? [40 + r(80), 10 + r(30)] : [2 + r(16), 1 + r(9)]); continue; }
    const k = token(), last = steps.length - 1;
    if (typeof k === "string" && typeof steps[last] === "string" && r(6)) steps[last] += k; else steps.push(k);
  }
  return { size: [cols, rows], steps };
}

// --- the cases --------------------------------------------------------------
const E = "\x1b", CELLS = [[8, 17], [10, 21], [7, 30]];
const NAMED = {
  // FR-51, "screen"
  "nothing yet": [[80, 24], []],
  "plain text": [[80, 24], ["hello\r\nworld"]],
  "the history goes on in the screen": [[4, 2], ["abcdefghijklmn"]],
  "colours and attributes": [[40, 3], [E + "[1;31;48;5;17mred" + E + "[0m " + E + "[38;2;1;2;3;4mrgb" + E + "[22;7;8mx" + E + "[28;9my" + E + "[95;106mz" + E + "[K"]],
  "the alternate screen with the cursor (1049)": [[20, 5], ["shell$ vi\r\n" + E + "[1;35m" + E + "[?1049h" + E + "[2;3Hfile" + E + "[5;1H~"]],
  "the alternate screen and back (1049)": [[20, 5], ["shell$ vi\r\n" + E + "[?1049h" + E + "[2;3Hfile" + E + "[?1049l$ "]],
  "the alternate screen without the cursor (47)": [[20, 5], ["one" + E + "[?47htwo" + E + "[?47lthree"]],
  "the alternate screen without the cursor (1047)": [[20, 5], ["one" + E + "[?1047htwo"]],
  "the cursor saved by 1048": [[20, 5], ["one" + E + "[4m" + E + "[?1048h" + E + "[0m\r\n\r\ntwo" + E + "[?1048lX" + E + "[?1048h"]],
  "1048, then another way in and out": [[6, 4], ["abcdef" + E + "[?1048h" + E + "[?47h" + E + "[2;2Hx" + E + "[?1049l"]],
  "a long alternate screen": [[30, 6], [E + "[?1049h" + E + "[?25l" + Array.from({ length: 40 }, (_, i) => E + "[" + (1 + i % 6) + ";1H" + E + "[2Kline " + i + E + "[" + (30 + i % 8) + "m*" + E + "[m").join("")]],
  "saved cursors: DECSC and SCOSC are one": [[20, 5], [E + "[2;4H" + E + "[7m" + E + "(0" + E + "7" + E + "[0m" + E + "(B" + E + "[1;1Hx" + E + "[3;3H" + E + "[s" + E + "[5;5Hy"]],
  "saved with the origin inside a region": [[20, 8], [E + "[3;6r" + E + "[?6h" + E + "[2;2H" + E + "7" + E + "[?6l" + E + "[1;1Hx"]],
  "an image in cells": [[20, 6], ["pic:" + E + "]7373;bt;image;12;300;200;5;3;0;0\x07after"]],
  "an image in cells, the cursor stays": [[20, 6], [E + "[2;3H" + E + "]7373;bt;image;12;300;200;5;3;0;1\x07after"]],
  "images in parts of the screen, too wide, too high": [[20, 6], [E + "]7373;bt;image;1;3;2;50%;50%;0;1\x07" + E + "[5G" + E + "]7373;bt;image;2;3;2;99;9;0;1\x07" + E + "]7373;bt;image;3;3;2;4;999;0;1\x07"]],
  "an image that is refused": [[20, 6], ["a" + E + "]7373;bt;image;0;big\x07b"]],
  "the cursor's look": [[10, 2], [E + "[?25l" + E + "[4 q"]],
  "the cursor's look: a bar that blinks": [[10, 2], [E + "[5 q"]],
  // "characters and movement"
  "origin and region": [[20, 8], [E + "[3;6r" + E + "[?6h" + E + "[2;5Hin\n\n\n\nscrolled" + E + "[9;1H"]],
  "outside the region": [[10, 6], [E + "[2;4r" + E + "[6;9Hlast row wraps in place"]],
  "insert mode": [[10, 2], ["abcdef" + E + "[1;3H" + E + "[4hXあ"]],
  "no wrap": [[6, 2], [E + "[?7labcdefghi"]],
  "the wrap still to come": [[6, 3], ["abcdef"]],
  "the wrap still to come, on the last row": [[6, 1], ["abcdefghijkl"]],
  "the wrap still to come, kept by NEL": [[6, 3], ["abcdef" + E + "E"]],
  "the wrap still to come, its character erased": [[6, 3], ["abcdef" + E + "[44m" + E + "[K"]],
  "the wrap still to come, in a region": [[6, 4], [E + "[1;3r" + "abcdef"]],
  "a wide character that does not fit": [[5, 3], ["abcdあいう"]],
  "own tab stops": [[24, 2], [E + "[3g" + E + "[5G" + E + "H" + E + "[12G" + E + "H\r\tx\ty"]],
  "a tab stop cleared": [[24, 2], [E + "[9G" + E + "[g\r\tx"]],
  "line drawing, G0": [[20, 2], [E + "(0lqqk" + E + "(B lqqk" + E + "(0"]],
  "line drawing, G1 and SO": [[20, 2], [E + ")0\x0elqqk\x0flqqk\x0e"]],
  "every line drawing character": [[80, 2], [E + "(0" + Array.from({ length: 95 }, (_, i) => String.fromCharCode(32 + i)).join("")]],
  "a wide character, half written over": [[10, 2], ["あいう" + E + "[1;2Hx" + E + "[1;5Hy"]],
  "characters that combine": [[10, 2], ["e\u0301 か\u3099 👨\u200d👩"]],
  "a mark after the cursor moved": [[10, 2], ["abc" + E + "[2;1H\u0301"]],
  "a mark for a character that is gone": [[10, 2], ["abc\r" + E + "[K\u0301"]],
  "repeat (REP)": [[10, 3], ["ab" + E + "[4b" + E + "[31mあ" + E + "[2b"]],
  "repeat after the character was erased": [[10, 3], ["ab" + E + "[2J" + E + "[H" + E + "[3b"]],
  "very many repeats": [[7, 3], ["あ" + E + "[1000b"]],
  "erase in the display (ED)": [[8, 4], ["aaaaaaaabbbbbbbbccccccccdddddddd" + E + "[2;4H" + E + "[45m" + E + "[1J" + E + "[3;3H" + E + "[J"]],
  "erase in the line (EL)": [[8, 3], ["aaaaaaaabbbbbbbbcccccccc" + E + "[1;4H" + E + "[K" + E + "[2;4H" + E + "[1K" + E + "[3;4H" + E + "[42m" + E + "[2K"]],
  "insert and delete characters (ICH, DCH, ECH)": [[8, 3], ["abcdefgh\r\nあいうえ\r\nabcdefgh" + E + "[1;3H" + E + "[2@" + E + "[2;4H" + E + "[P" + E + "[3;2H" + E + "[43m" + E + "[3X"]],
  "insert and delete lines (IL, DL)": [[4, 5], ["1\r\n2\r\n3\r\n4\r\n5" + E + "[2;1H" + E + "[L" + E + "[4;1H" + E + "[M"]],
  "scroll (SU, SD, IND, RI, NEL)": [[4, 5], ["1\r\n2\r\n3\r\n4\r\n5" + E + "[2S" + E + "[T" + E + "[1;1H" + E + "M" + E + "[5;1H" + E + "Dx" + E + "Ey"]],
  "a line that goes on, pushed down to the last row": [[4, 3], ["abcdefgh" + E + "[1;1H" + E + "[2L"]],
  "marks for a character far from the cursor": [[10, 3], ["ab" + E + "[3;9Hx" + E + "[1;1H\u0301\u0302" + E + "[?47h\u0303" + E + "[2;2Hy" + E + "[1;1H\u0304" + E + "[?47l\u0305"]],
  "a wide character that does not fit on a blank row, erased": [[5, 3], [E + "[1;5H" + E + "[44mあ" + E + "[m" + E + "[1;1H" + E + "[K"]],
  "rows erased twice": [[8, 4], ["abc\r\ndef" + E + "[44m" + E + "[2J" + E + "[2J" + E + "[m" + E + "[2;3H" + E + "[J" + E + "[1;1Hx" + E + "[K" + E + "[45m" + E + "[1;1H" + E + "[J" + E + "[3;2H" + E + "[P" + E + "[m" + E + "[2K" + E + "[4;1H" + E + "[1K"]],
  "a blank row in one color, then cells moved in from another": [[8, 4], [E + "[44m" + E + "[2J" + E + "[45m" + E + "[1;3H" + E + "[P" + E + "[2;3H" + E + "[@" + E + "[3;3H" + E + "[X" + E + "[44m" + E + "[1;1H" + E + "[J"]],
  "an alternate screen, wider, erased": [[8, 4], [E + "[?1049habc\r\n" + E + "[44m" + E + "[J", [10, 4], E + "[2;1H" + E + "[J" + E + "[m" + E + "[1;2H" + E + "[1J" + E + "[3;1H" + E + "[2K"]],
  "a row erased behind its last column, gone on from": [[4, 3], ["abcd" + E + "[2K" + "e" + E + "[1;1H" + E + "[2K"]],
  "marks after a search that found nothing": [[10, 3], ["x" + E + "[2J́̂" + E + "[3;9Hy" + E + "[1;1H̃"]],
  "more scrolls than rows": [[4, 3], ["1\r\n2\r\n3" + E + "[99S" + E + "[99T"]],
  "all E (DECALN)": [[4, 3], [E + "#8"]],
  "a link that is open": [[20, 2], [E + "]8;id=1;https://example.com/a\x07link"]],
  "a link that was closed, one that is none": [[20, 2], [E + "]8;;https://example.com/a\x07link" + E + "]8;;\x07 x" + E + "]8;;file:///x\x07y"]],
  "a link too long to keep": [[20, 2], [E + "]8;;https://example.com/" + "a".repeat(2100) + "\x07x"]],
  "prompts": [[20, 5], [E + "]133;A\x07$ false\r\n" + E + "]133;D;1\x07" + E + "]133;A\x07$ true\r\n" + E + "]133;D;0\x07" + E + "]133;A\x07$ "]],
  "a line written again as it was": [[6, 3], ["abcdefghi" + E + "[2;1Hgh"]],
  "a line written again up to its last character": [[6, 3], ["abcdefg" + E + "[2;1Hg"]],
  "a line written over": [[6, 3], ["abcdefghi" + E + "[2;1HX"]],
  "a line written again, then wrapped into anew": [[6, 3], ["abcdefgh" + E + "[2;1Hgh" + E + "[1;6HfX"]],
  "back at the right edge, where no wrap was to come": [[6, 3], ["x" + E + "[1;6H" + E + "[?1049h" + E + "[?1049ly"]],
  "keep the screen": [[10, 3], ["one" + E + "[?1049htwo" + E + "]7373;bt;keep-screen\x07"]],
  "the screen that was kept": [[10, 3], ["one" + E + "[?1049htwo" + E + "]7373;bt;keep-screen\x07" + E + "[?1049lthree"]],
  // "display and input"
  "every mode set": [[10, 3], [E + "[?1;6;66;1000;1002;1003;1004;1006;2004;2026h" + E + "[?25;7l" + E + "[4h"]],
  "every mode set and taken back": [[10, 3], [E + "[?1;6;66;1000;1002;1003;1004;1006;2004;2026h" + E + "[?1;6;66;1000;1002;1003;1004;1006;2004;2026l"]],
  "the keypad by ESC =": [[10, 3], [E + "="]],
  "a restore's boundary": [[20, 4], [E + "[?1049h" + E + "[?1;66;1000;1006;2004h" + E + "[2;2r\x07" + E + "\\" + E + "[?2026l" + E + "]7373;bt;keep-screen\x07" + E + "[?1049l" + E + "[?1;66;1000;1002;1003;1004;1005;1006;1015;2004l" + E + "[?25h" + E + "7" + E + "[r" + E + "8\r\n--- marker ---\r\n"]],
  // "extended keys", and what else is asked for and not there
  "keyboard requests that are not in force": [[10, 2], [E + "[>1u" + E + "[>4;2m" + E + "[=5;1u" + E + "[?u" + E + "[<1u" + E + "[?9001h" + E + "[?2031h" + E + "[?1005;1015;1016h"]],
  // sequences that are broken, long, or not whole yet
  "a sequence that is open": [[10, 2], ["abc" + E + "[31"]],
  "a string that is open": [[10, 2], ["abc" + E + "]0;title" + E]],
  "a character that is open": [[10, 2], ["abc", { hex: "e381" }]],
  "bytes that are no characters": [[20, 2], [{ hex: "61ff62c363e3818182e381e38182f09f98c0afeda08062f4908080" }]],
  "a character that breaks off before a sequence": [[10, 2], [{ hex: "61f01b5b33316d62e3811b5d303b780763" }]],
  "a character that breaks off before one that is open": [[10, 2], [{ hex: "61f01b5b33" }]],
  "a character that breaks off in a sequence": [[10, 2], [{ hex: "611b28f01b5b33" }]],
  "a byte order mark": [[10, 2], [{ hex: "efbbbf61efbbbf62" }]],
  "a sequence inside a sequence": [[10, 2], ["ab" + E + "[3" + E + "[1;1Hx" + E + "]0;a" + E + "[31mb\x07c" + E + "(" + E + "d"]],
  "controls inside a sequence": [[10, 3], ["ab" + E + "[2\x07;\r\n3Hx"]],
  "device strings": [[10, 2], ["a" + E + "Pq#0" + E + "\\b" + E + "_x\x07c" + E + "^y" + E + "\\d" + E + "Xz\x07e"]],
  "intermediates and prefixes": [[10, 3], ["ab" + E + "[?2J" + E + "[1$r" + E + "[!p" + E + "[>1s" + E + "[2;2H" + E + "[?1s" + E + "[1;1H" + E + "[<u" + E + "[uX"]],
  "numbers that are large, missing, with colons": [[10, 4], [E + "[99999999999;99999999999H" + E + "[;3Hx" + E + "[4:3ma" + E + "[38:5:1mb" + E + "[9999999999Dc"]],
  "a reset": [[10, 3], [E + "[?1049h" + E + "[?1000h" + E + "[2;3r" + E + "[31mx" + E + "cy"]],
  "what ends a string, and what does not": [[20, 2], ["a" + E + "]0;t\x18\x1a\r\n\u009cb" + E + "\x18c" + E + E + "\\d" + E + "[31me\x07f" + E + "Px\x18" + E + E + "\\g" + E + "\\h"]],
  "what ends a sequence, and what does not": [[20, 2], ["a" + E + "[1\x18\x1a2mb" + E + "\x18c" + E + "[3\u009b4md" + E + "[あ1mf"]],
  "a link that is cut off is none": [[20, 2], ["a" + E + "]8;;https://example.com/a\x18b" + E + "]8;;https://example.com/b" + E + "[1mc" + E + "]8;;https://example.com/c" + E + E + "\\d"]],
  "an intermediate, and what it goes on to": [[20, 2], ["a" + E + "%Gb" + E + " Fc" + E + "(%0q" + E + "(0q" + E + "(\x18q" + E + ")" + E + "[1mq" + E + "(Bq" + E + "##8"]],
  "what is no end of a string that means nothing": [[20, 2], ["a" + E + "P\x07b\x18c" + E + "_d" + E + "[1me" + E + "^f" + E + "]133;A\x07g" + E + "Xh\x1ai"]],
  // another size
  "narrower: long lines fold": [[20, 4], ["a line that is longer\r\nあいうえおかきくけこ\r\n$ ", [9, 4]]],
  "narrower and wider again": [[20, 4], ["a line that is longer\r\n$ ls", [7, 4], [20, 4]]],
  "lower, with the cursor on the first row": [[10, 5], ["1\r\n2\r\n3\r\n4" + E + "[1;1H", [10, 2]]],
  "lower and higher again": [[10, 5], ["1\r\n2\r\n3\r\n4" + E + "[1;1H", [10, 2], [10, 6]]],
  "lower: rows go up": [[10, 5], ["1\r\n2\r\n3\r\n4\r\n5", [10, 2], [10, 5]]],
  "another size under the alternate screen": [[20, 5], ["a line that is longer\r\n$ vi" + E + "[?1049h" + E + "[5;18Hあb", [11, 3], "x", [30, 6]]],
  "back from the alternate screen after another size": [[20, 5], ["a line that is longer\r\n$ vi" + E + "[?1049h", [11, 3], E + "[?1049l", "x"]],
  "own tab stops at another size": [[20, 2], [E + "[4G" + E + "H", [10, 2], [30, 2]]],
  "a saved cursor that is outside now": [[20, 5], [E + "[5;18H" + E + "7" + E + "[1;1Hx", [8, 3]]],
  "a saved cursor that was outside for a while": [[20, 5], [E + "[5;18H" + E + "7" + E + "[4;19H" + E + "[?1048h" + E + "[1;1Hx", [8, 3], [20, 5], E + "8Y" + E + "[?1048lZ"]],
  "the history goes on in a screen that is drawn again": [[10, 3], ["0123456789".repeat(4) + "ab" + E + "[1;1H01"]],
  "the cursor at the new right edge": [[12, 3], ["abcdef", [6, 3]]],
  // as the agents write
  "an agent that draws on the main screen": [[60, 12], [
    E + "[?2004h" + E + "[?1004h" + E + "[>1u" + E + "[>4;2m" + E + "[?2031h$ claude\r\n" + E + "[?25l" + E + "[?2026h",
    E + "[38;2;215;119;87m╭" + "─".repeat(56) + "╮" + E + "[39m\r\n" + E + "[38;2;215;119;87m│" + E + "[39m " + E + "[1m✻" + E + "[22m Welcome " + " ".repeat(44) + E + "[38;2;215;119;87m│" + E + "[39m\r\n" + E + "[38;2;215;119;87m╰" + "─".repeat(56) + "╯" + E + "[39m\r\n\r\n" + E + "[?2026l",
    ...Array.from({ length: 6 }, (_, i) => E + "[?2026h\r" + E + "[2A" + E + "[2K" + E + "[2m· 考えています… (" + i + "s)" + E + "[22m\r\n" + E + "[2K" + E + "[7m " + E + "[27m\r\n" + E + "[?2026l"),
    E + "[?2026h" + E + "[2K" + E + "[1A" + E + "[2K" + E + "[1A" + E + "[2K" + E + "[G⏺ " + "長い返答が折り返す行です。".repeat(8) + "\r\n\r\n> " + E + "[7m " + E + "[27m" + E + "[?2026l"]],
  "an agent that scrolls a region": [[50, 10], [
    E + "[?2004h" + E + "[>7u" + E + "[?1004h" + E + "[6n" + E + "]11;?" + E + "\\" + E + "[1;7r" + E + "[7;1H",
    ...Array.from({ length: 12 }, (_, i) => "\r\n" + E + "[K" + E + "[38;5;" + (100 + i) + "m• step " + i + E + "[39m " + "word ".repeat(i)),
    E + "[r" + E + "[8;1H" + E + "[48;2;40;40;40m" + E + "[K\r\n" + E + "[1m›" + E + "[22m " + E + "[2mAsk something" + E + "[22m" + E + "[K\r\n" + E + "[K" + E + "[49m" + E + "[9;3H" + E + "[?25h" + E + "[5 q" + E + "[?2026h"]],
  "a full screen program that asks for the mouse": [[40, 8], [
    "$ " + E + "[?1049h" + E + "[22;0;0t" + E + "[1;8r" + E + "(B" + E + "[m" + E + "[4l" + E + "[?7h" + E + "[?1h" + E + "=" + E + "[?1002;1006h" + E + "[?25l" + E + "[H" + E + "[2J",
    ...Array.from({ length: 7 }, (_, i) => E + "[" + (i + 1) + ";1H" + E + "[3" + i + ";4" + (7 - i) + "mrow " + i + E + "[K"),
    E + "[8;1H" + E + "[30;42m [0] 0:bash* " + E + "[K" + E + "[m" + E + "[3;8H" + E + "[?25h"]],
};
// Where more is known than the size of an image: `states` for some fonts.
const DOUBTED = {
  "an image as large as it is": [[20, 6], ["a" + E + "]7373;bt;image;1;90;90;auto;auto;1;0\x07b"]],
  "…and the screen cleared": [[20, 6], ["a" + E + "]7373;bt;image;1;90;90;auto;auto;1;0\x07b" + E + "[H" + E + "[2Jc"]],
  "…cleared before the cursor is known": [[20, 6], ["a" + E + "]7373;bt;image;1;90;90;auto;auto;1;0\x07b" + E + "[2J" + E + "[Hc"]],
  "…with something written in between": [[20, 6], ["a" + E + "]7373;bt;image;1;90;90;auto;auto;1;0\x07b" + E + "[2Jx" + E + "[Hc"]],
  "…on the alternate screen, which is left": [[20, 6], ["a" + E + "[?1049h" + E + "]7373;bt;image;1;90;90;auto;auto;1;0\x07b" + E + "[?1049lc"]],
  "…saved there, cleared, and back": [[20, 6], ["a" + E + "]7373;bt;image;1;90;90;auto;auto;1;0\x07" + E + "7" + E + "[H" + E + "[2J" + E + "8c"]],
  "…and another size with rows that are not blank": [[20, 6], [E + "]7373;bt;image;1;90;20;auto;auto;1;0\x07" + E + "[44m" + E + "[2J" + E + "[m", [20, 3], E + "[H"]],
  "…and another size under the alternate screen": [[20, 6], [E + "]7373;bt;image;1;90;20;auto;auto;1;0\x07" + E + "[44m" + E + "[2J" + E + "[m" + E + "[?1049h", [20, 3], E + "[?1049l" + E + "[H"]],
  "…and a reset": [[20, 6], [E + "7" + E + "]7373;bt;image;1;90;90;50px;auto;1;0\x07" + E + "7" + E + "cx"]],
};
const SPLIT = ["a character that breaks off before a sequence", "colours and attributes", "characters that combine", "bytes that are no characters", "device strings", "a link that is open", "a sequence inside a sequence",
  "a restore's boundary", "an image in cells", "line drawing, G1 and SO"];

// Every final byte with every prefix and some intermediates: one digest.
const START = "abcdefgh漢字\r\n" + E + "[31;44msecond line\r\nthird" + E + "[2;9H" + E + "7" + E + "[2;5r" + E + "[3;4H";
function sweep(result) {
  const all = createHash("sha256");
  const add = (seq) => all.update(result(START + seq + "Z"));
  for (const prefix of ["", "?", ">", "<", "="]) for (const inter of ["", " ", "$", "!"]) for (const params of ["", "2", "3;2"])
    for (let f = 0x40; f <= 0x7e; f++) add(E + "[" + prefix + params + inter + String.fromCharCode(f));
  for (let f = 0x20; f <= 0x7e; f++) if (!"P]X^_[".includes(String.fromCharCode(f))) add(E + String.fromCharCode(f) + "0");
  for (let c = 0; c < 0x20; c++) if (c !== 0x1b) add(String.fromCharCode(c));
  return all.digest("hex");
}
// The modes (DEC private 0 to 9999, ANSI 0 to 100) that change the state.
function modes(changes) {
  const dec = [], ansi = [];
  for (let n = 0; n <= 9999; n++) if (changes("?" + n)) dec.push(n);
  for (let n = 0; n <= 100; n++) if (changes("" + n)) ansi.push(n);
  return { dec, ansi };
}
const stateOf = (text) => digest(dump(run({ size: [20, 6], steps: [text] }).t));

function make() {
  const cases = Object.entries(NAMED).map(([name, [size, steps]]) => ({ name, size, steps }));
  for (const name of SPLIT) assert(cases.find((c) => c.name === name).split = true, name);
  for (const c of cases) { const { t, safe } = run(c); c.safe = safe; c.state = dump(t); }
  const doubted = Object.entries(DOUBTED).map(([name, [size, steps]]) => ({ name, size, steps }));
  for (const c of doubted) c.digests = CELLS.map((cell) => digest(dump(run({ ...c, cell }).t)));
  const some = Array.from({ length: 300 }, (_, i) => randomCase(i + 1, false));
  for (const c of some) { const { t, safe } = run(c); c.safe = safe; c.digest = digest(dump(t)); }
  return { cases, doubted, random: some, sweep: sweep(stateOf), modes: modes((m) => probe(E + "[" + m + "h") || probe(E + "[" + m + "l")) };
}
// Whether `text` changes the terminal, from two states that differ in every
// mode. Whatever field it changes has to be in the state, or the page's own.
const ON = E + "[?1;6;66;1000;1002;1003;1004;1006;2004;2026h" + E + "[?25;7l" + E + "[4h", ALT = ON + E + "[?1048h" + E + "[?47h" + E + "[4;4Hx";
function fields(t) {
  return Object.keys(t).filter((k) => !PAGE.includes(k) && !PARSER.includes(k)).map((k) => k + JSON.stringify(t[k] instanceof Set ? [...t[k]] : t[k])).join();
}
const BEFORE = ["ab" + E + "[2;5H", ALT].map((before) => { const { t } = run({ size: [20, 6], steps: [before] }); return [before, digest(dump(t)), fields(t)]; });
function probe(text) {
  let changed = false;
  for (const [before, was, had] of BEFORE) {
    const { t } = run({ size: [20, 6], steps: [before + text] });
    const seen = digest(dump(t)) !== was;
    assert(seen || fields(t) === had, "a change that the state does not show: " + JSON.stringify(text));
    changed ||= seen;
  }
  return changed;
}

// A page that is given the state has that terminal, whatever it showed, and
// goes on as the one it is of (`t`). Its history stays as it is.
const DIRTY = "old text ".repeat(40) + E + "[2;2H" + E + "[?1h" + E + "[?1048h" + E + "[?1049h" + E + "[?1003h" + E + "[4h" + E + "(0" + E + "[3g" + E + "]8;;https://old.example/\x07" + E + "[1;2r" + E + "[?6hzzz" + E + "]0;open";
const LONG = "0123456789".repeat(40), NEXT = ["\u0301" + E + "[2bあb\t" + E + "8c" + E + "[?1048ld", E + "[5;5H" + E + "[?1049l" + "wide wide wide 漢字 " + E + "8x\r\n\n\n" + E + "[K"];
function checkTaken(t, cell) {
  const state = JSON.parse(JSON.stringify(dump(t)));
  const pages = [["", 0], [DIRTY, 0], [LONG, 0], [LONG + E + "[1;1H01", 5], [LONG + E + "[?1049h" + E + "[2;2Hkept" + E + "]7373;bt;keep-screen\x07", 3]].map(([before, more]) => {
    const page = new TermCore(state.cols + more, state.rows + more), said = [];
    page.feed(before);
    const text = page.scrollbackText().replace(/\n/g, ""), bells = page.bells;
    page.onResponse = page.onClipboard = page.onImageRefused = (s) => said.push(s);
    page.takeState(state);
    assert.deepStrictEqual([said, page.bells], [[], bells], "it asks for nothing");
    assert.strictEqual(page.scrollbackText().replace(/\n/g, ""), text, "the history stays");
    return page;
  });
  // (Whether the history goes on in the screen, where there is none.)
  const same = (what) => pages.forEach((page, i) => {
    const got = JSON.parse(JSON.stringify(dump(page))), want = JSON.parse(JSON.stringify(dump(t)));
    if (!page.scrollback.length || what === "resized") for (const s of [got, want]) { s.joined = false; for (const r of [s.main[0], s.tail[0]]) if (r) delete r.same; }
    assert.deepStrictEqual(got, want, what + ", over page " + i);
  });
  same("taken");
  for (const page of [t, ...pages]) page.onCellSize = () => cell || CELLS[0];
  for (const text of NEXT) { for (const page of [t, ...pages]) page.feed(text); same("gone on"); }
  for (const page of [t, ...pages]) page.resize(state.cols + 3, Math.max(1, state.rows - 1));
  same("resized");
}

// What the server sends a page that opens a tab which went on without it
// (rust/src/coordinator/follow_tests.rs), read by the page's own code.
function checkAttach(slice) {
  const code = html.slice(html.indexOf("const REPLAY_SLICE = 32768;"), html.indexOf("function kickOutFlush() {")).replace("32768;", slice + ";");
  assert(code.includes("function takeTerminalState"));
  const sent = [], frames = [], answers = [];
  const page = new Function("TermCore", "sent", "frames", "answers", `
    let term, viewOffset = 0, awaitingReplay = false, replayPieces = null, replayRestored = false, replayEscapes = NaN, replayStarting = false, replayAnswerAfter = 0, olderAfterAttach = null, screenSession = "a", sessionId = "a";
    const sendInput = (text, typed, auto, asked) => { answers.push([text, asked]); sent.push([{ type: "input" }, term]); };
    const newScreen = (cols, rows) => {
      const screen = new TermCore(cols, rows);
      screen.onResponse = (s) => screen.past ? screen.past.push({ s, printed: screen.printed, asked: screen.escapes }) : sendInput(s, false, true, screen.escapes);
      return screen;
    }, nothing = () => {}, load = null, outChunks = [];
    const loadStep = nothing, loadDone = nothing, paintLoading = nothing, renderNow = nothing, requestRender = nothing, afterTermFeed = nothing, kickOutFlush = nothing, carryOlder = nothing;
    const WebSocket = { OPEN: 1 }, ws = { readyState: 1, send: (text) => sent.push([JSON.parse(text), term]) }, inputSocket = ws;
    const requestAnimationFrame = (fn) => { frames.push(fn); return 0; }, cancelAnimationFrame = nothing, setTimeout = nothing, clearTimeout = nothing;
    // (The queue: what comes while the replay is read waits.)
    const queue = [], enqueueOutput = (text) => queue.push(() => term.feed(text)), enqueueAction = (fn) => queue.push(fn);
    const resizeTerm = (cols, rows) => term.resize(cols, rows);
    ${code}
    term = newScreen(33, 6);
    return {
      message(m) { typeof m === "string" ? takeOutput(m) : ({ session: expectReplay, terminal_step: takeTerminalStep, terminal_state: takeTerminalState })[m.type](m); },
      flush() { while (frames.length) frames.shift()(); while (queue.length) queue.shift()(); return term; },
    };`)(TermCore, sent, frames, answers);
  const messages = JSON.parse(fs.readFileSync(path.join(root, "rust", "src", "coordinator", "attach.json"), "utf8"));
  const asked = messages.find((m) => m.type === "terminal_state");
  const answer = (of) => {
    assert.strictEqual(sent.length, 1);
    const [[got, before]] = sent.splice(0);
    assert.deepStrictEqual([got.type, got.case], ["terminal_state", of.case]);
    assert.deepStrictEqual(got.state, of.state);
    return before;
  };
  // (Through the steps it comes to the same terminal.)
  const steps = messages.slice(0, messages.indexOf(asked));
  for (const m of steps) page.message(m);
  page.message({ ...asked, state: { version: 0 } });
  page.flush();
  assert.deepStrictEqual(sent.splice(0)[0][0].state, asked.state);
  for (const m of messages) page.message(m);
  const term = page.flush();
  answer(asked);
  assert.deepStrictEqual([term.cols, term.rows], [33, 6]);
  assert.strictEqual(term.state, "csi", "what follows the state is read after it");
  assert(term.scrollbackText().includes("これは折り返す"));
  // In place: the program reset its terminal, or the person did.
  const { t } = run({ size: [25, 7], steps: ["back" + E + "[?1h" + E + "[3;4H"] });
  page.message("1mshown ");
  page.message({ type: "terminal_state", case: 7, state: JSON.parse(JSON.stringify(t.stateNow())) });
  page.message("on");
  const after = page.flush();
  assert.strictEqual(after, term);
  answer({ case: 7, state: JSON.parse(JSON.stringify(t.stateNow())) });
  assert.deepStrictEqual([after.cols, after.rows, after.screenText()], [33, 6, "back\n\n   on\n\n\n"]);
  assert.deepStrictEqual(answers, []);
  // What was asked is named as the server counts it (BT-009 FR-53). The state
  // comes before a sequence that is open, and that is read once more.
  const state = JSON.parse(JSON.stringify(t.stateNow())), names = () => answers.splice(0).map((a) => a[1]);
  page.message(E + "[6n" + E + "[");
  page.message({ type: "terminal_state", case: 8, escapes: 40, state });
  page.message(E + "[6n");
  page.flush();
  assert.deepStrictEqual(names(), [NaN, 41]);
  sent.splice(0);
  // An attach: the answers follow what says that the page shows the state.
  const attach = (hello, answer_after = 0) => {
    page.message({ type: "session", terminal: [25, 7], replay_bytes: 1, answer_after, ...hello });
    page.message("a" + E + "[6nb" + E + "[6n" + E + "[c");
    page.message({ type: "terminal_state", case: 9, escapes: hello.escapes, state });
    page.message(E + "[5n");
    page.flush();
    assert.strictEqual(sent.splice(0)[0][0].type, "terminal_state");
    return names();
  };
  assert.deepStrictEqual(attach({ escapes: 9 }), [8, 9, 10]);
  assert.deepStrictEqual(attach({ escapes: 9 }, 8), [9, 10]);
  assert.deepStrictEqual(attach({ escapes: 9, starting: true }), [7, 8, 9, 10]);
  assert.deepStrictEqual(attach({ escapes: -1 }), [0]);
  assert.deepStrictEqual(attach({ escapes: null }), [NaN], "it does not know, and says so");
  // The state comes before a sequence that is open: the rest of it is new.
  for (const [cut, rest, count] of [[E + "[6", "n", 1], [E + "]11;?" + E, "\\", 2]]) {
    page.message({ type: "session", terminal: [25, 7], replay_bytes: 1, escapes: -count, answer_after: -count });
    page.message("a" + E + "[5n");
    page.message({ type: "terminal_state", case: 9, escapes: -count, state });
    page.message(cut);
    page.flush();
    assert.deepStrictEqual(names(), []);
    page.message(rest);
    page.flush();
    assert.deepStrictEqual(names(), [0]);
  }
}

// The same by the page's own reading of its socket: the server sends the state
// where the output breaks off inside a character, and goes on before it.
function checkCharacters() {
  const from = html.indexOf("  sock.onmessage = (ev) => {"), to = html.indexOf("\n  };\n", from);
  assert(from > 0 && to > from);
  const page = new Function("TermCore", `
    const term = new TermCore(20, 4), sock = {}, scheduleStreamAck = () => {}, numbered = true;
    let decoder = new TextDecoder("utf-8"), streamDecoder = decoder, streamSeq = 0;
    const takeOutput = (text) => term.feed(text), takeTerminalState = (sent) => term.takeState(sent.state);
    ${html.slice(from, to)}
    };
    return { term, gets: (data) => sock.onmessage({ data }), kept: () => streamDecoder === decoder };`)(TermCore);
  page.gets(Uint8Array.from([0x6e, 0x65, 0xe3, 0x81]).buffer);
  const { t } = run({ size: [20, 4], steps: ["ne"] });
  page.gets(JSON.stringify({ type: "terminal_state", case: 1, state: t.stateNow() }));
  page.gets(Uint8Array.from([0xe3, 0x81]).buffer);
  page.gets(Uint8Array.from([0x82]).buffer);
  assert.strictEqual(page.term.screenText().trimEnd(), "neあ");
  assert(page.kept(), "a connection after this one goes on with it");
}

// --- main -------------------------------------------------------------------
function check(file) {
  let failures = 0, n = 0;
  const test = (name, fn) => {
    n++;
    try { fn(); } catch (e) { failures++; console.log("FAIL: " + name + "\n" + String(e.message).slice(0, 2000)); }
  };
  test("every field of the page's terminal is accounted for", () => {
    const t = new TermCore(80, 24);
    assert.deepStrictEqual(Object.keys(t).filter((k) => ![...STATE, ...PAGE, ...PARSER].includes(k)), []);
    assert.deepStrictEqual([...STATE, ...PAGE, ...PARSER].filter((k) => !(k in t)), []);
  });
  const fresh = make();
  for (const part of ["sweep", "modes"]) test(part, () => assert.deepStrictEqual(fresh[part], file[part]));
  for (const part of ["cases", "doubted", "random"]) {
    test(part + ": as many", () => assert.strictEqual(fresh[part].length, file[part].length));
    fresh[part].forEach((c, i) => test(c.name || part + " " + (i + 1), () => assert.deepStrictEqual(JSON.parse(JSON.stringify(c)), file[part][i])));
  }
  for (const c of file.cases.filter((c) => c.split)) test(c.name + ", cut anywhere", () => {
    for (let cut = 0; cut <= bytesOf(c.steps[0]).length; cut++) assert.deepStrictEqual(dump(run(c, cut).t), c.state);
  });
  file.cases.concat(file.random).forEach((c, i) => {
    test((c.name || "random " + (i + 1 - file.cases.length)) + ", taken by a page", () => checkTaken(run(c).t));
  });
  test("a state inside a character", checkCharacters);
  for (const slice of [32768, 1, 7]) test("an attach as the server sends it, " + slice + " at once", () => checkAttach(slice));
  console.log(`${n - failures} of ${n} passed`);
  return failures;
}

const [how, a, b, dir] = process.argv.slice(2);
if (how === "--fuzz") {
  const out = [];
  let bad = 0;
  for (let i = 0; i < Number(b); i++) {
    const seed = Number(a) + i, doubt = seed % 4 === 0;
    const c = randomCase(seed, doubt);
    if (doubt) c.digests = CELLS.map((cell) => digest(dump(run({ ...c, cell }).t)));
    else { const { t, safe } = run(c); c.safe = safe; c.digest = digest(dump(t)); }
    try { checkTaken(run({ ...c, cell: CELLS[0] }).t); } catch (e) { if (bad++ < 5) console.log("seed " + seed + ": " + String(e.message).slice(0, 1500)); }
    c.seed = seed;
    out.push(JSON.stringify(c));
  }
  fs.writeFileSync(path.join(dir, "cases-" + a + ".jsonl"), out.join("\n"));
  console.log(`${out.length} cases, ${bad} not taken as they are`);
  process.exitCode = bad ? 1 : 0;
} else if (how === "--write") {
  fs.writeFileSync(at("cases.json"), JSON.stringify(make(), null, 1).replace(/\n {3,}/g, " ").replace(/\n {2}([\]}])/g, " $1") + "\n");
} else {
  process.exit(check(JSON.parse(fs.readFileSync(at("cases.json"), "utf8"))) ? 1 : 0);
}

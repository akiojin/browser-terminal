// Scrollback trim parity (BT-003 NFR-1, AC-2): the Node function
// (src/scrollback.js) and the Rust one must cut the same input at the same
// place. The Rust side is the server binary's --dev-trim-scrollback mode
// (stdin -> trimmed stdout), so this compares the shipped code, not a copy.
//
// Inputs: the cases of the Node suite (tests/session-features.test.js),
// plus seeded random streams mixing text, UTF-8, CSI/OSC/DCS sequences,
// alt-screen switches and stray bytes.
'use strict';

const path = require('path');
const { spawnSync } = require('child_process');
const { REPO, RUST_EXE } = require('./lib');
const { trimScrollback } = require(path.join(REPO, 'src', 'scrollback.js'));

const B = (s) => Buffer.from(s, 'utf8');

function fixedCases() {
  const withTail = (prefix) => B(prefix + 'x'.repeat(300));
  const altFull = B('shell$ codex\r\n' + '\x1b[?1049h' + '\x1b[H\x1b[2J' + 'TUI-FRAME-1' + '\x1b[3;1H' +
    'status: working' + ('\x1b[3;9H' + 'working ').repeat(30));
  const cases = [
    ['under cap', B('x'.repeat(50)), 100],
    ['plain text', B('x'.repeat(300)), 100],
    ['utf-8 boundary', B('あ'.repeat(100)), 100],
    ['mid-CSI', B('x'.repeat(250) + '\x1b[38;5;196mCOLOR'), 13],
    ['mid-OSC', B('y'.repeat(100) + '\x1b]0;TITLE\x07' + 'z'.repeat(50)), 55],
    ['alt-screen tail', altFull, 200],
    ['charset', withTail('\x1b(0\x1b)B'), 100],
    ['ESC #', withTail('\x1b#8'), 100],
    ['doubled ESC', withTail('\x1b\x1b[31m'), 100],
    ['OSC with stray ESC', withTail('\x1b]0;ti\x1bXtle\x07'), 100],
    ['CSI aborted by ESC', withTail('\x1b[38;5\x1b[31m'), 100],
    ['prefixed CSI, 47 enter/exit', withTail('\x1b[>4;1m\x1b[?25l\x1b[?47h\x1b[?47l'), 100],
    ['RIS resets alt', B('\x1b[?1049h' + 'f'.repeat(150) + '\x1bc' + 'y'.repeat(150)), 100],
    ['unbroken CSI', B('\x1b[' + '1'.repeat(300)), 100],
    ['unterminated OSC', B('ab\x1b]0;' + 't'.repeat(300)), 100],
    ['all continuation bytes', Buffer.concat([B('a'.repeat(10)), Buffer.alloc(300, 0x80)]), 100],
    ['empty', Buffer.alloc(0), 100],
    ['cap 0', B('abc\x1b[31mdef'), 0],
  ];
  for (const opener of ['\x1bP', '\x1bX', '\x1b^', '\x1b_']) {
    cases.push([`string opener ${JSON.stringify(opener)}`, withTail(opener + 'payload\x1b\\'), 100]);
  }
  return cases;
}

// mulberry32: a small seeded PRNG, so a failure is reproducible.
function prng(seed) {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const PIECES = [
  'plain text ', 'PS C:\\> ', '\r\n', '日本語 テスト', 'é', '😀',
  '\x1b[31m', '\x1b[0m', '\x1b[38;5;196m', '\x1b[2J', '\x1b[H', '\x1b[10;20H', '\x1b[?25l', '\x1b[?25h',
  '\x1b[?1049h', '\x1b[?1049l', '\x1b[?47h', '\x1b[?47l', '\x1b[?1047h', '\x1b[?1047l', '\x1b[?25;1049h',
  '\x1b[?01049h', '\x1b[?2026h', '\x1b[?2026l', '\x1b[>4;1m', '\x1b[?1049:1h', '\x1b[?10490h', '\x1b[??1049h',
  '\x1b]0;title\x07', '\x1b]7;file:///tmp\x1b\\', '\x1bPdcs payload\x1b\\', '\x1b_apc\x07', '\x1bXsos\x1b\\',
  '\x1b(0', '\x1b)B', '\x1b#8', '\x1bc', '\x1b7', '\x1b8', '\x1bM', '\x1b\x1b[1m',
  // deliberately broken pieces
  '\x1b', '\x1b[', '\x1b[38;5', '\x1b]0;unterminated', '\x1bP', '\x1b[?1049', '\x80', '\xe3\x81', '\x1b[1;2;3;4;5;6;7;8;9;' + '1'.repeat(70) + 'm',
];

function randomCases(n, seed) {
  const rand = prng(seed);
  const cases = [];
  for (let i = 0; i < n; i++) {
    const parts = [];
    const pieces = 5 + Math.floor(rand() * 120);
    for (let j = 0; j < pieces; j++) {
      const piece = PIECES[Math.floor(rand() * PIECES.length)];
      // latin1 keeps the deliberately invalid bytes as single bytes.
      parts.push(/[\x80-\xff]/.test(piece) && piece.length <= 2 ? Buffer.from(piece, 'latin1') : B(piece));
    }
    let buf = Buffer.concat(parts);
    // Sometimes chop the end so the stream stops mid-sequence / mid-char.
    if (rand() < 0.3 && buf.length > 3) buf = buf.subarray(0, buf.length - 1 - Math.floor(rand() * 3));
    const cap = Math.floor(rand() * (buf.length + 20));
    cases.push([`random #${i} (seed ${seed})`, buf, cap]);
  }
  return cases;
}

function rustTrim(buf, cap) {
  const res = spawnSync(RUST_EXE, ['--dev-trim-scrollback', String(cap)], { input: buf, maxBuffer: 64 * 1024 * 1024 });
  if (res.status !== 0) throw new Error(`rust trim exited ${res.status}: ${res.stderr}`);
  return res.stdout;
}

// Returns { total, mismatches: [{ name, cap, node, rust }] }.
function runScrollbackParity({ random = 400, seed = 20261204 } = {}) {
  const cases = [...fixedCases(), ...randomCases(random, seed)];
  const mismatches = [];
  let trimmed = 0;
  let overCap = 0;
  for (const [name, buf, cap] of cases) {
    const node = Buffer.from(trimScrollback(buf, cap));
    const rust = rustTrim(buf, cap);
    if (node.length < buf.length) trimmed++;
    if (node.length > cap) overCap++;
    if (!node.equals(rust)) {
      mismatches.push({ name, cap, input: buf.length, node: node.length, rust: rust.length });
    }
  }
  return { total: cases.length, trimmed, overCap, mismatches };
}

module.exports = { runScrollbackParity };

if (require.main === module) {
  const r = runScrollbackParity();
  console.log(`scrollback parity: ${r.total - r.mismatches.length}/${r.total} identical ` +
    `(${r.trimmed} inputs were cut, ${r.overCap} kept more than the cap)`);
  for (const m of r.mismatches.slice(0, 20)) console.log('  MISMATCH', JSON.stringify(m));
  process.exit(r.mismatches.length ? 1 : 0);
}

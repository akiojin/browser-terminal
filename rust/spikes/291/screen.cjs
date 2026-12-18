// BT-003 AC-77. Use the real emulator with a known cell size. The harness
// receives only positions, image numbers, text length and a digest.
const assert = require('node:assert/strict');
const {createHash} = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const html = fs.readFileSync(path.resolve(__dirname, '../../../src/ui.html'), 'utf8');
const code = html.slice(html.indexOf('/* === TERM-CORE-BEGIN === */'), html.indexOf('/* === TERM-CORE-END === */'));
const TermCore = new Function(code + '\nreturn TermCore;')();
const {origin, digest, boundary, text = 0} = JSON.parse(fs.readFileSync(0, 'utf8'));
const ref = i => '\x1b]7373;bt;image;' + (origin + i) + ';256;256;auto;auto;1;0\x07';
const first = '~before' + ref(1) + 'between';
const rest = ref(2) + 'next' + ref(3) + 'after';
assert.equal(boundary, first.length);
const suffix = Buffer.alloc(text);
for (let i = 0; i < text; i++) suffix[i] = 97 + ((i ^ (i >> 13)) % 26);
assert.equal(createHash('sha256').update(first + rest).update(suffix).digest('hex'), digest);
const term = new TermCore(100, 30, {scrollbackLimit: 100});
term.onCellSize = () => [10, 20];
term.feed(first);
term.feed(rest);
const images = [];
for (let i = 0; i < 38; i++) {
  for (const im of term.imagesAt(i) || []) images.push([im.id - origin, i, im.x, im.c, im.r]);
}
assert.deepEqual(images, [[1,0,7,26,13], [2,12,40,26,13], [3,24,70,26,13]]);
assert.deepEqual([term.cx, term.cy], [1,29]);
if (text) {
  // The images scroll off. Check every visible cell after the new text,
  // independent of the chunk boundaries used for replay.
  for (let at = 0; at < text; at += 8192) term.feed(suffix.toString('ascii', at, at + 8192));
  const last = 1 + text % 100;
  assert.deepEqual([term.cx, term.cy, term.wrapPending], [Math.min(last, 99), 29, last === 100]);
  const visible = suffix.subarray(-(29 * 100 + last)).toString('ascii');
  assert.equal(term.screenText(), visible.match(/.{1,100}/g).join('\n'));
}

// BT-003 AC-77. Use the real emulator with a known cell size. The harness
// only receives positions, image numbers and a digest of the spliced output.
const assert = require('node:assert/strict');
const {createHash} = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const html = fs.readFileSync(path.resolve(__dirname, '../../../src/ui.html'), 'utf8');
const code = html.slice(html.indexOf('/* === TERM-CORE-BEGIN === */'), html.indexOf('/* === TERM-CORE-END === */'));
const TermCore = new Function(code + '\nreturn TermCore;')();
const {origin, digest, boundary} = JSON.parse(fs.readFileSync(0, 'utf8'));
const ref = i => '\x1b]7373;bt;image;' + (origin + i) + ';256;256;auto;auto;1;0\x07';
const first = '~before' + ref(1) + 'between';
const rest = ref(2) + 'next' + ref(3) + 'after';
assert.equal(boundary, first.length);
assert.equal(createHash('sha256').update(first + rest).digest('hex'), digest);
const term = new TermCore(100, 30);
term.onCellSize = () => [10, 20];
term.feed(first);
term.feed(rest);
const images = [];
for (let i = 0; i < 38; i++) {
  for (const im of term.imagesAt(i) || []) images.push([im.id - origin, i, im.x, im.c, im.r]);
}
assert.deepEqual(images, [[1,0,7,26,13], [2,12,40,26,13], [3,24,70,26,13]]);
assert.deepEqual([term.cx, term.cy], [1,29]);

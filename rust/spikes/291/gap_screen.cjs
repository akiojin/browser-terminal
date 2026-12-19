// Independently rebuild the verified stream; the child receives only
// measurements. Compare the redraw to the same program without loss.
const assert = require('node:assert/strict');
const {createHash} = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const html = fs.readFileSync(path.resolve(__dirname, '../../../src/ui.html'), 'utf8');
const code = html.slice(html.indexOf('/* === TERM-CORE-BEGIN === */'), html.indexOf('/* === TERM-CORE-END === */'));
const TermCore = new Function(code + '\nreturn TermCore;')();
const {case: cut, origin, last, digest} = JSON.parse(fs.readFileSync(0, 'utf8'));
const ref = n => '\x1b]7373;bt;image;' + (origin+n) + ';256;256;auto;auto;1;0\x07';
const first = '~before' + ref(1) + 'between';
const middle = 'next\x1b[?2004h\x1b[38;5;45m彩abcdef';
const visible = {image: middle, reference: middle, csi: '彩abcdef', utf8:'abcdef', text:'def'};
const paint = n => 'p'.repeat(65536) + '\x1b[0m\x1b[2J\x1b[H' + ref(n) + 'afterlive';
const recovered = first + visible[cut] + paint(last);
assert.equal(createHash('sha256').update(recovered).digest('hex'), digest);
function render(data) {
  const term = new TermCore(100, 30, {scrollbackLimit:100});
  term.onCellSize = () => [10, 20];
  term.feed(data);
  const images = [];
  for (let row = 0; row < 30; row++) {
    for (const im of term.imagesAt(term.scrollback.length + row) || []) {
      images.push([im.id - origin, row, im.x, im.c, im.r]);
    }
  }
  return {text:term.screenText(), cursor:[term.cx,term.cy,term.wrapPending], images,
    paste:term.bracketedPaste, alt:term.altActive, wrap:term.wrapMode, cursorKeys:term.appCursor};
}
const control = render(first + ref(2) + middle + paint(3));
const actual = render(recovered);
assert.equal(control.paste, true);
assert.equal(actual.paste, cut === 'image' || cut === 'reference');
assert.equal(actual.images.length, 1);
assert.equal(actual.images[0][0], last);
assert.equal(control.images[0][0], 3);
assert.match(actual.text, /afterlive/);
// Only the image number and a mode set inside the gap may differ.
assert.deepEqual({...actual, paste:true, images:[[3,...actual.images[0].slice(1)]]}, control);

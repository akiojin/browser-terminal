// Compare the observed renderer bytes with and without the cut.
// Only comparisons, positions and counts may leave this process.
'use strict';
const fs = require('node:fs');
const path = require('node:path');
const assert = require('node:assert/strict');
const { isDeepStrictEqual: equal } = require('node:util');
const html = fs.readFileSync(path.resolve(__dirname, '../../../src/ui.html'), 'utf8');
const core = html.slice(html.indexOf('/* === TERM-CORE-BEGIN === */'), html.indexOf('/* === TERM-CORE-END === */'));
const TermCore = new Function(core + '\nreturn TermCore;')();
const {control, samples} = JSON.parse(fs.readFileSync(0, 'utf8'));

function render(bytes, last) {
  const term = new TermCore(100, 30, {scrollbackLimit:100});
  term.onCellSize = () => [10, 20];
  term.feed(new TextDecoder('utf-8', {fatal:true}).decode(Uint8Array.from(bytes)));
  const images = [];
  for (let y = 0; y < 30; y++) {
    for (const im of term.imagesAt(term.scrollback.length + y) || []) {
      images.push([im.id === last ? 'last' : im.id, y, im.x, im.c, im.r]);
    }
  }
  const text = term.screenText();
  assert.ok(text.includes('after'));
  assert.ok(images.some(im => im[0] === 'last'));
  return {view:[text, images], cursor:[term.cx, term.cy, term.wrapPending],
    modes:[term.bracketedPaste, term.altActive, term.wrapMode, term.appCursor]};
}
const before = render(control, 3);
const report = {control_paste:before.modes[0]};
for (const [which, {data, last, skipped, lost, remaining}] of Object.entries(samples)) {
  const after = render(data, last);
  report[which] = {measured:true, last, skipped, lost, remaining, paste:after.modes[0],
    view_equal:equal(before.view, after.view), cursor_equal:equal(before.cursor, after.cursor),
    modes_equal:equal(before.modes, after.modes)};
}
process.stdout.write(JSON.stringify(report));

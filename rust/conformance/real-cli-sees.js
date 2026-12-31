// Whether the page shows what came while its host was away (BT-008 FR-20,
// item 3). Where a CLI prints below what it has printed, the words are in the
// page's own rows. One that keeps the whole screen to itself folds what is
// done into one row (`▸ Ran 18 commands`: Codex 0.180.0), and there both have
// to hold: the page has the same screen as a page that is opened anew and gets
// all of it from the record, and with the fold opened, as its user would, the
// words are there in their order.
'use strict';

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
const FOLD = /^(\s*)▸ .*\b\d+ (commands?|tool calls)\b/;

/// Which of `words` do not follow each other in `text`.
function lacks(text, words) {
  let at = 0;
  return words.filter((word) => {
    const found = text.indexOf(word, at);
    if (found >= 0) at = found + word.length;
    return found < 0;
  });
}
const differ = (one, other) => Array.from({ length: Math.max(one.length, other.length) }, (_, row) => row)
  .filter((row) => one[row] !== other[row]).map((row) => ({ row, page: one[row] ?? null, anew: other[row] ?? null }));

/// The page's screen beside that of a page opened anew. What the program draws
/// between the two looks is no difference, but it could also mend a page that
/// was wrong: each look that was not the same is told, for a person to see.
async function sameAsAnew(view) {
  const looks = [];
  for (let look = 0; look < 5; look++) {
    const before = await view.screen();
    const anew = await view.anew();
    const after = await view.screen();
    const found = differ(before, anew);
    if (!found.length && before.some((row) => row.trim())) return { same: true, looks };
    looks.push(found.slice(0, 10));
    if (!differ(before, after).length) break;
    await sleep(2000);
  }
  return { same: false, looks };
}

/// Opens the folds that are on the screen, one after the other. A click on the
/// row, and where that does nothing (F4, Enter), as Codex has it on the keyboard.
async function open(view) {
  const by = [];
  const opened = async (before) => {
    for (const until = Date.now() + 3000; Date.now() < until; await sleep(100)) {
      if ((await view.screen()).filter((row) => FOLD.test(row)).length < before) return true;
    }
    return false;
  };
  for (let n = 0; n < 10; n++) {
    const screen = await view.screen();
    const folds = screen.filter((row) => FOLD.test(row)).length;
    if (!folds) break;
    const row = screen.findIndex((text) => FOLD.test(text));
    await view.click(row, FOLD.exec(screen[row])[1].length + 3);
    if (await opened(folds)) { by.push('click'); continue; }
    await view.key('F4');
    await sleep(300);
    await view.key('Enter');
    if (!await opened(folds)) { by.push('nothing'); break; }
    by.push('keys');
  }
  return by;
}

/// Whether the words are on the screen in their order, also over several
/// screens: from the newest up.
async function read(view, words) {
  const seen = new Set();
  let ordered = true;
  let last = '';
  let ups = 0;
  for (let n = 0; n < 60; n++) {
    const text = (await view.screen()).join('\n');
    const here = words.map((word) => text.indexOf(`step.cjs ${word}`));
    here.forEach((at, i) => { if (at >= 0) seen.add(words[i]); });
    const places = here.filter((at) => at >= 0);
    ordered = ordered && places.every((at, i) => !i || places[i - 1] < at);
    if (seen.size === words.length || (n && text === last)) break;
    last = text;
    await view.wheel(-1);
    ups++;
    await sleep(200);
  }
  // (Down again: what comes next has to be seen.)
  for (let n = 0; ups && n < ups + 3; n++) await view.wheel(1);
  // (`enter collapse · esc back`, `↓ Back to bottom · esc`: only where it says so,
  // since Escape has another meaning otherwise.)
  for (let n = 0; n < 3 && (await view.screen()).some((row) => /esc back|Back to bottom/.test(row)); n++) {
    await view.key('Escape');
    await sleep(500);
  }
  return { missing: words.filter((word) => !seen.has(word)), ordered };
}

async function sees(view, words) {
  for (const until = Date.now() + 30000; ; await sleep(100)) {
    const text = (await view.rows()).join('');
    const missing = lacks(text, words);
    const full = await view.full();
    if (!missing.length || (full && Date.now() > until - 25000) || Date.now() > until) {
      const said = { ok: words.length > 0 && !missing.length, how: 'rows', missing, times: words.map((word) => text.split(`step.cjs ${word}`).length - 1) };
      if (said.ok || !full || !words.length) return said;
      break;
    }
  }
  const { same, looks } = await sameAsAnew(view);
  const opened = await open(view);
  await view.picture('opened');
  const found = await read(view, words);
  return { ok: same && opened.length > 0 && !found.missing.length && found.ordered, how: 'opened', same, looks, opened, ...found };
}

module.exports = { sees, sameAsAnew };

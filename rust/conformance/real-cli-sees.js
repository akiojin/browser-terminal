// Whether the page shows what came while its host was away (BT-008 FR-20,
// item 3). Where a CLI prints below what it has printed, the words are in the
// page's own rows. One that keeps the whole screen to itself folds what is
// done into one row (`▸ Ran 18 commands`: Codex 0.180.0), and there both have
// to hold: the page has the same screen as a page that is opened anew and gets
// all of it from the record, and with the fold opened, as its user would, the
// words are there in their order.
'use strict';

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
// What is folded: commands, and else a whole turn (never one command alone).
const COMMANDS = /^(\s*)▸ .*\b\d+ (commands?|tool calls)\b/;
const ANY = /^(\s*)▸ (?!Ran node step\.cjs)/;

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

/// The screen once it has stayed as it is for 3 s.
async function settled(view) {
  let last = await view.screen();
  for (let since = Date.now(), until = since + 30000; Date.now() < until && Date.now() - since < 3000; await sleep(200)) {
    const now = await view.screen();
    if (differ(last, now).length) since = Date.now();
    last = now;
  }
  return last;
}

/// The page's screen beside that of a page opened anew. One look: whatever is
/// drawn after it could also mend a page that was wrong. (A second page that
/// was slow to get everything is opened once more, while the first is as it was.)
async function sameAsAnew(view) {
  const before = await settled(view);
  await view.picture('before-anew');
  const looks = [];
  for (let look = 0; look < 2; look++) {
    const found = differ(before, await view.anew());
    if (!found.length) return { same: before.some((row) => row.trim()), looks };
    looks.push(found.slice(0, 10));
    const drawn = differ(before, await view.screen());
    if (drawn.length) {
      looks.push({ the_page_changed_meanwhile: drawn.slice(0, 10) });
      break;
    }
  }
  return { same: false, looks };
}

async function changes(view, before, ms) {
  for (const until = Date.now() + ms; Date.now() < until; await sleep(50)) {
    if (differ(before, await view.screen()).length) return true;
  }
  return false;
}

/// Opens the folds that are on the screen, one after the other. A click on the
/// row, and where that does nothing (F4, Enter), as Codex has it on the keyboard.
async function open(view, fold) {
  const by = [];
  for (let n = 0; n < 10; n++) {
    const screen = await settled(view);
    const row = screen.findIndex((text) => fold.test(text));
    if (row < 0) break;
    const unfolded = async () => await changes(view, screen, 3000) && !(await settled(view)).includes(screen[row]);
    await view.click(row, fold.exec(screen[row])[1].length + 3);
    if (await unfolded()) { by.push('click'); continue; }
    await view.key('F4');
    await sleep(300);
    await view.key('Enter');
    if (!await unfolded()) { by.push('nothing'); break; }
    by.push('keys');
  }
  return by;
}

/// Scrolls until the screen stays the same.
async function toTheEnd(view, way) {
  for (let n = 0; n < 200; n++) {
    const before = await view.screen();
    await view.wheel(way);
    if (!await changes(view, before, 800)) return;
  }
}

/// Whether the words are on the screen in their order, also over several
/// screens: from the bottom up. (A list that is opened grows below the screen.)
async function read(view, words) {
  const seen = new Set();
  let ordered = true;
  await toTheEnd(view, 1);
  for (let n = 0; n < 200; n++) {
    const screen = await view.screen();
    const text = screen.join('\n');
    const here = words.map((word) => text.search(new RegExp(`step\\.cjs ${word}\\b`)));
    here.forEach((at, i) => { if (at >= 0) seen.add(words[i]); });
    const places = here.filter((at) => at >= 0);
    ordered = ordered && places.every((at, i) => !i || places[i - 1] < at);
    if (seen.size === words.length) break;
    await view.wheel(-1);
    if (!await changes(view, screen, 800)) break;
  }
  return { missing: words.filter((word) => !seen.has(word)), ordered };
}

/// Back to where the newest is: what comes next has to be seen. (`enter collapse
/// · esc back`, `↓ Back to bottom · esc`: Escape only where the screen says so,
/// since it has another meaning otherwise.)
async function back(view) {
  await toTheEnd(view, 1);
  for (let n = 0; n < 3; n++) {
    const screen = await settled(view);
    if (!screen.some((row) => /esc back|Back to bottom/.test(row))) break;
    await view.key('Escape');
    if (!await changes(view, screen, 3000)) break;
  }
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
  const opened = await open(view, COMMANDS);
  let found = await read(view, words);
  if (found.missing.length && !opened.includes('nothing')) {
    opened.push(...await open(view, ANY));
    found = await read(view, words);
  }
  await view.picture('opened');
  await back(view);
  return { ok: same && opened.length > 0 && !found.missing.length && found.ordered, how: 'opened', same, looks, opened, ...found };
}

module.exports = { sees };

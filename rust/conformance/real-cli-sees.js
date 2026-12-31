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
const ANY = /^(\s*)▸ (?!Ran .*step\.cjs)/;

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

/// Opens the fold in that row: a click, and where that does nothing (F4, Enter),
/// as Codex has it on the keyboard. (Another can be called the same.)
async function unfold(view, screen, row, fold) {
  if (!fold.test(screen[row] ?? '')) return 'moved';
  const same = (rows) => rows.filter((text) => text === screen[row]).length;
  const opened = async () => await changes(view, screen, 3000) && same(await settled(view)) < same(screen);
  await view.click(row, fold.exec(screen[row])[1].length + 3);
  if (await opened()) return 'click';
  await view.key('F4');
  await sleep(300);
  await view.key('Enter');
  return await opened() ? 'keys' : 'nothing';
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
/// screens: from the bottom up, and what is folded is opened on the way. (What
/// is opened grows below the screen: that part comes first then.)
async function read(view, words, fold, by) {
  const seen = new Set();
  let ordered = true;
  await toTheEnd(view, 1);
  for (let n = 0; n < 300; n++) {
    const screen = await view.screen();
    const text = screen.join('\n');
    const here = words.map((word) => text.search(new RegExp(`step\\.cjs ${word}\\b`)));
    here.forEach((at, i) => { if (at >= 0) seen.add(words[i]); });
    const places = here.filter((at) => at >= 0);
    ordered = ordered && places.every((at, i) => !i || places[i - 1] < at);
    if (seen.size === words.length) break;
    const row = screen.findLastIndex((line) => fold.test(line));
    if (row >= 0 && by.length < 40 && !by.includes('nothing')) {
      by.push(await unfold(view, await settled(view), row, fold));
      if (by.at(-1) !== 'nothing') {
        await toTheEnd(view, 1);
        continue;
      }
    }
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

async function sees(view, words, all = []) {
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
  const opened = [];
  let found = await read(view, words, COMMANDS, opened);
  if (found.missing.length && !opened.includes('nothing')) found = await read(view, words, ANY, opened);
  // (All that it ran, not only while the host was away: told, not judged.)
  const others = all.length ? (await read(view, all, COMMANDS, opened)).missing : undefined;
  await view.picture('opened');
  await back(view);
  return { ok: same && !found.missing.length && found.ordered, how: 'opened', same, looks, opened, ...found, of_all_not_seen: others };
}

/// Whether the rows show an answer to a new order that nobody typed: the word
/// that the command printed, or, where the CLI keeps the screen to itself and
/// folds what the command printed too, its own row that it has run it. (What
/// was typed says `run this command: node …` and not `Ran node …`.)
function answered(rows, word, order, full) {
  if (rows.join('').includes(word)) return 'word';
  const ran = new RegExp(`^\\s*[▸▾•] Ran .*\\bstep\\.cjs ${order}\\b`);
  return full && order && rows.some((row) => ran.test(row)) ? 'ran' : null;
}

/// Waits for that. A CLI that wrote something of its own at the end can have
/// folded all that it did into one row (`▸ Worked for 4s`): that is opened then.
async function answers(view, word, order) {
  for (const until = Date.now() + 30000; Date.now() < until; await sleep(100)) {
    const how = answered(await view.rows(), word, order, await view.full());
    if (how) return { ok: true, how };
  }
  // From the bottom up to where the order was typed, and no further: what is
  // above that is of an older one. (What is opened grows below the screen.)
  const opened = [];
  if (!await view.full()) return { ok: false, how: null, opened };
  await toTheEnd(view, 1);
  for (let n = 0; n < 100; n++) {
    const screen = await settled(view);
    const how = answered(screen, word, order, true);
    if (how) return { ok: true, how, opened };
    const typed = screen.findLastIndex((line) => line.includes(`run this command: node step.cjs ${order}`));
    const row = screen.findLastIndex((line, at) => at > typed && ANY.test(line));
    if (row >= 0 && opened.length < 5) {
      opened.push(await unfold(view, screen, row, ANY));
      if (opened.at(-1) === 'nothing') break;
      await toTheEnd(view, 1);
      continue;
    }
    if (typed >= 0) break;
    await view.wheel(-1);
    if (!await changes(view, screen, 800)) break;
  }
  return { ok: false, how: null, opened };
}

module.exports = { sees, answers, answered };

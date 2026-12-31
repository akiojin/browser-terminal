// The page beside a real agent CLI whose host is replaced or lost (BT-008
// FR-20, item 3): one document, never loaded again, that has to come back to
// its tab by itself, show what was printed meanwhile and take new input.
//
//   node real-cli.js <http://host:port> <token> <session> <directory for pictures>
//
// Started by `rust/tests/support/real_cli.rs`, which does all the rest. It
// writes one word a line and gets one line of JSON for each:
//
//   {"do":"type","text":…}            typed as a person does, then Enter
//   {"do":"back"}                     waits until the page is connected again
//   {"do":"shows","word":…}           waits for a word in the page's own rows
//   {"do":"sees","words":[…]}         the same for all of them, in this order
//                                     (what that is where a CLI folds them:
//                                     real-cli-sees.js)
//   {"do":"narrow"}                   other columns and back: rows and pictures
//   {"do":"state"}                    where the page is, when something went wrong
//   {"do":"quit"}
'use strict';

const path = require('path');
const readline = require('readline');
const { sleep } = require('./lib');
const { launchBrowser, allLines, attached } = require('./ui');
const { sees } = require('./real-cli-sees');

const [base, token, session, pictures] = process.argv.slice(2);
const say = (answer) => process.stdout.write(`${JSON.stringify(answer)}\n`);
const picture = (page, name) => page.screenshot({ path: path.join(pictures, `${name}.png`) });

async function shows(page, word) {
  const until = Date.now() + 30000;
  while (Date.now() < until) {
    // (A narrow terminal breaks a word across two rows.)
    if ((await allLines(page)).join('').includes(word)) return true;
    await sleep(100);
  }
  return false;
}

// How often the server said that output is lost.
let lost = 0;
// Whether a row of the terminal was clicked: it has the keyboard then, and a
// click in its middle would open or close another.
let clicked = false;

const steps = {
  async sees(page, { words }) {
    return sees({
      rows: () => allLines(page),
      screen: () => page.evaluate(() => Array.from({ length: term.rows }, (_, row) => term.lineText(row).replace(/\s+$/, ''))),
      full: () => page.evaluate(() => term.altActive),
      // (A browser of its own, which has nothing of this one's.)
      async anew() {
        const other = await (await page.context().browser().newContext({ viewport: page.viewportSize() })).newPage();
        try {
          await other.goto(`${base}/?token=${encodeURIComponent(token)}&session=${session}`);
          await attached(other, session);
          let last = null;
          for (const until = Date.now() + 15000; Date.now() < until; await sleep(500)) {
            const now = await other.evaluate(() => Array.from({ length: term.rows }, (_, row) => term.lineText(row).replace(/\s+$/, '')));
            if (last && now.some(Boolean) && now.join('\n') === last.join('\n')) break;
            last = now;
          }
          await picture(other, 'anew');
          return last;
        } finally { await other.context().close(); }
      },
      async click(row, column) {
        const at = await page.evaluate(([y, x]) => {
          const box = termEl.getBoundingClientRect();
          const style = getComputedStyle(termEl);
          return { x: box.left + (parseFloat(style.paddingLeft) || 0) + (x + 0.5) * charW, y: box.top + (parseFloat(style.paddingTop) || 0) + (y + 0.5) * lineH };
        }, [row, column]);
        await page.mouse.click(at.x, at.y);
        clicked = true;
      },
      key: (name) => page.keyboard.press(name),
      async wheel(way) { await page.hover('#termwrap'); await page.mouse.wheel(0, way * 200); },
      picture: (name) => picture(page, name),
    }, words);
  },
  async type(page, { text }) {
    if (!clicked) await page.click('#termwrap');
    await page.keyboard.type(text, { delay: 5 });
    // (A CLI takes an Enter that comes with the text for a line break.)
    await sleep(500);
    await page.keyboard.press('Enter');
    return { ok: true };
  },
  async state(page) {
    await picture(page, 'state');
    return {
      ok: true,
      rows: (await allLines(page)).filter((line) => line.trim()).slice(-20),
      page: await page.evaluate(() => ({
        title: document.title,
        focus: document.activeElement && (document.activeElement.id || document.activeElement.tagName),
        text: document.body.innerText.slice(0, 1500),
      })),
    };
  },
  async back(page) {
    const from = Date.now();
    await attached(page, session);
    const same = await page.evaluate(() => window.__document === 'the first one');
    await picture(page, 'back');
    return { ok: same, ms: Date.now() - from };
  },
  async shows(page, { word }) {
    return { ok: await shows(page, word) };
  },
  async narrow(page) {
    const at = [];
    for (const [name, width] of [['wide', 1200], ['narrow', 700], ['wide-again', 1200]]) {
      await page.setViewportSize({ width, height: 800 });
      await sleep(2000);
      await picture(page, name);
      at.push({ name, lines: (await allLines(page)).filter((line) => line.trim()) });
    }
    return { ok: true, at };
  },
};

async function main() {
  const browser = await launchBrowser();
  try {
    const page = await browser.newPage({ viewport: { width: 1200, height: 800 } });
    const errors = [];
    page.on('pageerror', (e) => errors.push(String(e.message)));
    page.on('websocket', (socket) => socket.on('framereceived', ({ payload }) => {
      if (typeof payload === 'string' && payload.startsWith('{"type":"history_lost"')) lost += 1;
    }));
    await page.goto(`${base}/?token=${encodeURIComponent(token)}&session=${session}`);
    await attached(page, session);
    await page.evaluate(() => { window.__document = 'the first one'; });
    say({ ok: true });
    for await (const line of readline.createInterface({ input: process.stdin })) {
      const step = JSON.parse(line);
      if (step.do === 'quit') break;
      try {
        say({ ...await steps[step.do](page, step), lost, errors: errors.splice(0) });
      } catch (e) {
        say({ ok: false, why: String(e.message || e) });
      }
    }
  } finally {
    await browser.close();
  }
}

main().then(() => process.exit(0), (e) => {
  say({ ok: false, why: String((e && e.stack) || e) });
  process.exit(1);
});

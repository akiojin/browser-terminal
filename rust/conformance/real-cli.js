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
//   {"do":"narrow"}                   other columns and back: rows and pictures
//   {"do":"state"}                    where the page is, when something went wrong
//   {"do":"quit"}
'use strict';

const path = require('path');
const readline = require('readline');
const { sleep } = require('./lib');
const { launchBrowser, allLines, attached } = require('./ui');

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

const steps = {
  async sees(page, { words }) {
    const until = Date.now() + 30000;
    for (;;) {
      const text = (await allLines(page)).join('');
      let at = 0;
      const missing = words.filter((word) => {
        const found = text.indexOf(word, at);
        if (found >= 0) at = found + word.length;
        return found < 0;
      });
      if (!missing.length || Date.now() > until) {
        return { ok: words.length > 0 && !missing.length, missing, times: words.map((word) => text.split(`step.cjs ${word}`).length - 1) };
      }
      await sleep(100);
    }
  },
  async type(page, { text }) {
    await page.click('#termwrap');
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

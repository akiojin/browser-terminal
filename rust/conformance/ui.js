// UI checks (Playwright, headless): open the server's page — the repo's
// ui.html, unchanged — in a real browser, create a session, type, and read
// what the page actually rendered (the DOM text of the terminal rows).
//
// The Japanese checks compare the rendered string itself. Garbled output is
// still valid UTF-8 (spike S5), so "it decoded" proves nothing.
//
// The browser is the installed Edge (or Chrome) through playwright-core, so
// no browser download is needed.
'use strict';

const fs = require('fs');
const path = require('path');
const { chromium } = require('playwright-core');
const { JP_TEXT, sleep, startServer, stopServer, request, assert, assertEq, runChecks, checkIssue73, markerCommand, readMarked } = require('./lib');

const OUT_DIR = path.join(__dirname, 'out');

async function launchBrowser() {
  const errors = [];
  for (const channel of ['msedge', 'chrome']) {
    try {
      return await chromium.launch({ channel, headless: true });
    } catch (e) {
      errors.push(`${channel}: ${String(e.message).split('\n')[0]}`);
    }
  }
  throw new Error(`no browser to drive (tried Edge and Chrome): ${errors.join('; ')}`);
}

// The terminal rows as rendered, right-trimmed.
function rows(page) {
  return page.evaluate(() =>
    Array.from(document.querySelectorAll('#term > .trow')).map((el) => el.textContent.replace(/\s+$/, '')));
}

// Scrollback + screen as the UI's own terminal model holds them — used to
// find a line that has scrolled off the visible rows.
function allLines(page) {
  return page.evaluate(() => {
    const lines = [];
    const total = term.scrollback.length + term.rows;
    for (let i = 0; i < total; i++) {
      lines.push((i < term.scrollback.length
        ? term.scrollback[i].map((c) => (c && c.w !== 0 ? c.t : '')).join('')
        : term.lineText(i - term.scrollback.length)).replace(/\s+$/, ''));
    }
    return lines;
  });
}

async function waitRows(page, pred, timeoutMs = 30000) {
  const deadline = Date.now() + timeoutMs;
  let last = [];
  while (Date.now() < deadline) {
    last = await rows(page);
    if (pred(last)) return last;
    await sleep(100);
  }
  return null;
}

// Type a command on the page's keyboard and press Enter.
async function type(page, command) {
  await page.keyboard.type(command, { delay: 5 });
  await page.keyboard.press('Enter');
}

const count = (list, line) => list.filter((l) => l === line).length;

const UI_CHECKS = [
  {
    id: 'U01', title: 'the page opens with the token and creates a session',
    async run(ctx) {
      const { page, s } = ctx;
      await page.goto(`${s.base}/?token=${s.token}`);
      const connected = await page.waitForFunction(
        () => typeof sessionId !== 'undefined' && sessionId && ws && ws.readyState === 1, null, { timeout: 30000 });
      assert(connected, 'the page connected');
      ctx.id = await page.evaluate(() => sessionId);
      const list = await (await request(s, 'GET', '/sessions')).json();
      assertEq(list.map((x) => x.id), [ctx.id], 'the server has exactly the session the page shows');
      // The token is dropped from the address bar and the session id pinned.
      const url = new URL(page.url());
      assertEq([url.searchParams.get('token'), url.searchParams.get('session')], [null, ctx.id], 'address bar');
      assert(await waitRows(page, (r) => r.some((l) => /^PS .*>/.test(l))), 'a PowerShell prompt rendered');
      await page.click('#termwrap');
      return `session ${ctx.id}`;
    },
  },
  {
    id: 'U02', title: 'typing `echo hello` renders hello',
    async run({ page }) {
      await type(page, 'echo hello');
      const r = await waitRows(page, (x) => count(x, 'hello') === 1);
      assert(r, `no row reading exactly "hello"; rows: ${JSON.stringify((await rows(page)).filter(Boolean))}`);
      assert(r.some((l) => l.endsWith('echo hello')), 'the typed line is echoed');
    },
  },
  {
    id: 'U03', title: 'Japanese (Unicode console API) renders as the exact string',
    async run({ page }) {
      await type(page, 'cd $env:BT_CONF_DIR');
      await type(page, 'Get-Content -Encoding utf8 jp.txt');
      const r = await waitRows(page, (x) => count(x, JP_TEXT) === 1);
      assert(r, `no row reading exactly "${JP_TEXT}"; rows: ${JSON.stringify((await rows(page)).filter(Boolean))}`);
      return `rendered row: ${JP_TEXT}`;
    },
  },
  {
    id: 'U04', title: 'Japanese (UTF-8 bytes from a native program, #73) renders as the exact string',
    // Known Issue #73 on the Node server: the console output code page
    // stays as it finds it, and the bytes are decoded as CP932 on a
    // Japanese system. What counts as that known FAIL is decided in
    // checkIssue73.
    async run({ page, s }) {
      const exec = async (command, tag, after) => {
        // Rows are the whole screen; each tag is used once, so the marker
        // row identifies this command's output.
        await type(page, markerCommand(command, tag, after));
        let got = null;
        await waitRows(page, (x) => (got = readMarked(x, tag)));
        assert(got, `the command did not complete: ${command}`);
        return got;
      };
      return (await checkIssue73(s.kind, exec, JP_TEXT)).replace(/^printed/, 'rendered row');
    },
  },
  {
    id: 'U05', title: 'Japanese typed into the page round-trips and renders exactly',
    async run({ page }) {
      // insertText delivers text the way an IME commit does (input event).
      await page.keyboard.insertText(`echo ('[' + '${JP_TEXT}' + ']')`);
      await page.keyboard.press('Enter');
      const r = await waitRows(page, (x) => count(x, `[${JP_TEXT}]`) === 1);
      assert(r, `no row reading exactly "[${JP_TEXT}]"; rows: ${JSON.stringify((await rows(page)).filter(Boolean))}`);
    },
  },
  {
    id: 'U06', title: 'resizing the window resizes the shell',
    async run({ page }) {
      await page.setViewportSize({ width: 1500, height: 900 });
      await sleep(600); // the page debounces its resize message
      const wide = await page.evaluate(() => ({ cols: term.cols, rows: term.rows }));
      await type(page, "echo ('W='+[Console]::WindowWidth+';H='+[Console]::WindowHeight)");
      const want = `W=${wide.cols};H=${wide.rows}`;
      assert(await waitRows(page, (x) => x.includes(want)), `no row "${want}"`);
      await page.setViewportSize({ width: 900, height: 600 });
      await sleep(600);
      const small = await page.evaluate(() => ({ cols: term.cols, rows: term.rows }));
      assert(small.cols < wide.cols && small.rows < wide.rows, `the grid shrank: ${JSON.stringify([wide, small])}`);
      await type(page, "echo ('w2='+[Console]::WindowWidth+';h2='+[Console]::WindowHeight)");
      const want2 = `w2=${small.cols};h2=${small.rows}`;
      assert(await waitRows(page, (x) => x.includes(want2)), `no row "${want2}"`);
      return `${wide.cols}x${wide.rows} -> ${small.cols}x${small.rows}`;
    },
  },
  {
    id: 'U07', title: 'reopening the session reattaches: the replay restores the earlier output',
    async run({ page, s, id }) {
      // Not page.reload(): the page drops the token from the address bar,
      // so a plain reload lands on the token form (on both servers).
      await page.goto(`${s.base}/?token=${s.token}&session=${id}`);
      await page.waitForFunction((want) => typeof sessionId !== 'undefined' && sessionId === want && ws && ws.readyState === 1,
        id, { timeout: 30000 });
      const deadline = Date.now() + 15000;
      let lines = [];
      while (Date.now() < deadline) {
        lines = await allLines(page);
        if (lines.includes('hello') && lines.includes(`[${JP_TEXT}]`)) break;
        await sleep(200);
      }
      assert(lines.includes('hello'), 'hello is back after reopening');
      assert(lines.includes(`[${JP_TEXT}]`), 'the Japanese line is back after reopening');
      // How often the line shows is reported, not asserted: the earlier
      // window resizes made ConPTY repaint the screen into the stream, so
      // the replay legitimately carries the line more than once — on both
      // servers alike. The side-by-side report shows the two counts.
      return `"hello" lines after the replay: ${count(lines, 'hello')}`;
    },
  },
  {
    id: 'U08', title: 'switching sessions does not leak the option label or stray text into the terminal (#78)',
    async run({ page, id }) {
      // A second session, created the way the page's New button does it.
      const [popup] = await Promise.all([
        page.waitForEvent('popup'),
        page.click('#new'),
      ]);
      await popup.waitForFunction(
        () => typeof sessionId !== 'undefined' && sessionId && ws && ws.readyState === 1, null, { timeout: 30000 });
      const idB = await popup.evaluate(() => sessionId);
      await popup.close();
      await page.waitForFunction((want) =>
        Array.from(document.querySelectorAll('#sessions option')).some((o) => o.value === want),
        idB, { timeout: 15000 });
      const label = await page.evaluate((want) => {
        const opt = Array.from(document.querySelectorAll('#sessions option')).find((o) => o.value === want);
        return opt ? opt.textContent : '';
      }, idB);
      assert(label, 'the new session appears in the select');
      // The realistic path: terminal focused, then the select operated by
      // keyboard — type the label, confirm with Enter. However much of the
      // label the browser lets stray into the input path, none of it may
      // reach the newly attached terminal.
      await page.click('#termwrap');
      await page.focus('#sessions');
      await page.keyboard.type(label, { delay: 20 });
      await page.keyboard.press('Enter');
      let switched = true;
      try {
        await page.waitForFunction((want) => typeof sessionId !== 'undefined' && sessionId === want,
          idB, { timeout: 5000 });
      } catch (e) { switched = false; }
      if (!switched) {
        await page.selectOption('#sessions', idB);
        await page.waitForFunction((want) => typeof sessionId !== 'undefined' && sessionId === want,
          idB, { timeout: 15000 });
      }
      await sleep(800);
      const fragment = label.slice(2); // the leading chars operate the dropdown
      let lines = await allLines(page);
      assert(!lines.some((l) => l.includes(fragment)),
        `the label fragment ${JSON.stringify(fragment)} reached the terminal: ${JSON.stringify(lines.filter(Boolean).slice(-6))}`);
      // The invariant, deterministically: text landing in the IME textarea
      // in the same task as the switch (before the attach settles) is
      // dropped, the textarea is left empty, and the next genuine typing
      // does not flush it into the now-attached session.
      await page.evaluate((want) => {
        const sel = document.getElementById('sessions');
        sel.value = want;
        sel.dispatchEvent(new Event('change'));
        const imeEl = document.getElementById('ime');
        imeEl.value = 'LEAKPROBE78';
        imeEl.dispatchEvent(new Event('input'));
      }, id);
      await page.waitForFunction((want) => typeof sessionId !== 'undefined' && sessionId === want && ws && ws.readyState === 1,
        id, { timeout: 15000 });
      await sleep(500);
      const leftover = await page.evaluate(() => document.getElementById('ime').value);
      assertEq(leftover, '', 'the IME textarea after the switch');
      // Focus stays with the select after a switch (the page no longer
      // steals it — that steal was the leak's second half), so click the
      // terminal the way a person does before typing.
      await page.click('#termwrap');
      await type(page, 'echo AFTERSWITCH');
      assert(await waitRows(page, (x) => x.includes('AFTERSWITCH')), 'typing works after the switch');
      lines = await allLines(page);
      assert(!lines.some((l) => l.includes('LEAKPROBE78')),
        `the probe text reached the terminal: ${JSON.stringify(lines.filter(Boolean).slice(-6))}`);
      return `keyboard switch ${switched ? 'worked' : 'fell back to selectOption'}; no leak of ${JSON.stringify(label)} or the probe text`;
    },
  },
  {
    id: 'U09', title: 'the page raised no script errors',
    async run({ pageErrors }) {
      assertEq(pageErrors, [], 'page errors');
    },
  },
];

// Run every UI check against `kind`.
async function runUi(kind, log = console.log) {
  const s = await startServer(kind);
  let browser;
  try {
    browser = await launchBrowser();
    const page = await browser.newPage({ viewport: { width: 1200, height: 800 } });
    const pageErrors = [];
    page.on('pageerror', (e) => pageErrors.push(String(e.message)));
    const results = await runChecks(UI_CHECKS, { s, page, pageErrors }, log);
    try {
      fs.mkdirSync(OUT_DIR, { recursive: true });
      await page.screenshot({ path: path.join(OUT_DIR, `ui-${kind}.png`) });
    } catch (_) { /* evidence only */ }
    return results;
  } finally {
    if (browser) await browser.close().catch(() => {});
    await stopServer(s);
  }
}

module.exports = { runUi, UI_CHECKS };

if (require.main === module) {
  const kind = process.argv[2] || 'rust';
  runUi(kind).then((results) => {
    const bad = results.filter((r) => r.verdict !== r.expect);
    console.log(`${kind}: ${results.length - bad.length}/${results.length} as expected`);
    process.exit(bad.length ? 1 : 0);
  }).catch((e) => { console.error(e); process.exit(2); });
}

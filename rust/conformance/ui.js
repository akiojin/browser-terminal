// UI checks (Playwright, headless): open the server's page — the repo's
// ui.html, unchanged — in a real browser, create a session, type, and read
// what the page actually rendered (the DOM text of the terminal rows).
//
// U08 onwards: the session tabs and the past sessions (Issue #72; BT-003
// FR-21..FR-33) — create, switch (with the input guard of Issue #78),
// a shell that exits, close, reopen, delete, and a restart.
//
// The Japanese checks compare the rendered string itself. Garbled output is
// still valid UTF-8 (spike S5), so "it decoded" proves nothing.
//
// The browser is the installed Edge (or Chrome) through playwright-core, so
// no browser download is needed.
'use strict';

const fs = require('fs');
const net = require('net');
const path = require('path');
const { chromium } = require('playwright-core');
const {
  JP_TEXT, sleep, startServer, stopServer, request, assert, assertEq, runChecks, checkIssue73, markerCommand, readMarked,
  readStore, wsOpen, readAudit, pollFor, CheckError, POSIX, PROMPT_RE, sh, streamLines,
} = require('./lib');

const OUT_DIR = path.join(__dirname, 'out');

// BT_CONF_BROWSER names a Chromium-family executable to use instead.
async function launchBrowser() {
  const errors = [];
  const tries = process.env.BT_CONF_BROWSER
    ? [['BT_CONF_BROWSER', { executablePath: process.env.BT_CONF_BROWSER }]]
    : ['msedge', 'chrome'].map((channel) => [channel, { channel }]);
  for (const [what, how] of tries) {
    try {
      return await chromium.launch({ ...how, headless: true });
    } catch (e) {
      errors.push(`${what}: ${String(e.message).split('\n')[0]}`);
    }
  }
  throw new Error(`no browser to drive (tried ${tries.map((t) => t[0]).join(', ')}): ${errors.join('; ')}`);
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

// Type a line on the page's keyboard, as it is, and press Enter.
async function typeRaw(page, line) {
  await page.keyboard.type(line, { delay: 5 });
  await page.keyboard.press('Enter');
}

// Type a command (written in the PowerShell dialect, typed in the dialect
// of the run's shell) and press Enter.
const type = (page, command) => typeRaw(page, sh(command));

const count = (list, line) => list.filter((l) => l === line).length;

// --- session tabs and past sessions (Issue #72, BT-003 FR-21..FR-31) ----------

const REOPEN_LINE = '--- session reopened; the previous shell and its programs ended ---';
const RESTORE_LINE = '--- session restored after restart; the previous shell and its programs ended ---';

// The tab bar as rendered: one entry per tab, in order.
function tabs(page) {
  return page.evaluate(() => Array.from(document.querySelectorAll('#tabs .tab')).map((el) => ({
    id: el.dataset.id,
    text: el.querySelector('.tname').textContent,
    active: el.classList.contains('active'),
    selected: el.getAttribute('aria-selected'),
    state: el.dataset.state,
  })));
}

async function waitTabs(page, pred, timeoutMs = 20000) {
  const deadline = Date.now() + timeoutMs;
  let last = [];
  while (Date.now() < deadline) {
    last = await tabs(page);
    if (pred(last)) return last;
    await sleep(100);
  }
  throw new CheckError(`the tab bar never got there; tabs: ${JSON.stringify(last)}`);
}

// Resolve once the page is attached to `id` (any session other than
// `not`, when `id` is null) with an open socket; the attached id.
async function attached(page, id, not = null) {
  await page.waitForFunction(([want, avoid]) =>
    typeof sessionId !== 'undefined' && sessionId && ws && ws.readyState === 1 &&
      (want ? sessionId === want : sessionId !== avoid), [id, not], { timeout: 30000 });
  return page.evaluate(() => sessionId);
}

// What the page shows for the attached session: the active tab, the
// browser tab title, the ?session= parameter.
async function shown(page) {
  const active = (await tabs(page)).filter((t) => t.active);
  return { active: active.map((t) => t.id), title: await page.title(), param: new URL(page.url()).searchParams.get('session') };
}

// The active tab, the title and the address bar all name `id` / `label`.
async function assertShown(page, id, label, what) {
  const deadline = Date.now() + 15000;
  let got;
  for (;;) {
    got = await shown(page);
    if (got.active.length === 1 && got.active[0] === id && got.title.endsWith(label) && got.param === id) return;
    if (Date.now() >= deadline) break;
    await sleep(100);
  }
  throw new CheckError(`${what}: expected the active tab, the title (…${label}) and ?session= to follow ${id}; got ${JSON.stringify(got)}`);
}

const openSessions = async (s) => (await request(s, 'GET', '/sessions')).json();
// The past sessions the server lists.
async function pastSessions(s) {
  const res = await request(s, 'GET', '/past-sessions');
  assertEq(res.status, 200, 'GET /past-sessions');
  return (await res.json()).sessions;
}

function processAlive(pid) {
  try { process.kill(pid, 0); return true; } catch (_) { return false; }
}

// Wait for a prompt, then run `command` in the attached session and wait
// for the row reading exactly `expected`.
async function runInTab(page, command, expected) {
  await page.click('#termwrap');
  assert(await waitRows(page, (r) => r.some((l) => PROMPT_RE.test(l))), 'no shell prompt in the tab');
  await type(page, command);
  const deadline = Date.now() + 30000;
  while (Date.now() < deadline) {
    if ((await allLines(page)).includes(expected)) return;
    await sleep(100);
  }
  throw new CheckError(`no line reading exactly "${expected}" after: ${command}`);
}

// The pid of the attached session's shell.
async function shellPid(page, tag) {
  await page.click('#termwrap');
  await type(page, `echo ('${tag}='+$PID)`);
  const re = new RegExp(`^${tag}=(\\d+)$`);
  const deadline = Date.now() + 30000;
  while (Date.now() < deadline) {
    const hit = (await allLines(page)).map((l) => re.exec(l)).find(Boolean);
    if (hit) return Number(hit[1]);
    await sleep(100);
  }
  throw new CheckError('the shell did not report its pid');
}

// Click the × of tab `id`.
const closeTab = (page, id) => page.click(`#tabs .tab[data-id="${id}"] .tclose`);

// The Past sessions section of the shared Tabs dialog.
function pastDialog(page) {
  return page.evaluate(() => ({
    open: document.getElementById('tabsdlg').open && !document.getElementById('pastsection').hidden,
    rows: Array.from(document.querySelectorAll('#pastlist .prow')).map((el) => ({
      id: el.dataset.id,
      name: el.querySelector('.pname').textContent,
      meta: el.querySelector('.pmeta').textContent,
      buttons: Array.from(el.querySelectorAll('button')).map((b) => b.getAttribute('aria-label') || (b.classList.contains('preopen') ? b.title : b.textContent)),
    })),
    empty: (document.querySelector('#pastlist .pempty') || {}).textContent || null,
    note: document.getElementById('pastnote').textContent,
  }));
}

async function waitPastDialog(page, pred, timeoutMs = 15000) {
  const deadline = Date.now() + timeoutMs;
  let last;
  while (Date.now() < deadline) {
    last = await pastDialog(page);
    if (pred(last)) return last;
    await sleep(100);
  }
  throw new CheckError(`the Past sessions dialog never got there: ${JSON.stringify(last)}`);
}

// (In the page.) The note after a return: what was typed meanwhile was not sent.
const notSent = () => {
  const note = document.getElementById('tabnote');
  return note.getClientRects().length > 0 && /was not sent/.test(note.textContent);
};
const UI_CHECKS = [
  {
    id: 'U01', title: 'the page, opened with the token and session=new, creates a session',
    async run(ctx) {
      const { page, s } = ctx;
      await page.goto(`${s.base}/?token=${s.token}&session=new`);
      const connected = await page.waitForFunction(
        () => typeof sessionId !== 'undefined' && sessionId && ws && ws.readyState === 1, null, { timeout: 30000 });
      assert(connected, 'the page connected');
      ctx.id = await page.evaluate(() => sessionId);
      const list = await (await request(s, 'GET', '/sessions')).json();
      assertEq(list.map((x) => x.id), [ctx.id], 'the server has exactly the session the page shows');
      // The token is dropped from the address bar and the session id pinned.
      const url = new URL(page.url());
      assertEq([url.searchParams.get('token'), url.searchParams.get('session')], [null, ctx.id], 'address bar');
      assert(await waitRows(page, (r) => r.some((l) => PROMPT_RE.test(l))), 'a shell prompt rendered');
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
    // Issue #73: where the console output code page stays as the server
    // finds it, the bytes are decoded as CP932 on a Japanese system. The
    // server sets it to UTF-8; what is asserted is in checkIssue73.
    async run({ page }) {
      const exec = async (command, tag, after) => {
        // Rows are the whole screen; each tag is used once, so the marker
        // row identifies this command's output.
        await typeRaw(page, markerCommand(command, tag, after));
        let got = null;
        await waitRows(page, (x) => (got = readMarked(x, tag)));
        assert(got, `the command did not complete: ${command}`);
        return got;
      };
      return (await checkIssue73(exec, JP_TEXT)).replace(/^printed/, 'rendered row');
    },
  },
  {
    id: 'U05', title: 'Japanese typed into the page round-trips and renders exactly',
    async run({ page }) {
      // insertText delivers text the way an IME commit does (input event).
      await page.keyboard.insertText(sh(`echo ('[' + '${JP_TEXT}' + ']')`));
      await page.keyboard.press('Enter');
      const r = await waitRows(page, (x) => count(x, `[${JP_TEXT}]`) === 1);
      assert(r, `no row reading exactly "[${JP_TEXT}]"; rows: ${JSON.stringify((await rows(page)).filter(Boolean))}`);
    },
  },
  {
    id: 'U06', title: 'resizing the window resizes the shell',
    async run({ page }) {
      // The page takes a new window size after a debounce, and the shell
      // after the page's message: neither is waited for by a fixed time
      // (a slow runner was seen to take longer than any that was tried).
      // The grid is read once it has stopped changing, and the shell is
      // asked until it says that size.
      const grid = () => page.evaluate(() => ({ cols: term.cols, rows: term.rows }));
      const settled = async (differentFrom) => {
        const deadline = Date.now() + 15000;
        let last = await grid(), since = Date.now();
        while (Date.now() < deadline) {
          await sleep(100);
          const now = await grid();
          if (now.cols !== last.cols || now.rows !== last.rows) { last = now; since = Date.now(); }
          const changed = !differentFrom || now.cols !== differentFrom.cols || now.rows !== differentFrom.rows;
          if (changed && Date.now() - since >= 700) return now;
        }
        return last;
      };
      const shellSays = async (tag, size) => {
        const want = `${tag}=${size.cols};${tag}h=${size.rows}`;
        for (let n = 0; n < 5; n++) {
          await type(page, `echo ('${tag}='+[Console]::WindowWidth+';${tag}h='+[Console]::WindowHeight)`);
          if (await waitRows(page, (x) => x.includes(want), 4000)) return;
        }
        assert(false, `no row "${want}"`);
      };
      const before = await grid();
      await page.setViewportSize({ width: 1500, height: 900 });
      const wide = await settled(before);
      await shellSays('W', wide);
      // (The sidebar takes 240 px of it: the terminal is as wide as the
      // checks after this one were written for — a line typed there does
      // not come to fill a row to its last column.)
      await page.setViewportSize({ width: 1140, height: 600 });
      const small = await settled(wide);
      assert(small.cols < wide.cols && small.rows < wide.rows, `the grid shrank: ${JSON.stringify([wide, small])}`);
      await shellSays('w2', small);
      return `${wide.cols}x${wide.rows} -> ${small.cols}x${small.rows}`;
    },
  },
  {
    id: 'U07', title: 'reopening the session reattaches: the replay restores the earlier output',
    async run({ page, s, id }) {
      // Not page.reload(): the page drops the token from the address bar,
      // so a plain reload lands on the token form.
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
      // the replay legitimately carries the line more than once. The
      // report shows the count.
      return `"hello" lines after the replay: ${count(lines, 'hello')}`;
    },
  },
  {
    id: 'U09', title: 'tabs: the session is a tab — name, live state, active; the title names it; no listbox, no Kill control',
    async run({ page, id }) {
      const list = await waitTabs(page, (t) => t.length === 1 && t[0].active);
      assertEq(list, [{ id, text: 'shell-1', active: true, selected: 'true', state: 'live' }], 'the tab bar');
      await assertShown(page, id, 'shell-1', 'the only tab');
      const gone = await page.evaluate(() => ({
        select: document.querySelectorAll('select').length,
        listbox: !!document.getElementById('sessions'),
        kill: !!document.getElementById('kill'),
        killText: Array.from(document.querySelectorAll('button')).some((b) => /kill/i.test(b.textContent)),
      }));
      assertEq(gone, { select: 0, listbox: false, kill: false, killText: false }, 'the listbox and the Kill control');
    },
  },
  {
    id: 'U10', title: 'tabs: + opens a new session as a tab and switches to it; the active tab, the title and ?session= follow',
    async run(ctx) {
      const { page, s, id } = ctx;
      await page.click('#new');
      ctx.id2 = await attached(page, null, id);
      const list = await waitTabs(page, (t) => t.length === 2 && t[1].active);
      assertEq(list.map((t) => [t.id, t.text, t.active, t.state]),
        [[id, 'shell-1', false, 'live'], [ctx.id2, 'shell-2', true, 'live']], 'the tab bar');
      await assertShown(page, ctx.id2, 'shell-2', 'after +');
      assertEq((await openSessions(s)).map((x) => x.id), [id, ctx.id2], 'the sessions the server has');
      // A new session starts with an empty screen: nothing of the first tab.
      await runInTab(page, "echo ('tab'+'two')", 'tabtwo');
      assert(!(await allLines(page)).includes('hello'), 'the new tab shows the first tab\'s output');
      return `session ${ctx.id2}`;
    },
  },
  {
    id: 'U11', title: 'tabs: clicking a tab switches the attached session — its screen, the title and ?session= follow, input goes to it',
    async run({ page, id, id2 }) {
      await page.click(`#tabs .tab[data-id="${id}"]`);
      await attached(page, id);
      await assertShown(page, id, 'shell-1', 'after clicking the first tab');
      await runInTab(page, "echo ('in'+'one')", 'inone');
      let lines = await allLines(page);
      assert(lines.includes('hello') && !lines.includes('tabtwo'), 'the first tab shows its own output, not the second tab\'s');
      await page.click(`#tabs .tab[data-id="${id2}"]`);
      await attached(page, id2);
      await assertShown(page, id2, 'shell-2', 'after clicking the second tab');
      const deadline = Date.now() + 15000;
      while (Date.now() < deadline && !(lines = await allLines(page)).includes('tabtwo')) await sleep(100);
      assert(lines.includes('tabtwo') && !lines.includes('inone'), 'the second tab shows its own output, not what was typed into the first');
    },
  },
  {
    // Issue #78. Listed after the tab checks it builds on (two tabs, the
    // second one attached); the id is the one the check has had since the
    // session listbox.
    id: 'U08', title: 'switching tabs does not leak a tab\'s label or stray text into the terminal (#78)',
    async run({ page, id, id2 }) {
      const focusedTab = () => page.evaluate(() => {
        const el = document.activeElement && document.activeElement.closest('#tabs .tab');
        return el ? el.dataset.id : null;
      });
      const leaked = async (text) => (await allLines(page)).filter((l) => l.includes(text));
      const label = (await tabs(page)).find((t) => t.id === id).text;

      // The realistic path: the terminal has the focus, then the tab strip
      // is operated by keyboard — the tab's label typed at it, confirmed
      // with Enter. However much of that the browser lets stray into the
      // input path, none of it may reach either terminal.
      await page.click('#termwrap');
      await page.focus(`#tabs .tab[data-id="${id}"]`);
      await page.keyboard.type(label, { delay: 20 });
      await page.keyboard.press('Enter');
      await attached(page, id);
      await sleep(800);
      const fragment = label.slice(1); // "hell-1": what leaked in the field
      assertEq(await leaked(fragment), [], `lines of the destination terminal holding ${JSON.stringify(fragment)}`);
      // The attach did not take the focus away from the tab strip (the
      // steal was the leak's second half).
      assertEq(await focusedTab(), id, 'the focused tab after a keyboard switch');
      // One tab stop for the whole strip: the selected tab. The other
      // tabs are reached by the arrow keys, and no × is a stop of its own.
      const stops = await page.evaluate(() => Array.from(document.querySelectorAll('#tabs *'))
        .filter((el) => el.tabIndex >= 0).map((el) => [el.className, el.dataset.id || null]));
      assertEq(stops, [['tab active', id]], 'the tab stops in the tab strip');

      // The strip by arrow keys: the focus moves without switching, Enter
      // selects. Nothing of it reaches a terminal either.
      await page.keyboard.press('ArrowRight');
      assertEq([await focusedTab(), await page.evaluate(() => sessionId)], [id2, id], 'ArrowRight moves the focus, not the session');
      await page.keyboard.type(label, { delay: 20 });
      await page.keyboard.press('Enter');
      await attached(page, id2);
      await sleep(800);
      assertEq(await leaked(fragment), [], `lines of the second terminal holding ${JSON.stringify(fragment)}`);
      assertEq(await focusedTab(), id2, 'the focused tab after the arrow-key switch');
      await page.keyboard.press('ArrowLeft');
      assertEq(await focusedTab(), id, 'ArrowLeft moves the focus back');

      // The invariant, deterministically: text landing in the IME textarea
      // in the same task as the switch (before the attach settles) is
      // dropped — typed or composed — the textarea is left empty, and the
      // next genuine typing does not flush it into the attached session.
      await page.evaluate((want) => {
        Array.from(document.querySelectorAll('#tabs .tab')).find((el) => el.dataset.id === want).click();
        const imeEl = document.getElementById('ime');
        imeEl.value = 'LEAKPROBE78';
        imeEl.dispatchEvent(new Event('input'));
        imeEl.dispatchEvent(new CompositionEvent('compositionstart'));
        imeEl.value = 'LEAKCOMP78';
        imeEl.dispatchEvent(new CompositionEvent('compositionend', { data: 'LEAKCOMP78' }));
      }, id);
      await attached(page, id);
      await sleep(500);
      assertEq(await page.evaluate(() => document.getElementById('ime').value), '', 'the IME textarea after the switch');
      await page.click('#termwrap');
      await type(page, 'echo AFTERSWITCH');
      if (!await waitRows(page, (x) => x.includes('AFTERSWITCH'))) {
        // (What the page was doing, for the one who reads the report.)
        const state = await page.evaluate(() => ({
          focus: document.activeElement ? document.activeElement.id || document.activeElement.className || document.activeElement.tagName : null,
          guarded: inputGuarded(), session: sessionId, socket: ws ? ws.readyState : null, ime: document.getElementById('ime').value,
        }));
        const tail = (await rows(page)).filter((l) => l).slice(-6);
        throw new CheckError(`typing works after the switch — the page: ${JSON.stringify(state)}; the last rows: ${JSON.stringify(tail)}`);
      }
      assertEq([...await leaked('LEAKPROBE78'), ...await leaked('LEAKCOMP78')], [], 'lines holding the probe text');
      // Back to the second tab, where the next check goes on.
      await page.click(`#tabs .tab[data-id="${id2}"]`);
      await attached(page, id2);
      assertEq([...await leaked('LEAKPROBE78'), ...await leaked('LEAKCOMP78'), ...await leaked(fragment)], [],
        'lines of the second terminal holding stray text');
      return `no leak of ${JSON.stringify(label)} or the probe text; keyboard switches keep the focus on the tab strip`;
    },
  },
  {
    id: 'U12', title: 'tabs: a shell that exits closes its tab — the neighbour takes over, no shell is started in its place, the session is a past session',
    async run(ctx) {
      const { page, s, id, id2 } = ctx;
      await page.click('#new');
      ctx.id3 = await attached(page, null, id2);
      await waitTabs(page, (t) => t.length === 3 && t[2].active && t[2].id === ctx.id3);
      await page.click('#termwrap');
      assert(await waitRows(page, (r) => r.some((l) => PROMPT_RE.test(l))), 'no shell prompt in the third tab');
      await type(page, 'exit');
      // Without a reload, and without waiting for the list poll to notice.
      const list = await waitTabs(page, (t) => t.length === 2, 4000);
      assertEq(list.map((t) => [t.id, t.text, t.state, t.active]),
        [[id, 'shell-1', 'live', false], [id2, 'shell-2', 'live', true]], 'the tab bar after the exit');
      await attached(page, id2);
      await assertShown(page, id2, 'shell-2', 'after the exit');
      // Nothing took its place: the page's recovery must not open a shell.
      await sleep(6000); // past the page's list poll and its first reconnect delays
      assertEq((await openSessions(s)).map((x) => [x.id, x.alive]), [[id, true], [id2, true]], 'the sessions the server has');
      assertEq((await tabs(page)).map((t) => t.id), [id, id2], 'the tab bar, a poll later');
      // Kept: a past session, with the exit note at the end of its history.
      const past = await pastSessions(s);
      assertEq(past.map((x) => [x.id, x.name]), [[ctx.id3, 'shell-3']], 'past sessions');
      const saved = await pollFor(() => readStore(s.dir),
        (st) => (st.store.past_sessions || []).some((r) => r.id === ctx.id3), 10000);
      assert(saved.ok, 'the store never showed the exited session as a past session');
      assertEq(saved.value.store.sessions.map((r) => r.id).sort(), [id, id2].sort(), 'the open tabs in the store');
      const history = Buffer.from(saved.value.store.past_sessions.find((r) => r.id === ctx.id3).scrollback, 'base64').toString('utf8');
      assert(history.trimEnd().endsWith('[process exited]\x1b[0m'), `the kept history ends with the exit note: ${JSON.stringify(history.slice(-80))}`);
      return `${ctx.id3} exited and is a past session`;
    },
  },
  {
    id: 'U13', title: 'tabs: × closes the tab and ends the shell; the next tab takes over; no shell is started in its place; the session is kept as a past session',
    async run(ctx) {
      const { page, s, id, id2, id3 } = ctx;
      const pid = await shellPid(page, 'pid13');
      assert(processAlive(pid), `the shell (pid ${pid}) is running before the close`);
      await closeTab(page, id2);
      const list = await waitTabs(page, (t) => t.length === 1);
      assertEq(list.map((t) => [t.id, t.active]), [[id, true]], 'the tab bar (the remaining tab is active)');
      await assertShown(page, id, 'shell-1', 'after closing the active tab');
      // The shell is gone as a process, not merely unlisted.
      const deadline = Date.now() + 15000;
      while (processAlive(pid) && Date.now() < deadline) await sleep(100);
      assert(!processAlive(pid), `the shell (pid ${pid}) is still running after its tab was closed`);
      // Nothing took its place: the page's recovery must not open a shell.
      await sleep(6000); // past the page's list poll and its first reconnect delays
      assertEq((await openSessions(s)).map((x) => x.id), [id], 'the sessions the server has');
      assertEq((await tabs(page)).map((t) => t.id), [id], 'the tab bar, a poll later');

      const past = await pastSessions(s);
      const button = await page.evaluate(() => !document.getElementById('past').hidden);
      assertEq(button, true, 'the Past sessions button is shown');
      assertEq(past.map((x) => [x.id, x.name]), [[id2, 'shell-2'], [id3, 'shell-3']], 'past sessions, the most recently closed first');
      assert(past[0].bytes > 0 && past[0].closed_at && past[0].created_at && past[0].last_active_at,
        `the past session keeps its history and times: ${JSON.stringify(past[0])}`);
      // On disk at once (the server is not stopped): open tabs and past
      // sessions apart, the history with the past session.
      const saved = await pollFor(() => readStore(s.dir),
        (st) => Array.isArray(st.store.past_sessions) && st.store.past_sessions.some((r) => r.id === id2), 10000);
      assert(saved.ok, 'the store never showed the closed session as a past session');
      assertEq(saved.value.store.sessions.map((r) => r.id), [id], 'the open tabs in the store');
      assertEq(Object.keys(saved.value.store), ['version', 'sessions', 'past_sessions'], 'top-level keys, in order');
      assertEq(saved.value.store.version, 1, 'format version');
      const record = saved.value.store.past_sessions.find((r) => r.id === id2);
      assertEq(Object.keys(record), ['id', 'name', 'user_name', 'cwd', 'created_at', 'last_active_at', 'closed_at', 'scrollback'],
        'past record keys, in order');
      assert(Buffer.from(record.scrollback, 'base64').toString('utf8').includes('tabtwo'), 'the stored history holds the tab\'s output');
      return `shell pid ${pid} ended; kept as a past session (${past[0].bytes} bytes)`;
    },
  },
  {
    id: 'U14', title: 'past sessions: the dialog lists the closed sessions with their names and times, with Reopen and Delete',
    async run({ page, id2, id3 }) {
      await page.click('#more');
      await page.click('#past');
      const dlg = await waitPastDialog(page, (d) => d.open && d.rows.length === 2);
      assertEq(dlg.rows.map((r) => [r.id, r.name, r.buttons]),
        [[id2, 'shell-2', ['Reopen with a fresh shell', 'Delete shell-2']], [id3, 'shell-3', ['Reopen with a fresh shell', 'Delete shell-3']]], 'the entries, the most recently closed first');
      const time = '\\d{4}-\\d\\d-\\d\\d \\d\\d:\\d\\d';
      assert(new RegExp(`^closed ${time} · created ${time} · last active ${time} · `).test(dlg.rows[0].meta),
        `the entry's times: ${JSON.stringify(dlg.rows[0].meta)}`);
      assert(/kept for 90 days after it was closed/.test(dlg.note), `the dialog states the retention: ${JSON.stringify(dlg.note)}`);
      // A past session is not a tab.
      assert(!(await tabs(page)).some((t) => t.id === id2 || t.id === id3), 'a past session is still a tab');
      return dlg.rows[0].meta;
    },
  },
  {
    id: 'U15', title: 'past sessions: Reopen brings the scrollback back as a new tab with a fresh shell, the marker once on its own line',
    async run(ctx) {
      const { page, s, id, id2, id3 } = ctx;
      await page.click(`#pastlist .prow[data-id="${id2}"] .preopen`);
      ctx.reopened = await attached(page, null, id);
      assert(![id, id2, id3].includes(ctx.reopened), `the reopened tab has an id of its own (got ${ctx.reopened})`);
      assertEq((await pastDialog(page)).open, false, 'the dialog closed');
      // Its name and creation time carry over, so it is back in its place.
      const list = await waitTabs(page, (t) => t.length === 2 && t.some((x) => x.id === ctx.reopened && x.active));
      assertEq(list.map((t) => [t.id, t.text, t.state, t.active]),
        [[id, 'shell-1', 'live', false], [ctx.reopened, 'shell-2', 'live', true]], 'the tab bar');
      await assertShown(page, ctx.reopened, 'shell-2', 'after Reopen');
      // The history is back, then the marker, then a shell that answers —
      // another process than the one the close ended.
      const pid = await shellPid(page, 'pid15');
      const lines = await allLines(page);
      const [was, marker, now] = [lines.indexOf('tabtwo'), lines.indexOf(REOPEN_LINE), lines.indexOf(`pid15=${pid}`)];
      assert(was >= 0 && marker > was && now > marker, `history, marker, fresh output — in that order (lines ${was}, ${marker}, ${now})`);
      assertEq(count(lines, REOPEN_LINE), 1, 'reopen markers');
      assertEq(count(lines, RESTORE_LINE), 0, 'restore markers (this was not a restart)');
      const old = lines.map((l) => /^pid13=(\d+)$/.exec(l)).find(Boolean);
      assert(old && Number(old[1]) !== pid, `a fresh shell: pid ${pid}, the closed one was ${old && old[1]}`);
      assertEq((await pastSessions(s)).map((x) => x.id), [id3], 'past sessions after the reopen');
      assertEq((await openSessions(s)).map((x) => [x.id, x.name, x.alive]),
        [[id, 'shell-1', true], [ctx.reopened, 'shell-2', true]], 'the sessions the server has');
      return `reopened as ${ctx.reopened}, fresh shell pid ${pid}`;
    },
  },
  {
    id: 'U16', title: 'past sessions: Delete removes a past session for good — on the second click, not the first; the focus stays with the dialog',
    async run(ctx) {
      const { page, s, id, id3, reopened } = ctx;
      await closeTab(page, reopened);
      await waitTabs(page, (t) => t.length === 1);
      assertEq((await pastSessions(s)).map((x) => x.id), [reopened, id3], 'past sessions after closing the reopened tab');
      await page.click('#more');
      await page.click('#past');
      await waitPastDialog(page, (d) => d.open && d.rows.length === 2 && d.rows[0].id === reopened);
      const del = `#pastlist .prow[data-id="${reopened}"] .pdelete`;
      const focus = () => page.evaluate(() => {
        const el = document.activeElement;
        const row = el && el.closest('.prow');
        return [row ? row.dataset.id : null, el ? el.id || el.className || el.tagName : null];
      });
      await page.focus(del);
      await page.keyboard.press('Enter');
      // The first one only asks: nothing is deleted yet — and the focus is
      // on the question, where the second Enter answers it.
      const asked = await waitPastDialog(page, (d) => d.rows.length === 2 && d.rows[0].buttons[1] === 'Delete for good?');
      assertEq(asked.rows[0].buttons, ['Reopen with a fresh shell', 'Delete for good?'], 'the buttons after the first Enter');
      assertEq(await focus(), [reopened, 'pdelete armed'], 'the focus after the first Enter');
      assertEq((await pastSessions(s)).map((x) => x.id), [reopened, id3], 'past sessions after the first Enter');
      await page.keyboard.press('Enter');
      const after = await waitPastDialog(page, (d) => d.rows.length === 1);
      assertEq(after.rows[0].id, id3, 'the entry that is left');
      assertEq((await pastSessions(s)).map((x) => x.id), [id3], 'past sessions after the delete');
      assertEq(await page.evaluate(() => document.getElementById('tabsdlg').contains(document.activeElement)), true,
        'the focus is still inside the dialog after the delete');
      // The other one too: with none left the file is the plain format again.
      const del3 = `#pastlist .prow[data-id="${id3}"] .pdelete`;
      await page.click(del3);
      await waitPastDialog(page, (d) => d.rows.length === 1 && d.rows[0].buttons[1] === 'Delete for good?');
      await page.click(del3);
      const none = await waitPastDialog(page, (d) => d.rows.length === 0);
      assertEq(none.empty, 'No past sessions.', 'the empty dialog');
      assertEq(await pastSessions(s), [], 'past sessions after both deletes');
      const saved = await pollFor(() => readStore(s.dir), (st) => !('past_sessions' in st.store), 10000);
      assert(saved.ok, 'the deleted sessions are still in the store');
      assertEq(Object.keys(saved.value.store), ['version', 'sessions'], 'top-level keys with no past sessions');
      assert(!saved.value.text.includes(reopened) && !saved.value.text.includes(id3), 'the store still mentions a deleted session');
      assertEq(saved.value.store.sessions.map((r) => r.id), [id], 'the open tabs in the store');
      // Closing the panel returns focus to the terminal.
      await page.keyboard.press('Escape');
      assertEq((await pastDialog(page)).open, false, 'the dialog closed');
      await page.waitForSelector('#ime:focus', { state: 'attached', timeout: 5000 });
    },
  },
  {
    id: 'U17', title: 'restart: exactly the open tabs come back as tabs, each with a shell; a closed session does not come back as a tab',
    async run(ctx) {
      const { page, id } = ctx;
      // Two more sessions: one stays open, one is used and then closed.
      await page.click('#new');
      ctx.keep = await attached(page, null, id);
      await runInTab(page, "echo ('ke'+'pt')", 'kept');
      await page.click('#new');
      const closed = await attached(page, null, ctx.keep);
      await runInTab(page, "echo ('clo'+'sed')", 'closed');
      await closeTab(page, closed);
      await waitTabs(page, (t) => t.length === 2);
      const saved = await pollFor(() => readStore(ctx.s.dir),
        (st) => (st.store.past_sessions || []).some((r) => r.id === closed), 10000);
      assert(saved.ok, 'the closed session was not saved as a past session');
      const names = (await openSessions(ctx.s)).map((x) => x.name);
      assertEq((await openSessions(ctx.s)).map((x) => x.id), [id, ctx.keep], 'the open tabs before the restart');

      // A hard kill and a new process on the same directory and port: the
      // product ends the shells here, not their users — the tabs stay.
      const { dir, port } = ctx.s;
      await stopServer(ctx.s, { keep: true });
      ctx.s = await startServer({ dir, port });
      const s = ctx.s;
      assertEq(s.startup.firstList.map((x) => [x.id, x.name, x.alive]), [[id, names[0], true], [ctx.keep, names[1], true]],
        'the first list /sessions served after the restart');

      await page.goto(`${s.base}/?token=${s.token}&session=${id}`);
      await attached(page, id);
      const list = await waitTabs(page, (t) => t.length > 0 && t.some((x) => x.active));
      assertEq(list.map((t) => [t.id, t.text, t.state, t.active]),
        [[id, names[0], 'live', true], [ctx.keep, names[1], 'live', false]], 'the tab bar after the restart');
      await assertShown(page, id, 'shell-1', 'after the restart');
      const deadline = Date.now() + 15000;
      let lines = [];
      while (Date.now() < deadline && !(lines = await allLines(page)).includes('inone')) await sleep(200);
      assert(lines.includes('inone'), 'the restored tab shows its history');
      // How the restore marker renders is reported, not asserted here: the
      // stream-level rule is X04's, its place in the page is H10's.
      await sleep(1500);
      const markers = count(await allLines(page), RESTORE_LINE);

      // Kept across the restart — as a past session, with no shell (and
      // GET /past-sessions still answers 200: pastSessions asserts it).
      const past = await pastSessions(s);
      assertEq(past.map((x) => x.id), [closed], 'past sessions after the restart');
      await page.click('#more');
      await page.click('#past');
      const dlg = await waitPastDialog(page, (d) => d.open && d.rows.length === 1);
      assertEq(dlg.rows[0].id, closed, 'the dialog after the restart');
      await page.click('#tabsclose');
      ctx.kept = closed;
      return `2 tabs restored (restore marker lines rendered: ${markers}); ${closed} is still a past session`;
    },
  },
  {
    id: 'U18', title: 'tabs: closing the last tab leaves no session — no shell starts on its own; + starts one again',
    async run(ctx) {
      const { page, s, id, keep } = ctx;
      await closeTab(page, keep);
      await waitTabs(page, (t) => t.length === 1);
      await closeTab(page, id);
      await waitTabs(page, (t) => t.length === 0);
      await sleep(6000); // past the list poll and the reconnect delays: nothing may appear
      assertEq(await openSessions(s), [], 'the sessions the server has');
      assertEq(await tabs(page), [], 'the tab bar');
      const state = await page.evaluate(() => ({ sessionId, socket: ws === null, title: document.title, param: new URL(location.href).searchParams.get('session') }));
      assertEq(state, { sessionId: null, socket: true, title: 'browser-terminal', param: null }, 'the page with no session');
      assert((await rows(page)).some((l) => l.startsWith('No open session.')), 'the screen says there is no open session');
      // + from the empty state: a tab, the title and the address follow again.
      await page.click('#new');
      const fresh = await attached(page, null, null);
      const list = await waitTabs(page, (t) => t.length === 1 && t[0].active);
      assertEq(list[0].id, fresh, 'the new tab');
      await assertShown(page, fresh, list[0].text, 'after + from the empty state');
      await runInTab(page, "echo ('aga'+'in')", 'again');
      // The last tab's shell exits: the same empty state, by the other way.
      await type(page, 'exit');
      await waitTabs(page, (t) => t.length === 0, 6000);
      await page.waitForFunction(() => sessionId === null && ws === null, null, { timeout: 5000 });
      assert(await waitRows(page, (r) => r.some((l) => l.startsWith('No open session.')), 5000),
        'the screen says there is no open session after the exit');
      await sleep(6000);
      assertEq(await openSessions(s), [], 'the sessions the server has after the last shell exited');
      return `no session, then ${list[0].text}`;
    },
  },
  {
    id: 'U20', title: 'opening the page without naming a session starts none (Issue #111): it says none is open, or shows one that is — however often it is opened',
    async run(ctx) {
      const { page, s } = ctx;
      const openIds = async () => (await openSessions(s)).map((x) => x.id);
      // What the tray's "Open in browser" opens: the token, no session.
      const open = async () => {
        // (A window of its own, as a browser that has not shown this
        // server's page before.)
        const context = await page.context().browser().newContext({ viewport: { width: 1000, height: 700 } });
        const other = await context.newPage();
        const asked = [];
        other.on('websocket', (ws) => asked.push(new URL(ws.url()).searchParams.get('session')));
        await other.goto(`${s.base}/?token=${s.token}`);
        return { other, asked };
      };
      // U18 left no session open.
      assertEq(await openSessions(s), [], 'the sessions the server has to begin with');
      for (let i = 0; i < 2; i++) {
        const { other, asked } = await open();
        await other.waitForFunction(() => typeof sessionId !== 'undefined' && sessionId === null && ws === null &&
          document.getElementById('connection').textContent.startsWith('no session'), null, { timeout: 15000 });
        assert(await waitRows(other, (r) => r.some((l) => l.startsWith('No open session.')), 5000), 'the screen says there is no open session');
        await sleep(2000);
        assertEq(asked, [], 'what the page asked the server for');
        assertEq(await openSessions(s), [], 'the sessions the server has after the page was opened');
        await other.context().close();
      }
      // One is started by asking for it…
      await page.click('#new');
      const id = await attached(page, null, null);
      assertEq(await openIds(), [id], 'the sessions after +');
      // …and every page opened from then on shows it.
      for (let i = 0; i < 3; i++) {
        const { other, asked } = await open();
        assertEq(await attached(other, id), id, 'the session the opened page shows');
        await sleep(2000);
        assertEq([...new Set(asked)], [id], 'what the page asked the server for');
        assertEq(await openIds(), [id], 'the sessions the server has after the page was opened');
        await other.context().close();
      }
      return `none started; ${id} shown three times`;
    },
  },
  {
    id: 'U21', title: 'a subtitle survives rename, restart, close and reopen (#257)',
    async run({ page }) {
      let s = await startServer({ api: true });
      try {
        const create = await request(s, 'POST', '/api/sessions', { body: { name: 'gwt', subtitle: '#8121 主担当' } });
        const { id } = await create.json();
        const visit = async (target = id) => {
          await page.goto(s.base + '/?token=' + s.token + '&session=' + target);
          await attached(page, target);
        };
        await visit();
        const tab = page.locator('#tabs .tab.active');
        await tab.locator('.tsubtitle').waitFor();
        assertEq(await tab.locator('.tsubtitle').textContent(), '#8121 主担当', 'created subtitle');
        assert((await tab.locator('.tname').innerText()).startsWith('gwt\n#8121'), 'subtitle on the second line');
        await tab.click({ button: 'right' });
        await page.click('#tabmenu [data-item="rename"]');
        await page.fill('#sessionname', 'Project');
        await page.fill('#sessionsubtitle', 'Review');
        await page.click('#sessionedit button.primary');
        await waitTabs(page, (t) => t[0]?.text === 'ProjectReviewgwt', 4000);
        await tab.dblclick();
        assertEq(await page.inputValue('#renameinput'), 'Project', 'inline rename edits the name only');
        await page.fill('#renameinput', 'Build');
        await page.press('#renameinput', 'Enter');
        await waitTabs(page, (t) => t[0]?.text === 'BuildReviewgwt');
        const persisted = await pollFor(() => readStore(s.dir),
          (st) => st.store.sessions.some((r) => r.id === id && r.user_name === 'Build' && r.subtitle === 'Review'), 10000);
        assert(persisted.ok, 'edited name and subtitle saved before restart');
        const restart = async () => {
          const { dir, port } = s;
          await page.goto('about:blank');
          await stopServer(s, { keep: true });
          s = await startServer({ dir, port });
        };
        await restart();
        await visit();
        await waitTabs(page, (t) => t[0]?.text === 'BuildReviewgwt');
        // Untouched shells are deliberately discarded when closed (#248).
        await runInTab(page, "echo ('subtitle-test')", 'subtitle-test');
        await closeTab(page, id);
        await waitTabs(page, (t) => t.length === 0);
        const saved = await pollFor(() => readStore(s.dir), (st) => st.store.past_sessions?.[0]?.subtitle === 'Review', 10000);
        assert(saved.ok, 'subtitle in Past sessions');
        await restart();
        assertEq((await pastSessions(s))[0].subtitle, 'Review', 'past subtitle after restart');
        const reopened = await (await request(s, 'POST', '/past-sessions/' + id + '/reopen')).json();
        assertEq(reopened.subtitle, 'Review', 'reopened subtitle');
        await visit(reopened.id);
        await waitTabs(page, (t) => t[0]?.text === 'BuildReviewgwt');
        await tab.click({ button: 'right' });
        await page.click('#tabmenu [data-item="rename"]');
        await page.fill('#sessionsubtitle', '');
        await page.click('#sessionedit button.primary');
        await waitTabs(page, (t) => t[0]?.text === 'Build · gwt');
      } finally {
        await stopServer(s);
      }
    },
  },
  {
    id: 'U22', title: 'moving the last tab preserves default and removes only vacated groups (#271, #272)',
    async run({ page }) {
      let s = await startServer({ api: true });
      try {
        const call = async (method, path, body) => {
          const res = await request(s, method, path, { body });
          assertEq(res.status, 200, method + ' ' + path);
          return res.json();
        };
        const groups = () => call('GET', '/groups');
        const { id } = await call('POST', '/api/sessions', {});
        const make = (name) => call('POST', '/groups', { name });
        const dest = await make('llmlb');
        const spare = await make('later');
        const move = (group) => call('POST', '/sessions/' + id + '/move', { group, before: null });
        const visit = async () => {
          await page.goto(s.base + '/?token=' + s.token + '&session=' + id);
          await attached(page, id);
        };
        const headings = async (expected) => {
          await page.waitForFunction((names) =>
            JSON.stringify(Array.from(document.querySelectorAll('#tabs .tgroup .tgname'), (e) => e.textContent)) === JSON.stringify(names),
          expected, { timeout: 8000 });
        };
        const menuMove = async (target) => {
          await page.locator('#tabs .tab.active').click({ button: 'right' });
          const done = page.waitForResponse((r) => new URL(r.url()).pathname === '/sessions/' + id + '/move');
          await page.click('#tabmenu [data-item="into:' + target + '"]');
          assertEq((await done).status(), 200, 'sidebar move');
        };
        await visit();
        const documentBefore = await page.evaluateHandle(() => document);
        const layout = async () => (await groups()).map((g) => [g.id, g.name, g.sessions]);
        await headings(['General', 'llmlb', 'later']);
        await move(dest.id);
        await headings(['llmlb', 'later']);
        assertEq(await layout(), [['default', 'General', []], [dest.id, 'llmlb', [id]], [spare.id, 'later', []]], 'API preserves names');
        await move('default');
        await headings(['General', 'later']);
        await call('PATCH', '/groups/default', { name: 'Personal' });
        // Reuse the old name. A surviving empty group would give two llmlb headings.
        await page.click('#newgroup');
        const input = page.locator('#tabs .tginput');
        await input.fill('llmlb');
        const named = page.waitForResponse((r) => r.request().method() === 'PATCH' && new URL(r.url()).pathname.startsWith('/groups/'));
        await input.press('Enter');
        const target = await (await named).json();
        assertEq([target.name, target.sessions], ['llmlb', []], 'new empty group survives naming');
        const other = await call('POST', '/api/sessions', { group: target.id });
        await headings(['Personal', 'later', 'llmlb']);
        await menuMove(target.id);
        await headings(['later', 'llmlb']);
        assertEq(await layout(), [['default', 'Personal', []], [spare.id, 'later', []], [target.id, 'llmlb', [other.id, id]]], 'sidebar preserves names and members');
        await menuMove('default');
        await headings(['Personal', 'later', 'llmlb']);
        await call('DELETE', '/sessions/' + other.id);
        await headings(['Personal', 'later']);
        // Exiting the only shell in a group removes its heading too.
        const temp = await make('short-lived');
        const shell = await call('POST', '/api/sessions', { group: temp.id });
        await headings(['Personal', 'later', 'short-lived']);
        await page.locator('#tabs .tab[data-id="' + shell.id + '"]').click();
        await attached(page, shell.id);
        await page.click('#termwrap');
        assert(await waitRows(page, (rows) => rows.some((line) => PROMPT_RE.test(line))), 'no prompt before exit');
        await type(page, 'exit');
        await attached(page, id);
        await headings(['Personal', 'later']);
        const expected = [['default', 'Personal', [id]], [spare.id, 'later', []]];
        assertEq(await layout(), expected, 'only default and the initially empty group remain');
        assert(await documentBefore.evaluate((doc) => doc === document), 'sidebar updated without reload');
        await documentBefore.dispose();
        const saved = await pollFor(() => readStore(s.dir), (st) =>
          st.index?.groups?.length === 2 && st.index.groups[1].id === spare.id && st.sessions.length === 1 &&
          st.store.past_sessions?.some((r) => r.id === shell.id), 10000);
        assert(saved.ok, 'final layout saved');
        const { dir, port } = s;
        await page.goto('about:blank');
        await stopServer(s, { keep: true });
        s = await startServer({ dir, port, api: true });
        await visit();
        await headings(['Personal', 'later']);
        assertEq(await layout(), expected, 'restored sidebar');
      } finally {
        await stopServer(s);
      }
    },
  },
  {
    id: 'U23', title: 'AC-9: confirmation and Kill stay on the chosen ID with a different same-name tab active',
    async run({ page }) {
      const s = await startServer({ api: true });
      const past = (url) => url.pathname === '/past-sessions';
      const check = (url) => url.pathname.startsWith('/sessions/') && url.searchParams.has('unless');
      try {
        const create = async () => (await request(s, 'POST', '/api/sessions', { body: { name: 'same' } })).json();
        const target = await create();
        const visible = await create();
        // Exercise the UI's DELETE path (servers without Past). Simulate only
        // the capability probe and busy check. The confirmed DELETE is real.
        await page.route(past, (route) => route.fulfill({ status: 404 }));
        await page.route(check, (route) => route.fulfill({ status: 409, json: { running: true } }));
        await page.goto(s.base + '/?token=' + s.token + '&session=' + visible.id);
        await attached(page, visible.id);
        await closeTab(page, target.id);
        await page.locator('#closedlg').waitFor();
        assert((await page.innerText('#closedlg')).includes(target.id), 'confirmation must identify the selected session');
        await page.click('#closeyes');
        await waitTabs(page, (t) => t.length === 1 && t[0].id === visible.id && t[0].active);
        assertEq((await openSessions(s)).map((x) => x.id), [visible.id], 'only the requested session was killed');
      } finally {
        await page.unroute(check);
        await page.unroute(past);
        await stopServer(s);
      }
    },
  },
  {
    id: 'U27', title: 'BT-011: apply edits in place, discard a delayed paste and change assignment',
    async run({ page }) {
      const s = await startServer({ api:true, config:['persist_sessions = false'] });
      try {
        const post = (path, body) => request(s, 'POST', path, {body});
        const profile = {name:'Work', revision:0, env:[]};
        const {id} = await (await post('/profiles', profile)).json();
        const seat = await (await post('/api/sessions', {profile_id:id})).json();
        await page.goto(s.base + '/?token=' + s.token + '&session=' + seat.id);
        await attached(page, seat.id);
        assertEq((await post('/profiles', {...profile, id, revision:1,
          env:[{name:'BT_ROTATE', value:'synthetic', mode:'private'}]})).status, 200, 'edit');
        const tab = page.locator('#tabs .tab.active');
        await tab.locator('.tprofile').filter({hasText:'Changed'}).waitFor();
        await page.evaluate(() => {
          Object.defineProperty(navigator, 'clipboard', {configurable:true,
            value:{readText:()=>new Promise(resolve => window.finishPaste = resolve)}});
          const send = WebSocket.prototype.send;
          WebSocket.prototype.send = function (data) {
            if (String(data).includes('STALE_PASTE')) window.leaked = true;
            return send.call(this, data);
          };
          pasteFromClipboard();
        });
        for (const choice of [/^Work ·/, /^Default shell$/]) {
          await tab.click({button:'right'});
          await page.click('#tabmenu [data-item="restart"]');
          const prev = await page.evaluate(() => lastHello.assignment);
          let prompt;
          page.once('dialog', d => { prompt = d.message(); return d.accept(); });
          await page.locator('#profiledlg').getByText(choice).click();
          await page.waitForFunction(([id, prev]) => sessionId === id && ws && inputSocket === ws &&
            lastHello.assignment !== prev && sessionList.some(s => s.id === id && s.assignment === lastHello.assignment),
            [seat.id, prev]);
          assert(prompt.includes(seat.id) && prompt.includes('running') && prompt.includes('not persist'), 'restart impact');
          assert(!(await tab.innerText()).includes('Changed'), 'updated');
          if (choice.test('Work ·')) {
            await page.evaluate(async () => { window.finishPaste('STALE_PASTE'); await Promise.resolve(); });
            assert(!await page.evaluate(() => window.leaked), 'old clipboard discarded');
          }
        }
        assert(!await tab.locator('.tprofile').count(), 'unassigned');
      } finally { await stopServer(s); }
    },
  },
  {
    id: 'U30', title: 'BT-011 AC-12: window-local profile views, creation defaults and exceptions',
    async run({page}) {
      const s = await startServer({api:true});
      let other;
      try {
        const post = async (path, body) => (await request(s,'POST',path,{body})).json();
        const url = s.base + '/?token=' + s.token;
        await page.goto(url);
        const view = page.locator('#profileview');
        await page.waitForFunction(() => groupsKnown);
        assert(await view.isHidden(), 'no selector without profiles');
        const work = await post('/profiles', {name:'Work',revision:0,env:[]});
        const home = await post('/profiles', {name:'Home',revision:1,env:[]});
        await page.reload();
        const popup = page.waitForEvent('popup');
        await page.evaluate(url => { window.open(url, '_blank'); },url + '&view=' + home.id);
        other = await popup;
        await view.selectOption(work.id);
        await other.waitForFunction(id => document.querySelector('#profileview')?.value === id,home.id);
        const create = async (p,key) => {
          const old = await p.evaluate(() => sessionId);
          await p.click('#new');
          const id = await attached(p,null,old);
          await p.waitForFunction(([id,key]) => sessionList.some(t=>t.id===id && t.profile_ref?.key===key),[id,key]);
          return id;
        };
        const a = await create(page,work.id), b = await create(other,home.id);
        await page.locator('#viewhidden').filter({hasText:'1 hidden'}).waitFor();
        assertEq(await page.locator('#tabs .tab').count(),1,'work only');
        await page.click('#sidetoggle');
        assert(await view.isVisible(),'view survives hiding sidebar');
        await page.click('#sidetoggle');
        await page.goto(url + '&session=' + b);
        await attached(page,b);
        await page.locator('.tab.active .texception').filter({hasText:'Home'}).waitFor();
        assertEq(await view.inputValue(),work.id,'direct link keeps default');
        const c = await create(page,work.id);
        await page.keyboard.press('Alt+Shift+ArrowLeft');
        await attached(page,a);
        await page.keyboard.press('Alt+Shift+ArrowRight');
        await attached(page,c);
        await view.selectOption('none');
        await page.waitForFunction(()=>!sessionId && !ws);
        assertEq(await page.locator('#tabs .tab').count(),0,'no automatic creation');
        await view.selectOption(work.id);
        await attached(page,c);
        await page.reload();
        await attached(page,c);
        assertEq(await view.inputValue(),work.id,'reload');
        await view.selectOption('none');
        await view.selectOption(work.id);
        await attached(page,c);
        await page.goto(url + '&view=' + home.id);
        await attached(page,b);
        await view.selectOption(work.id);
        await attached(page,c);
        assertEq(new URL(page.url()).searchParams.get('view'),work.id,'updated bookmark');
        assertEq(await other.locator('#profileview').inputValue(),home.id,'independent windows');
        for (const body of [{},{profile:null},{profile_id:null}]) assertEq((await post('/api/sessions',body)).profile_ref,null,'API independent');
        assert(a !== c, 'created two separate work tabs');
      } finally { await other?.close(); await stopServer(s); }
    },
  },
  {
    id: 'U31', title: 'BT-011 AC-12: mixed groups, cast pruning, hidden output and full ordering',
    async run({page}) {
      const s = await startServer({api:true});
      try {
        const post = async (path, body) => (await request(s,'POST',path,{body})).json();
        const {id:key} = await post('/profiles',{name:'Dev',revision:0,env:[]});
        const {id:g} = await post('/groups',{name:'Mixed'});
        const {id:empty} = await post('/groups',{name:'Empty'});
        const add = async (name,profile_id) => (await post('/api/sessions',{group:g,name,profile_id})).id;
        const a = await add('alpha',key), x = await add('outside',null), b = await add('beta',key);
        const getGroup = async () => (await (await request(s,'GET','/groups')).json()).find(t=>t.id===g);
        const group = page.locator('.tgroup[data-group="' + g + '"]');
        const tab = id => page.locator('#tabs .tab[data-id="' + id + '"]');
        const menu = async (el,item) => {
          await el.click({button:'right'});
          await page.click('#tabmenu [data-item="' + item + '"]');
        };
        const view = page.locator('#profileview');
        await page.goto(s.base + '/?token=' + s.token + '&session=' + x);
        await attached(page,x);
        assert(await waitRows(page,r=>r.some(l=>PROMPT_RE.test(l))), 'outside ready');
        await tab(a).click();
        await attached(page,a);
        await menu(group,'cast');
        await page.waitForFunction(()=>castIds.size===3);
        await view.selectOption(key);
        assertEq(await page.evaluate(()=>[...castIds]),[a,b],'hidden target removed');
        assert((await page.innerText('#tabnote')).includes('hidden'), 'cast warning');
        await post('/api/exec',{session:x,expected_session:x,expected_name:'outside',command:'echo NOTICE'});
        await page.locator('#viewhidden').filter({hasText:'new'}).waitFor({timeout:15000});
        await page.click('#viewhidden');
        await page.fill('#tabsq','outside');
        await page.press('#tabsq','Enter');
        await attached(page,x);
        assertEq(await page.evaluate(()=>castIds.size),0,'exception clears entire cast');
        const socket = page.waitForEvent('websocket', ws => new URL(ws.url()).searchParams.get('session') === a);
        await tab(a).click();
        await attached(page,a);
        const sender = await socket;
        await page.waitForFunction(()=>inputSocket === ws && !inputGuarded());
        await menu(group,'cast');
        assertEq(await page.evaluate(()=>[...castIds]),[a,b],'group cast is scoped');
        const bar = await page.innerText('#casttext');
        assert(bar.includes('alpha') && bar.includes('beta') && !bar.includes('outside'),'visible cast recipients');
        const sent = sender.waitForEvent('framesent', ({payload}) => {
          if (typeof payload !== 'string' || !payload.startsWith('{')) return false;
          const frame = JSON.parse(payload);
          return frame.type === 'input' && frame.data === ' ';
        });
        await page.keyboard.press('Space');
        assertEq(JSON.parse((await sent).payload).also,[b],'WS frame includes only the other in-scope tab');
        await page.keyboard.press('Backspace');
        await page.click('#caststop');
        const fold = page.waitForResponse(r=>r.request().method()==='PATCH' && r.url().includes('/groups/'+g));
        await menu(group,'fold');
        await fold;
        await page.waitForFunction(()=>document.querySelector('.tgroup.collapsed'));
        const folded = await getGroup();
        assert(folded.collapsed, 'fold persisted');
        await view.selectOption('none');
        await attached(page,x);
        await view.selectOption(key);
        await attached(page,a);
        assertEq(await getGroup(),folded,'view change leaves shared group intact');
        await group.click();
        await tab(b).waitFor();
        const moved = page.waitForResponse(r=>r.url().includes('/sessions/'+a+'/move'));
        await tab(a).press('Control+Shift+ArrowDown');
        await moved;
        await view.selectOption('all');
        assertEq((await getGroup()).sessions,[x,a,b],'keyboard step uses full order');
        await view.selectOption(key);
        await menu(group,'deleteGroup');
        await page.locator('#closedlg').waitFor();
        const prompt = await page.innerText('#closenote');
        assert(prompt.includes('3 tabs total') && prompt.includes('1 hidden'),'delete reports actual and hidden counts');
        await page.click('#closeno');
        const {id:other} = await post('/profiles',{name:'Other',revision:1,env:[]});
        await page.reload();
        await view.selectOption(other);
        assert(!await group.count(),'no heading when all members are hidden');
        assert(await page.locator('.tgroup[data-group="'+empty+'"]').isVisible(),'genuinely empty group stays');
        assertEq((await getGroup()).sessions,[x,a,b],'no group deletion');
      } finally {await stopServer(s);}
    },
  },
  {
    id: 'U32', title: 'BT-011 AC-12: directory creation inherits only managed IDs and uses the latest launch',
    async run({page}) {
      const program = POSIX ? '/bin/bash' : 'powershell.exe';
      const args = label => POSIX ? ['-c','echo '+label+'; exec /bin/bash -l'] :
        ['-NoProfile','-NoExit','-Command','Write-Output '+label];
      const s = await startServer({api:true,config:['[[profiles]]','name="Agent"',
        'program='+JSON.stringify(program),'args='+JSON.stringify(args('CONFIG_AGENT'))]});
      try {
        const post = async (path,body) => (await request(s,'POST',path,{body})).json();
        const profile = {name:'Project',program,args:args('FIRST_AGENT'),revision:0,env:[],cwd:s.dir};
        const {id:key} = await post('/profiles',profile);
        const managed = await post('/api/sessions',{profile_id:key});
        const cfg = await post('/api/sessions',{profile:'Agent',profile_source:'config'});
        const plain = await post('/api/sessions',{});
        const base = s.base + '/?token=' + s.token;
        await page.goto(base + '&view=config:Agent&session=' + managed.id);
        await attached(page,managed.id);
        assert(await waitRows(page,lines=>lines.includes('FIRST_AGENT')),'first program');
        const next = await post('/profiles',{...profile,id:key,revision:1,cwd:null,args:args('SECOND_AGENT')});
        assertEq(next.id,key,'same definition');
        const here = async source => {
          await page.locator('#tabs .tab[data-id="'+source.id+'"]').click({button:'right'});
          await page.click('#tabmenu [data-item="here"]');
          const id = await attached(page,null,source.id);
          await page.waitForFunction(id=>sessionList.some(t=>t.id===id),id);
          const created = await page.evaluate(id=>sessionList.find(t=>t.id===id),id);
          assertEq(created.cwd,source.cwd,'source cwd');
          return created;
        };
        assertEq((await here(managed)).profile_ref.key,key,'same managed ID');
        assert(await waitRows(page,lines=>lines.includes('SECOND_AGENT')),'new managed program');
        for (const src of [cfg,plain]) {
          await page.goto(base + '&view=' + key + '&session=' + src.id);
          await attached(page,src.id);
          assertEq((await here(src)).profile_ref,null,'ordinary shell');
          const lines = await waitRows(page,rows=>rows.some(line=>PROMPT_RE.test(line)));
          assert(lines && !lines.includes('CONFIG_AGENT') && !lines.includes('SECOND_AGENT'),'no agent launched');
        }
        const prior = await page.evaluate(()=>sessionId);
        await page.click('#newwith');
        await page.click('#profmenu .pmdefault');
        await page.waitForFunction(id=>sessionId!==id && sessionList.some(t=>t.id===sessionId && !t.profile_ref),prior);
        await page.locator('#profileview').selectOption('config:Agent');
        await page.click('#new');
        const id = await attached(page,null,cfg.id);
        await page.waitForFunction(id=>sessionList.some(t=>t.id===id && t.profile_ref?.source==='config'),id);
        assert(await waitRows(page,lines=>lines.includes('CONFIG_AGENT')),'config default');
      } finally {await stopServer(s);}
    },
  },
  {
    id: 'U33', title: 'BT-011 AC-12: group creation defaults, scoped close and unavailable view recovery',
    async run({page}) {
      const s = await startServer({api:true});
      try {
        const post = async (path,body) => (await request(s,'POST',path,{body})).json();
        const {id:key} = await post('/profiles',{name:'Dev',revision:0,env:[]});
        const {id:g} = await post('/groups',{name:'Build'});
        await post('/api/sessions',{});
        await page.goto(s.base + '/?token=' + s.token + '&view=' + key);
        const view = page.locator('#profileview');
        await page.waitForFunction(id=>document.querySelector('#profileview')?.value===id && groupsKnown,key);
        const group = page.locator('.tgroup[data-group="'+g+'"]');
        await group.click({button:'right'});
        await page.click('#tabmenu [data-item="newin"]');
        const id = await attached(page,null);
        await page.waitForFunction(([id,g,key])=>sessionList.some(t=>t.id===id && t.group===g && t.profile_ref?.key===key),[id,g,key]);
        await page.click('#new');
        const next = await attached(page,null,id);
        await page.locator('#tabs .tab.active[data-id="'+next+'"] .tclose').click();
        await attached(page,id);
        const db = await (await request(s,'GET','/profiles/manage')).json();
        assert((await post('/profiles/delete',{id:key,revision:db.revision,counts:db.profiles[0].counts})).ok,'deleted');
        await page.waitForFunction(()=>document.querySelector('#new').disabled);
        assert(await view.isVisible() && (await view.locator('option:checked').innerText()).includes('Unavailable'),'last profile unavailable');
        await page.locator('#tabs .tab.active').click({button:'right'});
        await page.click('#tabmenu [data-item="here"]');
        assert((await page.innerText('#tabnote')).includes('unavailable'),'missing managed source refused');
        await page.keyboard.press('Alt+Shift+t');
        assertEq(await page.evaluate(()=>sessionId),id,'shortcut blocked');
        // #304: exercise a slow refresh after detach, including on fast runners.
        await page.evaluate(() => {
          const original = window.fetch;
          const gate = new Promise(resolve => { window.releaseLists = resolve; });
          window.fetch = async (...args) => {
            const response = await original(...args);
            if (closingTabs.size && !sessionId && /\/(past-)?sessions$/.test(new URL(response.url).pathname)) {
              window.waitingForList = true;
              await gate;
            }
            return response;
          };
          window.resumeLists = () => {
            window.fetch = original;
            window.releaseLists();
          };
        });
        await page.locator('#tabs .tab.active .tclose').click();
        await page.waitForFunction(()=>!sessionId && !ws && window.waitingForList);
        await page.evaluate(()=>window.resumeLists());
        // Detach precedes the refresh and the final tab render. Wait for
        // close completion independently of the count we are testing.
        await page.waitForFunction(id=>!sessionId && !ws && !closingTabs.has(id),id);
        assertEq(await page.locator('#tabs .tab').count(),0,'no landing outside view');
        await view.selectOption('all');
        assert(await view.isHidden() && await page.locator('#new').isEnabled(),'recover after deletion');
        await attached(page,null);
      } finally {await stopServer(s);}
    },
  },
  {
    id: 'U34', title: 'BT-011 FR-19: leave Unassigned after the last definition is deleted',
    async run({ page }) {
      const s = await startServer({ api: true });
      try {
        const post = async (path, body) => (await request(s, 'POST', path, { body })).json();
        const { id } = await post('/profiles', { name: 'Project', revision: 0, env: [] });
        const managed = await post('/api/sessions', { profile_id: id });
        const plain = await post('/api/sessions', {});
        await page.goto(s.base + '/?token=' + s.token + '&session=' + managed.id);
        await attached(page, managed.id);
        const view = page.locator('#profileview');
        await view.selectOption('none');
        await attached(page, plain.id);
        await page.waitForFunction(() => inputSocket && inputSocket === ws);
        assert((await post('/profiles/delete', { id, revision: 1, counts: [1,0,0] })).ok, 'delete last profile');
        await page.waitForFunction(() => catalog?.profiles.length === 0);
        assert(await view.isVisible(), 'Unassigned must still offer All sessions');
        await page.reload();
        await attached(page, plain.id);
        await page.locator('#viewhidden').filter({ hasText: '1 hidden' }).waitFor();
        assertEq(await view.inputValue(), 'none', 'still filtered on reload');
        await view.selectOption('all');
        await page.locator('#tabs .tab[data-id="' + managed.id + '"]').waitFor();
        assertEq(await page.locator('#tabs .tab').count(), 2, 'both sessions visible');
        assert(await view.isHidden(), 'no selector needed once back in All sessions');
      } finally { await stopServer(s); }
    },
  },
  {
    id: 'U35', title: 'BT-003 FR-36: bare URL restores the browser’s last tab within the window view',
    async run({ page }) {
      const s = await startServer({ api: true });
      const context = await page.context().browser().newContext();
      try {
        const post = async (path, body) => (await request(s, 'POST', path, { body })).json();
        const first = await post('/api/sessions', {});
        const second = await post('/api/sessions', {});
        const third = await post('/api/sessions', {});
        const url = s.base + '/?token=' + s.token;
        const visit = async (p, query, expected, reason) => {
          await p.goto(url + query);
          assertEq(await attached(p, null), expected, reason);
          await p.waitForFunction(() => inputSocket && inputSocket === ws && sessionList.some(s => s.id === sessionId));
        };
        const initial = await context.newPage();
        await visit(initial, '&session=' + third.id, third.id, 'initial third session');
        await initial.close();
        const back = await context.newPage();
        await visit(back, '', third.id, 'new page restores third session');
        const other = await context.newPage();
        await visit(other, '&session=' + second.id, second.id, 'other window changes browser history');
        await visit(back, '', third.id, 'window memory wins');
        const { id } = await post('/profiles', { name: 'Project', revision: 0, env: [] });
        const managed = await post('/api/sessions', { profile_id: id });
        await visit(other, '&session=' + managed.id, managed.id, 'browser last is outside Unassigned');
        const filtered = await context.newPage();
        await visit(filtered, '&view=none', first.id, 'outside browser last excluded');
        await visit(other, '&session=' + second.id, second.id, 'browser last in scope');
        await visit(await context.newPage(), '&view=none', second.id, 'browser last in scope wins over first');
        assertEq((await openSessions(s)).length, 4, 'opening a page never creates sessions');
      } finally { await context.close(); await stopServer(s); }
    },
  },
  {
    id: 'U29', title: 'BT-011: restarting a cast target with the same assignment invalidates a pending paste',
    async run({ page }) {
      const s = await startServer({api:true});
      try {
        const create = async () => (await (await request(s, 'POST', '/api/sessions', {body:{}})).json()).id;
        const a = await create(), b = await create();
        await page.goto(s.base + '/?token=' + s.token + '&session=' + a);
        await attached(page, a);
        const menu = async (id, item) => {
          await page.locator('#tabs .tab[data-id="' + id + '"]').click({button:'right'});
          await page.click('#tabmenu [data-item="' + item + '"]');
        };
        await menu(a, 'cast');
        await menu(b, 'cast');
        await page.evaluate(() => {
          Object.defineProperty(navigator, 'clipboard', {configurable:true,
            value:{readText:()=>new Promise(resolve => window.finishPaste = resolve)}});
          const send = WebSocket.prototype.send;
          WebSocket.prototype.send = function (data) {
            if (String(data).includes('STALE_CAST')) window.leaked = true;
            return send.call(this, data);
          };
          window.pasteDone = pasteFromClipboard();
        });
        await menu(b, 'restart');
        page.once('dialog', d => d.accept());
        await page.locator('#profiledlg').getByText('Default shell', {exact:true}).click();
        await page.locator('#profiledlg').waitFor({state:'hidden'});
        const removed = await page.evaluate(async ([a,b]) => {
          await refreshSessions();
          return sessionId === a && sessionList.find(s => s.id === b)?.assignment === 0 && !castIds.has(b);
        }, [a,b]);
        // Re-selecting the same ID cannot legitimize the previous clipboard read.
        if (removed) await menu(b, 'cast');
        await page.evaluate(async () => { window.finishPaste('STALE_CAST'); await window.pasteDone; });
        assert(!await page.evaluate(() => window.leaked), 'pending cast paste was sent after restart');
        assert(removed, 'unchanged assignment, restarted target no longer selected');
        // The dialog closes when the PTY is created. The login shell can
        // still be initializing. Stay on A and ignore B's pre-restart prompt.
        const waitTarget = async (pattern, description) => {
          const start = Date.now();
          let marker = -1;
          do {
            const res = await request(s, 'GET', '/api/transcript?session=' + b);
            assertEq(res.status, 200, 'target transcript');
            const {alive, text} = await res.json();
            assert(alive, 'restarted target exited before ' + description);
            const lines = streamLines(text);
            marker = lines.lastIndexOf(RESTORE_LINE);
            if (marker >= 0 && lines.slice(marker + 1).some(line => pattern.test(line))) return Date.now() - start;
            const rejected = await page.evaluate(() => window.castRejected);
            assert(!rejected, 'input-rejected: ' + rejected);
            await sleep(100);
          } while (Date.now() - start < 30000);
          throw new CheckError(marker < 0 ? 'no restart marker in target transcript' :
            'no ' + description + ' in target transcript after restart');
        };
        const promptMs = await waitTarget(PROMPT_RE, 'shell prompt');
        await page.evaluate(() => {
          ws.addEventListener('message', ({data}) => {
            if (typeof data !== 'string' || !data.startsWith('{')) return;
            const msg = JSON.parse(data);
            if (msg.type === 'input-rejected') window.castRejected = msg.code || 'unknown';
          });
        });
        await typeRaw(page, 'echo FRESH_CAST');
        await waitTarget(/^FRESH_CAST$/, 'fresh cast output');
        await page.locator('#tabs .tab[data-id="' + b + '"]').click();
        await attached(page, b);
        // B's first attach ends with replay_end. The UI seals the replay
        // into scrollback (#53), so a live repaint or a transient frame
        // before the seal must not be required to see this command's output.
        await page.waitForFunction(() => term.scrollback.some(row => term.rowText(row) === 'FRESH_CAST'),
          null, { timeout: 30000 });
        await page.locator('#termwrap').hover();
        const pixels = await page.evaluate(() => {
          const row = term.scrollback.findIndex(r => term.rowText(r) === 'FRESH_CAST');
          return Math.ceil((term.scrollback.length - row + 2) * lineH);
        });
        await page.mouse.wheel(0, -pixels);
        assert(await waitRows(page, lines => lines.includes('FRESH_CAST')), 'fresh cast missing from rendered scrollback');
        return 'target prompt observed after ' + promptMs + ' ms, fresh cast rendered from scrollback';
      } finally { await stopServer(s); }
    },
  },
  {
    id: 'U36', title: 'BT-003 FR-86: unverified supervisor state holds the saved tabs without input or fallback',
    async run({ page }) {
      const prepare = dir => fs.mkdirSync(path.join(dir, 'pty-supervisor'));
      let s = await startServer({ restore: true, prepare });
      try {
        const id = 'c0ffee01';
        await page.goto(s.base + '/?token=' + s.token + '&session=' + id);
        const held = page.locator('#restorehold');
        await held.waitFor({state:'visible', timeout:5000});
        const message = await held.innerText();
        for (const part of ['supervisor', 'restored-tab', id, 'Quit', 'restart']) {
          assert(message.includes(part), 'hold should explain ' + part + ': ' + message);
        }
        await page.keyboard.press('Escape');
        assert(await held.isVisible(), 'cannot dismiss the hold and type');
        assert(await page.evaluate(() => ws === null), 'no automatic attach');
        for (const session of [id, 'new']) {
          assertEq((await wsOpen(s, { session })).rejected, 503, 'blocked WebSocket ' + session);
        }
        // Simulate a completed shutdown by the compatible version in this fixture.
        await stopServer(s, {keep:true});
        fs.rmdirSync(path.join(s.dir, 'pty-supervisor'));
        s = await startServer({dir:s.dir, port:s.port});
        await page.click('#heldreload');
        await attached(page, id);
        assertEq((await request(s, 'GET', '/sessions').then(r => r.json())).map(t => t.id), [id], 'same tab after retry');
      } finally { await stopServer(s); }

      // The tray opens the bare URL. With no store to list, the page
      // must still show why it cannot offer a fresh shell.
      s = await startServer({ prepare, config: ['persist_sessions = false'] });
      try {
        await page.goto(s.base + '/?token=' + s.token);
        const held = page.locator('#restorehold');
        await held.waitFor({state:'visible', timeout:5000});
        assert((await held.innerText()).includes('No saved tab list'), 'hold without persistence');
        assert(await page.evaluate(() => ws === null), 'no fallback');
      } finally { await stopServer(s); }
    },
  },
  {
    id: 'U37', title: 'BT-009 FR-53: what a program asks its terminal is answered once, by one page, and never from the history (Issue #411)',
    async run({ page }) {
      let s = await startServer();
      const context = await page.context().browser().newContext({ viewport: { width: 1200, height: 800 } });
      const pages = [];
      // The answers a page gives on its own, in order.
      const open = async (id) => {
        const p = await context.newPage();
        pages.push(p);
        await p.addInitScript(() => {
          window.answers = [];
          const send = WebSocket.prototype.send;
          WebSocket.prototype.send = function (data) {
            let m = null;
            try { m = JSON.parse(data); } catch (_) {}
            if (m && m.type === 'input' && m.auto && !/^\x1b\[[IO]$/.test(m.data)) {
              window.answers.push([m.data, m.asked]);
              if (window.unsent) return; // (what the page is given to read by itself: not the shell's)
            }
            return send.call(this, data);
          };
        });
        await p.goto(`${s.base}/?token=${s.token}&session=${id}`);
        await attached(p, id === 'new' ? null : id);
        await p.waitForFunction(() => term.loaded && !replayJob);
        return p;
      };
      const answers = (p) => p.evaluate(() => window.answers);
      const line = async (p, text) => {
        const deadline = Date.now() + 30000;
        for (;;) {
          const lines = await allLines(p);
          if (lines.includes(text)) return;
          if (Date.now() > deadline) throw new CheckError(`no line "${text}" in ${JSON.stringify(lines.filter(Boolean).slice(-8))}`);
          await sleep(100);
        }
      };
      try {
        let p = await open('new');
        const id = await p.evaluate(() => sessionId);
        assert(await waitRows(p, (r) => r.some((l) => PROMPT_RE.test(l))), 'a prompt');

        // The page by itself: a replay with questions in it, one that comes
        // while it is read, and one that is whole only after it.
        const read = (said) => p.evaluate(async ({ replay, escapes, after, starting, live }) => {
          while (replayJob || outChunks.length) await new Promise((r) => setTimeout(r, 10));
          window.answers.length = 0;
          window.unsent = true;
          const ask = 'x'.repeat(REPLAY_SLICE) + '\r\n'; // (more than one slice before the end)
          replayRestored = false; replayStarting = starting; replayAnswerAfter = after; replayEscapes = escapes === null ? NaN : escapes; awaitingReplay = true;
          takeOutput(ask + replay);
          for (const text of live) takeOutput(text);
          while (replayJob || outChunks.length) await new Promise((r) => setTimeout(r, 10));
          window.unsent = false;
          return window.answers.map(([a, asked]) => [a.replace(/\d+;\d+R$/, 'R'), asked === undefined ? null : asked]);
        }, { escapes: 100, after: 0, starting: false, live: [], ...said });
        const Q = '\x1b[6n', DA = '\x1b[c';
        const POS = '\x1b[R', IS = await p.evaluate(() => { let is; const t = new TermCore(2, 2); t.onResponse = (r) => { is = r; }; t.feed('\x1b[c'); return is; });
        assertEq(await read({ replay: `a${Q}b${DA}c` }), [], 'something was printed since: nobody waits');
        assertEq(await read({ replay: `a${Q}b\x1b[m${DA}${Q}` }), [[IS, 99], [POS, 100]], 'nothing was printed since: who asked may wait still');
        assertEq(await read({ replay: `${Q}\x1b[m${Q}`, after: 98 }), [[POS, 100]], 'up to where the server says, nothing');
        assertEq(await read({ replay: `${Q}after`, starting: true }), [[POS, 100]], 'a shell that is just starting may wait, too');
        assertEq(await read({ replay: `${Q}${DA}`, escapes: null, starting: true, live: [Q] }), [[POS, null]], 'a server that does not count: only what comes now');
        assertEq(await read({ replay: `${Q}b\x1b[1m`, live: ['x', DA] }), [[IS, 101]], 'asked while the replay is read');
        assertEq(await read({ replay: `${DA}b\x1b[`, live: ['6', 'n'] }), [[POS, 100]], 'split across the end of the replay');
        assertEq(await read({ replay: 'b\x1b]11;?', live: ['\x1b', '\\'] }).then((l) => l.map((a) => a[1])), [101], 'the same, a string ended by two characters');

        if (POSIX) { // (A Windows console answers what is asked itself: none of it comes here.)
          p = await open(id);
          const ask = (tag, before = '') => `bash -c '${before}printf "\\033[6n"; read -rsd R x; echo ${tag}; read -t 1 -rsn 1 x && echo ${tag}-twice'`;
          await p.click('#termwrap');
          // Two pages show the tab: one answer.
          for (const each of pages) await each.evaluate(() => { window.answers.length = 0; });
          await typeRaw(p, ask('two'));
          await line(p, 'two');
          await sleep(1500);
          assert(!(await allLines(p)).includes('two-twice'), 'the program got one answer');
          assertEq((await Promise.all(pages.map(answers))).map((a) => a.length), [1, 1], 'both pages answered');
          for (const other of pages.splice(0)) await other.close();
          // Opened again and again: nothing is typed into the shell (which
          // would show it at its prompt).
          let before = null;
          for (let i = 0; i < 4; i++) {
            p = await open(id);
            await sleep(400);
            const now = (await allLines(p)).filter(Boolean);
            if (before) assertEq(now, before, 'what the tab shows when it is opened again');
            before = now;
            await p.close();
          }
          pages.length = 0;
          p = await open(id);
          await p.click('#termwrap');
          await typeRaw(p, 'echo clean-line');
          await line(p, 'clean-line');
          // Asked while no page is there: the next one answers.
          await typeRaw(p, ask('waited', 'sleep 2; '));
          await p.close();
          await sleep(3500);
          p = await open(id);
          await line(p, 'waited');
          await sleep(1200);
          assert(!(await allLines(p)).includes('waited-twice'), 'one answer to what was waiting');
          // The page is left while it reads a long replay, and comes back:
          // nobody has answered yet.
          await p.click('#termwrap');
          await typeRaw(p, ask('left', 'seq 1 60000; sleep 2; '));
          await line(p, '60000');
          const other = (await wsOpen(s, {}));
          await other.waitFor((c) => c.hello());
          const second = other.hello().id;
          await p.evaluate((to) => switchToSession(to), second);
          await attached(p, second);
          await sleep(3500);
          const halfway = await p.evaluate(async ([to, back]) => {
            window.answers.length = 0;
            switchToSession(to);
            while (!(replayJob && sessionId === to)) await new Promise((r) => setTimeout(r, 0));
            switchToSession(back);
            return window.answers.length;
          }, [id, second]);
          assertEq(halfway, 0, 'the replay was not read to its end');
          await attached(p, second);
          await p.evaluate((to) => switchToSession(to), id);
          await line(p, 'left');
          other.close();
          await sleep(1200);
          // A restored tab: its history asked, and nobody waits.
          await sleep(1200);
          await p.close();
          pages.length = 0;
          await stopServer(s, { keep: true });
          s = await startServer({ dir: s.dir, port: s.port });
          p = await open(id);
          assert((await allLines(p)).includes('left'), 'the history is back');
          await p.click('#termwrap');
          await typeRaw(p, 'echo clean-again');
          await line(p, 'clean-again');
          assert(!(await allLines(p)).some((l) => /\d;\d+R/.test(l)), 'no answer to the restored history');
        }
      } finally {
        await context.close().catch(() => {});
        await stopServer(s);
      }
    },
  },
  {
    id: 'U28', title: 'BT-011: show unreadable restart evidence and explicitly resume a held tab',
    async run({ page }) {
      const file = 'restart-pending.json';
      const s = await startServer({restore:true, prepare:dir => fs.writeFileSync(path.join(dir, file), 'broken')});
      try {
        const id = 'c0ffee01';
        await page.goto(s.base + '/?token=' + s.token + '&session=' + id);
        const tab = page.locator('#tabs .tab.active');
        await tab.locator('.tprofile').filter({hasText:'unreadable restart record'}).waitFor();
        assertEq(fs.readFileSync(path.join(s.dir, file), 'utf8'), JSON.stringify([id]), 'held');
        await tab.click({button:'right'});
        await page.click('#tabmenu [data-item="start"]');
        page.once('dialog', dialog => dialog.accept());
        await page.locator('#profiledlg').getByText('Default shell', {exact:true}).click();
        await page.waitForFunction(id => sessionList.some(t => t.id === id && t.alive && !t.profile_pending), id);
        assertEq(fs.readFileSync(path.join(s.dir, file), 'utf8'), '[]', 'released');
      } finally { await stopServer(s); }
    },
  },
  {
    id: 'U26', title: 'BT-011: edit, reveal only on request, seal, select and delete a managed profile',
    async run({ page }) {
      let s = await startServer({ api: true });
      try {
        const { id } = await (await request(s, 'POST', '/api/sessions', { body: {} })).json();
        await page.goto(s.base + '/?token=' + s.token + '&session=' + id);
        await attached(page, id);
        const open = async () => {
          await page.click('#settings');
          await page.click('#manageprofiles');
        };
        const d = page.locator('#profiledlg');
        await open();
        await d.getByText('New profile', {exact:true}).click();
        await d.getByLabel('Profile name').fill('Sandbox');
        await d.getByText('Add variable').click();
        await d.getByLabel('Variable name').fill('BT_TEST');
        const mode = d.getByLabel('Visibility');
        assertEq(await mode.inputValue(), 'private', 'write-only by default');
        await mode.selectOption('visible');
        const value = d.getByLabel('Variable value');
        await value.fill('uiTestValue');
        assertEq(await value.getAttribute('type'), 'password', 'masked entry');
        await d.getByText('Save', {exact:true}).click();
        await d.getByText('Sandbox', {exact:true}).click();
        assertEq(await value.inputValue(), '', 'no saved value on open');
        await d.getByText('Reveal', {exact:true}).click();
        await page.waitForFunction(() => document.querySelector('#profiledlg input[aria-label="Variable value"]').value === 'uiTestValue');
        await mode.selectOption('private');
        await d.getByText('Save', {exact:true}).click();
        await d.getByText('Sandbox', {exact:true}).click();
        assert(await mode.isDisabled() && !(await d.getByText('Reveal', {exact:true}).count()), 'cannot unseal');
        assert(!await page.evaluate(() => JSON.stringify(localStorage).includes('uiTestValue')), 'no persistent copy');
        await page.keyboard.press('Escape');
        await page.click('#newwith');
        await page.click('#profmenu [data-profile="Sandbox"]');
        await page.waitForFunction(() => sessionList.some(t => t.id === sessionId && t.profile_ref?.source === 'managed'));
        await open();
        page.once('dialog', dialog => dialog.accept());
        await d.getByText('Delete', {exact:true}).click();
        await page.keyboard.press('Escape');
        await page.locator('#tabs .tab.active .tprofile').filter({hasText:'deleted'}).waitFor();
        const managed = await page.evaluate(() => sessionId);
        assert((await pollFor(() => readStore(s.dir), r => r.sessions.some(t => t.id === managed && t.binding))).ok, 'managed session saved');
        const { dir, port } = s;
        await page.goto('about:blank');
        await stopServer(s, {keep:true});
        s = await startServer({dir,port});
        await page.goto(s.base + '/?token=' + s.token + '&session=' + managed);
        await page.locator('#tabs .tab.active .tprofile').filter({hasText:'pending'}).waitFor();
        await page.locator('#tabs .tab.active').click({button:'right'});
        await page.click('#tabmenu [data-item="start"]');
        let confirmation;
        page.once('dialog', dialog => { confirmation = dialog.message(); return dialog.accept(); });
        await d.getByText('Default shell', {exact:true}).click();
        await page.waitForFunction(id => sessionList.some(t => t.id === id && t.alive && t.assignment !== 0 && !t.profile_ref), managed);
        assert(confirmation.includes('Sandbox → Default shell') && confirmation.includes('Folder: '), 'start preview');
      } finally { await stopServer(s); }
    },
  },
  {
    id: 'U24', title: 'BT-010: owner, read-only view, explicit UI takeover and invalidation of the old key',
    async run({ page }) {
      const s = await startServer({ api: true });
      try {
        const { id } = await (await request(s, 'POST', '/api/sessions', { body: { name: 'Project' } })).json();
        const { key } = await (await request(s, 'POST', '/api/sessions/' + id + '/lock', { body: { owner: 'line A' } })).json();
        await page.goto(s.base + '/?token=' + s.token + '&session=' + id);
        await attached(page, id);
        const tab = page.locator('#tabs .tab.active');
        const owner = tab.locator('.towner');
        await owner.waitFor({ timeout: 6000 });
        assert((await owner.innerText()).includes('line A'), 'owner shown');
        assert(await tab.locator('.tclose').isDisabled(), 'read only');
        const old = await wsOpen(s, { session: id });
        assert(await old.waitFor(c => c.hello()), 'observer attached');
        const exec = (key, command) => request(s, 'POST', '/api/exec', {
          body: { session: id, expected_session: id, expected_name: 'Project', command },
          headers: key ? { 'X-BT-Operation-Key': key } : {},
        });
        const frame = (key, data) => JSON.stringify({ type: 'input', data, keys: { [id]: key } });
        assertEq((await exec(null, 'echo BADHTTP')).status, 409, 'missing key');
        assertEq((await exec(key, 'echo APIALLOWED')).status, 200, 'owner HTTP input');
        old.ws.send(frame(key, 'echo WSALLOWED\r'));
        assert(await old.waitFor(c => c.plain().includes('WSALLOWED')), 'owner WS input visible');
        old.input('echo BADTEXT\r');
        old.ws.send(Buffer.from('echo BADBIN\r'));
        old.ws.send('echo BADRAW\r');
        old.ws.send(JSON.stringify({ type: 'input', data: 'echo BADAUTO\r', auto: true }));
        const rejected = c => c.json().filter(m => m?.type === 'input-rejected' && m.code === 'locked').length;
        assert(await old.waitFor(c => rejected(c) === 4, 5000), 'text, binary, raw and auto rejected');
        await page.evaluate(() => {
          pasteIntoTerminal('echo BADPASTE');
          ime.value = 'echo BADDRAFT';
          ime.dispatchEvent(new Event('input'));
        });
        await tab.click({ button: 'right' });
        await page.click('#tabmenu [data-item="lock"]');
        const dlg = page.locator('#lockdlg');
        const summary = await dlg.innerText();
        for (const field of [id, 'Project', 'line A', 'Last operation']) assert(summary.includes(field), 'confirmation includes ' + field);
        await dlg.locator('#lockowner').fill('human');
        await dlg.locator('#lockreason').fill('handoff');
        await dlg.locator('button.primary').click();
        await page.waitForFunction(() => document.querySelector('.tab.active .towner')?.textContent.includes('human'));
        assert(await tab.locator('.tclose').isEnabled(), 'human now owns the tab');
        assertEq((await exec(key, 'echo BADOLD')).status, 409, 'old HTTP input');
        old.ws.send(frame(key, 'echo BADLATE\r'));
        assert(await old.waitFor(c => rejected(c) === 5, 5000), 'delayed old connection rejected');
        await page.evaluate(() => ime.dispatchEvent(new Event('input')));
        await runInTab(page, "echo ('handoff-ok')", 'handoff-ok');
        assert(await old.waitFor(c => c.plain().includes('handoff-ok')), 'old connection can still view output');
        await page.evaluate(() => pasteIntoTerminal('echo PASTEOK'));
        await page.keyboard.press('Enter');
        assert(await old.waitFor(c => c.plain().includes('PASTEOK')), 'owner paste delivered');
        assert(!old.plain().includes('BAD'), 'no denied input or draft reached shell');
        const audit = readAudit(s.dir);
        for (const via of ['ws', 'api']) {
          assert(audit.some(l => l.session === id && l.via === via && l.text === 'lock denied input'), via + ' denial audited');
        }
        assert(!audit.some(l => l.raw.includes(key) || l.text.includes('BAD')), 'no keys or denied text logged');
        old.close();
        const headers = { 'X-BT-Operation-Key': key };
        assertEq((await request(s, 'DELETE', '/sessions/' + id, { headers })).status, 409, 'old key refused');
        await page.click('#new');
        await attached(page, null, id);
        await page.evaluate((id) => openSide(id), id);
        await page.waitForFunction((id) => {
          const pane = document.getElementById('sideframe').contentWindow;
          return pane.document.querySelector('.tab.active')?.dataset.id === id &&
            pane.document.querySelector('.tab.active .towner')?.textContent.includes('Owner');
        }, id, { timeout: 7000 });
        await page.evaluate(() => closeSide(true));
        await page.locator('#tabs .tab[data-id="' + id + '"]').click();
        await attached(page, id);
        await tab.click({ button: 'right' });
        await page.click('#tabmenu [data-item="lock"]');
        await dlg.locator('button.primary').click();
        await owner.waitFor({ state: 'detached' });
        assertEq((await openSessions(s))[0].lock, undefined, 'released');
      } finally {
        await stopServer(s);
      }
    },
  },
  {
    id: 'U25', title: 'a Past takeover arriving after the list enables reopen and delete (#270)',
    async run({ page }) {
      const s = await startServer({ api: true });
      const takeover = (url) => url.pathname.endsWith('/takeover');
      let deliver;
      const gate = new Promise((resolve) => { deliver = resolve; });
      try {
        const { id } = await (await request(s, 'POST', '/api/sessions', { body: {} })).json();
        const { key } = await (await request(s, 'POST', '/api/sessions/' + id + '/lock', { body: { owner: 'agent' } })).json();
        const headers = { 'X-BT-Operation-Key': key };
        assertEq((await request(s, 'POST', '/sessions/' + id + '/close', { headers })).status, 200, 'close locked tab');
        await page.goto(s.base + '/?token=' + s.token);
        await page.click('#more');
        await page.click('#past');
        const row = page.locator('.prow[data-id="' + id + '"]');
        await row.locator('.plock').click();
        await page.route(takeover, async (route) => {
          const response = await route.fetch();
          await page.evaluate(() => refreshPast());
          await gate;
          await route.fulfill({ response });
        });
        await page.fill('#lockowner', 'human');
        await page.fill('#lockreason', 'restore');
        await page.click('#lockdlg button.primary');
        await page.waitForFunction(() => document.querySelector('.prow .pname')?.textContent.includes('human'), null, { timeout: 8000 });
        assert(await row.locator('.preopen').isDisabled(), 'no key yet');
        deliver();
        await page.waitForFunction(() => document.querySelector('.prow .preopen:enabled'), null, { timeout: 8000 });
        assert(await row.locator('.pdelete').isEnabled(), 'delete enabled');
        await row.locator('.preopen').click();
        await attached(page, null);
        await page.waitForFunction(() => document.querySelector('.tab.active .towner')?.textContent.includes('Owner'));
      } finally {
        deliver();
        await page.unroute(takeover);
        await stopServer(s);
      }
    },
  },
  {
    id: 'U19', title: 'the page raised no script errors',
    async run({ pageErrors }) {
      assertEq(pageErrors, [], 'page errors');
    },
  },
  {
    id: 'U37', title: 'E2E: the server is killed without notice and stays away for 30 s, past the page\'s quick tries; started again, the page is back on its tab by itself, on no other, and what was typed meanwhile is not sent',
    async run({ page: main }) {
      const server = await startServer({ api: true });
      const { dir, port } = server;
      let next = null;
      const context = await main.context().browser().newContext({ viewport: { width: 1200, height: 800 } });
      try {
        const page = await context.newPage();
        const errors = [];
        page.on('pageerror', (e) => errors.push(String(e.message)));
        await page.goto(`${server.base}/?token=${server.token}&session=new`);
        const first = await attached(page, null, null);
        await page.click('#new');
        const mine = await attached(page, null, first);
        await page.click('#termwrap');
        assert(await waitRows(page, (r) => r.some((l) => PROMPT_RE.test(l))), 'no prompt');
        await type(page, "echo ('be'+'fore-stop')");
        assert(await waitRows(page, (r) => r.includes('before-stop')), 'the first echo');
        const saved = await pollFor(() => readStore(dir), (r) => r && [first, mine].every((id) => r.sessions.some((t) => t.id === id)), 20000);
        assert(saved.ok, 'the store never held both tabs');
        const asked = [];
        page.on('websocket', (ws) => asked.push(new URL(ws.url()).searchParams.get('session')));
        await stopServer(server, { keep: true });
        await sleep(20000);
        await page.keyboard.type('typed-while-away', { delay: 5 });
        await page.keyboard.press('Enter');
        await sleep(10000);
        const away = await page.evaluate(() => ({ id: sessionId, ws: ws === null, slow: seatSlow, note: document.getElementById('loadnote').textContent, rows: Array.from(document.querySelectorAll('#term > .trow')).map((el) => el.textContent.trimEnd()) }));
        assertEq([away.id, away.ws, away.slow], [mine, true, true], 'while the server is away (its quick tries used up)');
        assert(!/Gave up/.test(away.note) && away.rows.includes('before-stop'), `its last screen, and no giving up: ${JSON.stringify(away)}`);
        next = await startServer({ api: true, dir, port });
        const since = Date.now();
        await page.waitForFunction((id) => sessionId === id && ws && ws.readyState === 1 && inputSocket === ws, mine, { timeout: 30000 });
        const took = Date.now() - since;
        await page.waitForFunction(notSent, null, { timeout: 5000 });
        await type(page, "echo ('af'+'ter-stop')");
        assert(await waitRows(page, (r) => r.includes('after-stop')), 'typing after the return');
        assert(!(await allLines(page)).some((l) => l.includes('typed-while-away')), 'what was typed while away reached the shell');
        assert(asked.length > 0 && asked.every((id) => id === mine), `the tabs the page asked for: ${JSON.stringify(asked)}`);
        assertEq((await request(next, 'GET', '/sessions').then((r) => r.json())).map((t) => t.id), [first, mine], 'the tabs');
        assertEq(errors, [], 'page errors');
        return `back on ${mine} ${took} ms after the server answered again`;
      } finally {
        await context.close();
        await stopServer(next || server);
      }
    },
  },
  {
    id: 'U38', title: 'E2E: what is typed while the page\'s connection is broken is not sent when it is back; a tab is closed while it is broken: the page says that the session has ended, shows no other tab in its place, and sends what is typed nowhere; the tab the user then picks is opened',
    async run({ page: main }) {
      const s = await startServer({ api: true });
      // The page reaches the server through a relay that can be shut.
      const sockets = new Set();
      let shut = false;
      const relay = net.createServer((from) => {
        if (shut) { from.destroy(); return; }
        const to = net.connect(s.port, '127.0.0.1');
        for (const x of [from, to]) { sockets.add(x); x.on('close', () => sockets.delete(x)); x.on('error', () => {}); }
        from.pipe(to); to.pipe(from);
      });
      await new Promise((resolve) => relay.listen(0, '127.0.0.1', resolve));
      const context = await main.context().browser().newContext({ viewport: { width: 1200, height: 800 } });
      try {
        const page = await context.newPage();
        const errors = [];
        page.on('pageerror', (e) => errors.push(String(e.message)));
        await page.goto(`http://127.0.0.1:${relay.address().port}/?token=${s.token}&session=new`);
        const other = await attached(page, null, null);
        await page.click('#new');
        const mine = await attached(page, null, other);
        await page.click('#termwrap');
        assert(await waitRows(page, (r) => r.some((l) => PROMPT_RE.test(l))), 'no prompt');
        await type(page, "echo ('last'+'-screen')");
        assert(await waitRows(page, (r) => r.includes('last-screen')), 'the echo');
        const cut = async () => {
          shut = true;
          for (const x of sockets) x.destroy();
          await page.waitForFunction(() => ws === null, null, { timeout: 10000 });
        };
        // A break the session lives through: what is typed meanwhile is
        // not sent with the first key after it.
        await cut();
        await page.keyboard.type('typed-in-the-gap', { delay: 5 });
        shut = false;
        await page.waitForFunction((id) => sessionId === id && ws && ws.readyState === 1 && inputSocket === ws, mine, { timeout: 30000 });
        await page.waitForFunction(notSent, null, { timeout: 5000 });
        await type(page, "echo ('back'+'-again')");
        assert(await waitRows(page, (r) => r.includes('back-again')), 'typing after the return');
        assert(!(await allLines(page)).some((l) => l.includes('typed-in-the-gap')), 'what was typed in the gap was sent after it');
        await cut();
        assertEq((await request(s, 'POST', `/sessions/${mine}/close`)).status, 200, 'close');
        shut = false;
        await page.waitForFunction(() => document.getElementById('loadtitle').textContent === 'This session has ended.', null, { timeout: 30000 });
        const said = await page.evaluate(() => ({ id: sessionId, ws: ws === null, retry: document.getElementById('loadretry').hidden, shown: !document.getElementById('loading').hidden }));
        assertEq(said, { id: mine, ws: true, retry: true, shown: true }, 'the page');
        assert((await rows(page)).includes('back-again'), 'its last screen is gone');
        await page.keyboard.type('typed-after-the-end', { delay: 5 });
        await page.keyboard.press('Enter');
        await sleep(6000); // past a poll of the list
        assertEq(await page.evaluate(() => [sessionId, ws === null]), [mine, true], 'a poll later');
        const text = await request(s, 'GET', `/api/transcript?session=${other}`).then((r) => r.json());
        assert(!text.text.includes('typed-after-the-end'), 'what was typed went into the other tab');
        await page.click(`#tabs .tab[data-id="${other}"]`);
        await attached(page, other);
        assert(await page.waitForFunction(() => document.getElementById('loading').hidden, null, { timeout: 10000 }), 'the note stayed over the other tab');
        assertEq(errors, [], 'page errors');
        return `${mine} said to have ended; ${other} opened when it was picked`;
      } finally {
        await context.close();
        for (const x of sockets) x.destroy();
        await new Promise((resolve) => relay.close(resolve));
        await stopServer(s);
      }
    },
  },
];

// Run every UI check.
async function runUi(log = console.log) {
  // `ctx.s` is replaced when a check restarts the server (U17).
  const ctx = { s: await startServer() };
  let browser;
  try {
    browser = await launchBrowser();
    const page = await browser.newPage({ viewport: { width: 1200, height: 800 } });
    const pageErrors = [];
    page.on('pageerror', (e) => pageErrors.push(String(e.message)));
    Object.assign(ctx, { page, pageErrors });
    const results = await runChecks(UI_CHECKS, ctx, log);
    try {
      fs.mkdirSync(OUT_DIR, { recursive: true });
      await page.screenshot({ path: path.join(OUT_DIR, 'ui.png') });
    } catch (_) { /* evidence only */ }
    return results;
  } finally {
    if (browser) await browser.close().catch(() => {});
    await stopServer(ctx.s);
  }
}

module.exports = {
  runUi, UI_CHECKS,
  // The page-driving helpers, for the other suites' UI checks.
  launchBrowser, rows, allLines, waitRows, type, tabs, waitTabs, attached, runInTab, closeTab, pastDialog, waitPastDialog,
  openSessions, pastSessions, count, RESTORE_LINE, REOPEN_LINE,
};

if (require.main === module) {
  runUi().then((results) => {
    const bad = results.filter((r) => r.verdict !== r.expect);
    console.log(`ui: ${results.length - bad.length}/${results.length} as expected`);
    process.exit(bad.length ? 1 : 0);
  }).catch((e) => { console.error(e); process.exit(2); });
}

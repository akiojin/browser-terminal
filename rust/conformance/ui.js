// UI checks (Playwright, headless): open the server's page — the repo's
// ui.html, unchanged — in a real browser, create a session, type, and read
// what the page actually rendered (the DOM text of the terminal rows).
//
// U09 onwards: the session tabs and the past sessions (Issue #72; BT-003
// FR-21..FR-31) — create, switch, close, reopen, delete, and a restart.
// The Node server has no past sessions (the slice-2 protocol); there the
// same checks assert that the page still works: the button is hidden and
// the tab's × ends the session through DELETE /sessions/:id.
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
const {
  JP_TEXT, sleep, startServer, stopServer, request, assert, assertEq, runChecks, checkIssue73, markerCommand, readMarked,
  readStore, pollFor, CheckError,
} = require('./lib');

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
// The past sessions the server lists; null when it has none of that (404).
async function pastSessions(s) {
  const res = await request(s, 'GET', '/past-sessions');
  if (res.status === 404) { await res.arrayBuffer(); return null; }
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
  assert(await waitRows(page, (r) => r.some((l) => /^PS .*>/.test(l))), 'no PowerShell prompt in the tab');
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

// The Past sessions dialog as rendered.
function pastDialog(page) {
  return page.evaluate(() => ({
    open: document.getElementById('pastdlg').open,
    rows: Array.from(document.querySelectorAll('#pastlist .prow')).map((el) => ({
      id: el.dataset.id,
      name: el.querySelector('.pname').textContent,
      meta: el.querySelector('.pmeta').textContent,
      buttons: Array.from(el.querySelectorAll('button')).map((b) => b.textContent),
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

// A server without past sessions (the Node server: the slice-2 protocol).
// The page must still work there: the button is hidden, the × ends the
// session through DELETE /sessions/:id.
const NO_PAST = 'this server has no past sessions (slice-2 protocol): the page hides the button and × ends the session for good';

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
    id: 'U08', title: 'the page raised no script errors',
    async run({ pageErrors }) {
      assertEq(pageErrors, [], 'page errors');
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
    id: 'U12', title: 'tabs: a shell that exits on its own stays an open tab, marked exited — without a reload',
    async run(ctx) {
      const { page, s, id, id2 } = ctx;
      await page.click('#new');
      ctx.id3 = await attached(page, null, id2);
      await waitTabs(page, (t) => t.length === 3 && t[2].active && t[2].id === ctx.id3);
      await page.click('#termwrap');
      assert(await waitRows(page, (r) => r.some((l) => /^PS .*>/.test(l))), 'no PowerShell prompt in the third tab');
      await type(page, 'exit');
      const list = await waitTabs(page, (t) => t.length === 3 && t[2].state === 'exited');
      assertEq(list.map((t) => [t.id, t.text, t.state]),
        [[id, 'shell-1', 'live'], [id2, 'shell-2', 'live'], [ctx.id3, 'shell-3 (exited)', 'exited']], 'the tab bar');
      assertEq((await openSessions(s)).map((x) => [x.id, x.alive]), [[id, true], [id2, true], [ctx.id3, false]], 'the sessions the server has');
      const past = await pastSessions(s);
      if (past) assertEq(past, [], 'past sessions (exiting is not closing)');
    },
  },
  {
    id: 'U13', title: 'tabs: × closes the tab and ends the shell; the next tab takes over; no shell is started in its place; the session is kept as a past session',
    async run(ctx) {
      const { page, s, id, id2, id3 } = ctx;
      await page.click(`#tabs .tab[data-id="${id2}"]`);
      await attached(page, id2);
      const pid = await shellPid(page, 'pid13');
      assert(processAlive(pid), `the shell (pid ${pid}) is running before the close`);
      await closeTab(page, id2);
      const list = await waitTabs(page, (t) => t.length === 2);
      assertEq(list.map((t) => [t.id, t.active]), [[id, false], [id3, true]], 'the tab bar (the tab to the right is active)');
      await assertShown(page, id3, 'shell-3', 'after closing the active tab');
      // The shell is gone as a process, not merely unlisted.
      const deadline = Date.now() + 15000;
      while (processAlive(pid) && Date.now() < deadline) await sleep(100);
      assert(!processAlive(pid), `the shell (pid ${pid}) is still running after its tab was closed`);
      // Nothing took its place: the page's recovery must not open a shell.
      await sleep(6000); // past the page's list poll and its first reconnect delays
      assertEq((await openSessions(s)).map((x) => x.id), [id, id3], 'the sessions the server has');
      assertEq((await tabs(page)).map((t) => t.id), [id, id3], 'the tab bar, a poll later');

      const past = await pastSessions(s);
      const button = await page.evaluate(() => !document.getElementById('past').hidden);
      if (past === null) {
        assertEq(button, false, 'the Past sessions button on a server without past sessions');
        return NO_PAST;
      }
      assertEq(button, true, 'the Past sessions button is shown');
      assertEq(past.map((x) => [x.id, x.name]), [[id2, 'shell-2']], 'past sessions');
      assert(past[0].bytes > 0 && past[0].closed_at && past[0].created_at && past[0].last_active_at,
        `the past session keeps its history and times: ${JSON.stringify(past[0])}`);
      // On disk at once (the server is not stopped): open tabs and past
      // sessions apart, the history with the past session.
      const saved = await pollFor(() => readStore(s.dir),
        (st) => Array.isArray(st.store.past_sessions) && st.store.past_sessions.some((r) => r.id === id2), 10000);
      assert(saved.ok, 'the store never showed the closed session as a past session');
      assertEq(saved.value.store.sessions.map((r) => r.id).sort(), [id, id3].sort(), 'the open tabs in the store');
      assertEq(Object.keys(saved.value.store), ['version', 'sessions', 'past_sessions'], 'top-level keys, in order');
      assertEq(saved.value.store.version, 1, 'format version');
      const record = saved.value.store.past_sessions[0];
      assertEq(Object.keys(record), ['id', 'name', 'user_name', 'cwd', 'created_at', 'last_active_at', 'closed_at', 'scrollback'],
        'past record keys, in order');
      assert(Buffer.from(record.scrollback, 'base64').toString('utf8').includes('tabtwo'), 'the stored history holds the tab\'s output');
      return `shell pid ${pid} ended; kept as a past session (${past[0].bytes} bytes)`;
    },
  },
  {
    id: 'U14', title: 'past sessions: the dialog lists the closed session with its name and times, with Reopen and Delete',
    async run({ page, s, id2 }) {
      if ((await pastSessions(s)) === null) return NO_PAST;
      await page.click('#past');
      const dlg = await waitPastDialog(page, (d) => d.open && d.rows.length === 1);
      assertEq([dlg.rows[0].id, dlg.rows[0].name, dlg.rows[0].buttons], [id2, 'shell-2', ['Reopen', 'Delete']], 'the entry');
      const time = '\\d{4}-\\d\\d-\\d\\d \\d\\d:\\d\\d';
      assert(new RegExp(`^closed ${time} · created ${time} · last active ${time} · `).test(dlg.rows[0].meta),
        `the entry's times: ${JSON.stringify(dlg.rows[0].meta)}`);
      assert(/most recently closed sessions are kept/.test(dlg.note), `the dialog states the retention limit: ${JSON.stringify(dlg.note)}`);
      // A past session is not a tab.
      assert(!(await tabs(page)).some((t) => t.id === id2), 'the closed session is still a tab');
      return dlg.rows[0].meta;
    },
  },
  {
    id: 'U15', title: 'past sessions: Reopen brings the scrollback back as a new tab with a fresh shell, the marker once on its own line',
    async run(ctx) {
      const { page, s, id, id2, id3 } = ctx;
      if ((await pastSessions(s)) === null) { ctx.reopened = null; return NO_PAST; }
      await page.click(`#pastlist .prow[data-id="${id2}"] .preopen`);
      ctx.reopened = await attached(page, null, id3);
      assert(![id, id2, id3].includes(ctx.reopened), `the reopened tab has an id of its own (got ${ctx.reopened})`);
      assertEq((await pastDialog(page)).open, false, 'the dialog closed');
      // Its name and creation time carry over, so it is back in its place.
      const list = await waitTabs(page, (t) => t.length === 3 && t.some((x) => x.id === ctx.reopened && x.active));
      assertEq(list.map((t) => [t.id, t.text, t.state, t.active]),
        [[id, 'shell-1', 'live', false], [ctx.reopened, 'shell-2', 'live', true], [id3, 'shell-3 (exited)', 'exited', false]], 'the tab bar');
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
      assertEq(await pastSessions(s), [], 'past sessions after the reopen');
      assertEq((await openSessions(s)).map((x) => [x.id, x.name, x.alive]),
        [[id, 'shell-1', true], [ctx.reopened, 'shell-2', true], [id3, 'shell-3', false]], 'the sessions the server has');
      return `reopened as ${ctx.reopened}, fresh shell pid ${pid}`;
    },
  },
  {
    id: 'U16', title: 'past sessions: Delete removes a past session for good — on the second click, not the first',
    async run(ctx) {
      const { page, s, id, id3, reopened } = ctx;
      if ((await pastSessions(s)) === null) return NO_PAST;
      await closeTab(page, reopened);
      await waitTabs(page, (t) => t.length === 2);
      assertEq((await pastSessions(s)).map((x) => x.id), [reopened], 'past sessions after closing the reopened tab');
      await page.click('#past');
      await waitPastDialog(page, (d) => d.open && d.rows.length === 1 && d.rows[0].id === reopened);
      const del = `#pastlist .prow[data-id="${reopened}"] .pdelete`;
      await page.click(del);
      // The first click only asks: nothing is deleted yet.
      const asked = await waitPastDialog(page, (d) => d.rows.length === 1 && d.rows[0].buttons[1] !== 'Delete');
      assertEq(asked.rows[0].buttons, ['Reopen', 'Delete for good?'], 'the buttons after the first click');
      assertEq((await pastSessions(s)).map((x) => x.id), [reopened], 'past sessions after the first click');
      await page.click(del);
      const after = await waitPastDialog(page, (d) => d.rows.length === 0);
      assertEq(after.empty, 'No past sessions.', 'the empty dialog');
      assertEq(await pastSessions(s), [], 'past sessions after the delete');
      // Gone from the store as well; with none left the file is the plain format again.
      const saved = await pollFor(() => readStore(s.dir), (st) => !('past_sessions' in st.store), 10000);
      assert(saved.ok, 'the deleted session is still in the store');
      assertEq(Object.keys(saved.value.store), ['version', 'sessions'], 'top-level keys with no past sessions');
      assert(!saved.value.text.includes(reopened), 'the store still mentions the deleted session');
      assertEq(saved.value.store.sessions.map((r) => r.id).sort(), [id, id3].sort(), 'the open tabs in the store');
      await page.click('#pastclose');
      assertEq((await pastDialog(page)).open, false, 'the dialog closed');
    },
  },
  {
    id: 'U17', title: 'restart: exactly the open tabs come back as tabs — the exited one exited; a closed session does not come back',
    async run(ctx) {
      const { page, id, id3 } = ctx;
      // One more session, used and then closed: it must not be restored.
      await page.click('#new');
      const closed = await attached(page, null, id3);
      await runInTab(page, "echo ('clo'+'sed')", 'closed');
      await closeTab(page, closed);
      await waitTabs(page, (t) => t.length === 2);
      const hadPast = (await pastSessions(ctx.s)) !== null;
      if (hadPast) {
        const saved = await pollFor(() => readStore(ctx.s.dir),
          (st) => (st.store.past_sessions || []).some((r) => r.id === closed), 10000);
        assert(saved.ok, 'the closed session was not saved as a past session');
      } else {
        const saved = await pollFor(() => readStore(ctx.s.dir), (st) => !st.sessions.some((r) => r.id === closed), 10000);
        assert(saved.ok, 'the closed session is still in the store');
      }
      const before = (await openSessions(ctx.s)).map((x) => [x.id, x.name]);
      assertEq(before, [[id, 'shell-1'], [id3, 'shell-3']], 'the open tabs before the restart');

      // A hard kill and a new process on the same directory and port.
      const { kind, dir, port } = ctx.s;
      await stopServer(ctx.s, { keep: true });
      ctx.s = await startServer(kind, { dir, port });
      const s = ctx.s;
      assertEq(s.startup.firstList.map((x) => [x.id, x.name, x.alive]), [[id, 'shell-1', true], [id3, 'shell-3', false]],
        'the first list /sessions served after the restart');

      await page.goto(`${s.base}/?token=${s.token}&session=${id}`);
      await attached(page, id);
      const list = await waitTabs(page, (t) => t.length > 0 && t.some((x) => x.active));
      assertEq(list.map((t) => [t.id, t.text, t.state, t.active]),
        [[id, 'shell-1', 'live', true], [id3, 'shell-3 (exited)', 'exited', false]], 'the tab bar after the restart');
      await assertShown(page, id, 'shell-1', 'after the restart');
      const deadline = Date.now() + 15000;
      let lines = [];
      while (Date.now() < deadline && !(lines = await allLines(page)).includes('inone')) await sleep(200);
      assert(lines.includes('inone'), 'the restored tab shows its history');
      // How the restore marker renders is reported, not asserted here: the
      // stream-level rule is X04's. The marker's boundary homes the cursor
      // (DECSTBM), so on the page it is written over the screen's second
      // row, where the fresh shell's first repaint can erase it again.
      await sleep(1500);
      const markers = count(await allLines(page), RESTORE_LINE);

      const past = await pastSessions(s);
      if (past === null) return `2 tabs restored (restore marker lines rendered: ${markers}); the closed session is gone (slice-2 protocol)`;
      // Kept across the restart — as a past session, with no shell.
      assertEq(past.map((x) => [x.id, x.name]), [[closed, 'shell-4']], 'past sessions after the restart');
      await page.click('#past');
      const dlg = await waitPastDialog(page, (d) => d.open && d.rows.length === 1);
      assertEq([dlg.rows[0].id, dlg.rows[0].name], [closed, 'shell-4'], 'the dialog after the restart');
      await page.click('#pastclose');
      ctx.kept = closed;
      return `2 tabs restored (restore marker lines rendered: ${markers}); ${closed} is still a past session`;
    },
  },
  {
    id: 'U18', title: 'tabs: closing the last tab leaves no session — no shell starts on its own; + starts one again',
    async run(ctx) {
      const { page, s, id, id3 } = ctx;
      await closeTab(page, id3);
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
      return `no session, then ${list[0].text}`;
    },
  },
  {
    id: 'U19', title: 'the page raised no script errors in the tab and past-session checks',
    async run({ pageErrors }) {
      assertEq(pageErrors, [], 'page errors');
    },
  },
];

// Run every UI check against `kind`.
async function runUi(kind, log = console.log) {
  // `ctx.s` is replaced when a check restarts the server (U17).
  const ctx = { s: await startServer(kind) };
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
      await page.screenshot({ path: path.join(OUT_DIR, `ui-${kind}.png`) });
    } catch (_) { /* evidence only */ }
    return results;
  } finally {
    if (browser) await browser.close().catch(() => {});
    await stopServer(ctx.s);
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

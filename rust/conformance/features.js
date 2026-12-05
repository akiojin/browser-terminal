// Feature checks: what the existing Node suites verified beyond the wire
// protocol and the store (BT-008 FR-10/FR-11), and what the Rust server
// adds — each against whichever server `kind` names, the regular path, the
// irregular ones, and through the real page where a page is involved.
//
//   F01-F02  the agent API reads a past session's transcript (Issue #82)
//   F03-F05  POST /perf and perf.log (BT-006 FR-15)
//   F06-F08  the idle timeout (idle_timeout_minutes)
//   F09-F13  config keys end to end, small wire cases, a missing shell
//   F14-F17  the process: a refused start, Ctrl+C, Ctrl+C during a restore
//
// Where the two servers differ ON PURPOSE the check says so in its title
// and asserts each side's own behaviour; the list of those differences is
// in rust/README.md.
'use strict';

const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawnSync } = require('child_process');
const {
  REPO, sleep, startServer, stopServer, interruptServer, request, wsOpen, readStore, readAudit, pollFor,
  assert, assertEq, runChecks, CheckError,
} = require('./lib');
const { run, AUDIT_LINE } = require('./protocol');
const ui = require('./ui');

const EXIT_NOTE = '\r\n\x1b[33m[process exited]\x1b[0m\r\n';
const IDLE_NOTE = '\r\n\x1b[33m[session closed: idle timeout]\x1b[0m\r\n';
const STOPPED_NOTE = '\r\n\x1b[33m[session closed: server stopped]\x1b[0m\r\n';
const RFC3339 = /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}[+-]\d\d:\d\d$/;
const TRANSCRIPT_KEYS = ['session', 'name', 'seq', 'alive', 'text'];
const RESTORE_TEXT = '--- session restored after restart';

const json = async (res) => (res.status === 200 ? res.json() : (await res.arrayBuffer(), null));

async function transcript(s, id, since) {
  const res = await request(s, 'GET', `/api/transcript?session=${id}${since === undefined ? '' : `&since=${since}`}`);
  return { status: res.status, body: await json(res) };
}

async function exec(s, session, command) {
  const res = await request(s, 'POST', '/api/exec', { body: { session, command } });
  return { status: res.status, body: await json(res) };
}

// Poll the transcript until `pred(body)` holds.
async function transcriptWhen(s, id, pred, what, timeoutMs = 30000) {
  const deadline = Date.now() + timeoutMs;
  let last = null;
  for (;;) {
    last = await transcript(s, id);
    if (last.status === 200 && pred(last.body)) return last.body;
    if (Date.now() >= deadline) throw new CheckError(`${what}: last answer ${JSON.stringify(last).slice(0, 400)}`);
    await sleep(150);
  }
}

// A hard kill and a new process on the same directory and port.
async function restart(ctx) {
  const { kind, dir, port } = ctx.s;
  await stopServer(ctx.s, { keep: true });
  ctx.s = await startServer(kind, { dir, port });
  return ctx.s;
}

const outputHas = (s, text) => s.output().includes(text);

// --- F01-F02: the transcript of a past session (Issue #82) ---------------------

const TRANSCRIPT_CHECKS = [
  {
    id: 'F01', title: 'a session whose shell exited still answers /api/transcript with its last output (#82); /api/exec does not',
    async run(ctx) {
      const { s } = ctx;
      const made = await (await request(s, 'POST', '/api/sessions', { body: { name: 'reader' } })).json();
      const id = made.id;
      ctx.id = id;
      assertEq((await exec(s, id, "echo ('tr'+'82-'+(40+2))")).status, 200, 'exec');
      await transcriptWhen(s, id, (b) => b.text.includes('tr82-42'), 'the output never showed');
      // The agent ends the shell itself and keeps the seq it was given.
      const sent = await exec(s, id, 'exit');
      assertEq(sent.status, 200, 'exec exit');
      const held = sent.body.seq;
      // (The reference does not put its exit note into the transcript;
      // the Rust server's kept history ends with it.)
      const note = s.kind === 'rust' ? '[process exited]' : 'exit';
      const after = await transcriptWhen(s, id, (b) => b.alive === false && b.text.includes(note),
        'the transcript never showed the exit');
      assertEq(Object.keys(after), TRANSCRIPT_KEYS, 'keys, in order');
      assertEq([after.session, after.name, after.alive], [id, 'reader', false], 'session / name / alive');
      assert(after.text.includes('tr82-42'), 'the earlier output is still there');
      assert(!after.text.includes('\x1b'), 'plain text: no escape sequences');
      // With the seq the agent holds: what came after its command.
      const since = (await transcript(s, id, held)).body;
      assert(since.text.includes(note), `since=${held} reads the end of the session: ${JSON.stringify(since.text.slice(-80))}`);
      assertEq((await transcript(s, id, after.seq)).body.text, '', 'since = the newest entry reads nothing');
      assertEq((await transcript(s, id, 999999)).body.text, '', 'since far ahead reads nothing');
      ctx.after = after;
      if (s.kind === 'node') {
        // The reference keeps the session listed as exited; typing is 410.
        assertEq((await exec(s, id, 'x')).status, 410, 'exec into the exited session');
        return `Node: still listed, exited; transcript seq ${after.seq}`;
      }
      // Rust: the exit closed the tab (BT-003 FR-32). It is a past session,
      // read-only: nothing can be typed, nothing lists it as a session.
      assertEq((await exec(s, id, 'x')).status, 404, 'exec into the past session');
      assertEq((await (await request(s, 'GET', '/api/sessions')).json()).map((x) => x.id), [], '/api/sessions');
      const past = (await (await request(s, 'GET', '/past-sessions')).json()).sessions;
      assertEq(past.map((x) => x.id), [id], 'the past sessions');
      assert(after.seq > held, `the kept history is numbered above everything the session had (seq ${after.seq} > ${held})`);
      // Still the token, and still nothing for the wrong id.
      assertEq((await request(s, 'GET', `/api/transcript?session=${id}`, { auth: 'none' })).status, 401, 'without the token');
      assertEq((await transcript(s, id.toUpperCase())).status, 404, 'ids are exact');
      assertEq((await transcript(s, `${id}x`)).status, 404, 'a longer id');
      assertEq((await transcript(s, encodeURIComponent(`../${id}`))).status, 404, 'a path-like id');
      return `past session ${id}: transcript seq ${after.seq} (the agent held ${held}), ${after.text.length} chars`;
    },
  },
  {
    id: 'F02', title: 'past-session transcript: a closed tab reads the same way; it survives a restart; deleted or reopened, the id is gone (Rust). Node: a deleted session is 404',
    async run(ctx) {
      const { id, after } = ctx;
      if (ctx.s.kind === 'node') {
        assertEq((await request(ctx.s, 'DELETE', `/sessions/${id}`)).status, 200, 'DELETE');
        assertEq((await transcript(ctx.s, id)).status, 404, 'transcript of the deleted session');
        return 'Node: no past sessions; a deleted session has no transcript';
      }
      // A tab closed by the user while its shell runs.
      const other = await (await request(ctx.s, 'POST', '/api/sessions', { body: { name: 'closed-live' } })).json();
      assertEq((await exec(ctx.s, other.id, "echo ('li'+'ve-'+(7*6))")).status, 200, 'exec');
      await transcriptWhen(ctx.s, other.id, (b) => b.text.includes('live-42'), 'the output never showed');
      assertEq((await request(ctx.s, 'POST', `/sessions/${other.id}/close`)).status, 200, 'close');
      const closed = (await transcript(ctx.s, other.id)).body;
      assertEq([closed.session, closed.name, closed.alive], [other.id, 'closed-live', false], 'the closed tab');
      assert(closed.text.includes('live-42') && !closed.text.includes('[process exited]'),
        'its output, and no exit note: the shell did not exit, the tab was closed');
      // A tab closed before its shell printed anything: nothing to read, no error.
      const silent = await (await request(ctx.s, 'POST', '/api/sessions', { body: {} })).json();
      assertEq((await request(ctx.s, 'POST', `/sessions/${silent.id}/close`)).status, 200, 'close at once');
      const nothing = (await transcript(ctx.s, silent.id)).body;
      assertEq([nothing.alive, typeof nothing.text, typeof nothing.seq], [false, 'string', 'number'], 'a past session with (almost) no output');

      // A hard kill and a restart: the history is read from the store.
      const saved = await pollFor(() => readStore(ctx.s.dir),
        (st) => (st.store.past_sessions || []).length === 3, 10000);
      assert(saved.ok, 'the three past sessions were not saved');
      const s = await restart(ctx);
      const back = (await transcript(s, id)).body;
      assertEq([back.session, back.name, back.alive, back.seq], [id, 'reader', false, 1], 'after the restart: one entry');
      assertEq(back.text, after.text, 'the same text as before the restart');
      assertEq((await transcript(s, id, 1)).body.text, '', 'since=1 reads nothing after the restart');
      assertEq((await exec(s, id, 'x')).status, 404, 'still nothing can be typed');

      // Reopened: the id is no session any more (the new tab has a new id).
      const reopened = await (await request(s, 'POST', `/past-sessions/${other.id}/reopen`)).json();
      assert(reopened.id && reopened.id !== other.id, 'reopen gives a new id');
      assertEq((await transcript(s, other.id)).status, 404, 'the reopened id');
      const fresh = await transcriptWhen(s, reopened.id, (b) => b.text.includes('live-42'), 'the reopened tab has no history');
      assertEq(fresh.alive, true, 'the reopened tab is alive');
      // Deleted for good: 404, like an id that never existed.
      assertEq((await request(s, 'DELETE', `/past-sessions/${id}`)).status, 200, 'delete');
      assertEq((await transcript(s, id)).status, 404, 'the deleted past session');
      assertEq((await transcript(s, 'deadbeef')).status, 404, 'an unknown id');
      assertEq((await request(s, 'GET', '/api/transcript')).status, 404, 'no session parameter');
      assertEq((await request(s, 'GET', '/api/transcript?session=')).status, 404, 'an empty session parameter');
      return 'closed tab, restart (seq 1), reopen and delete all read as specified';
    },
  },
];

// --- F03-F05: POST /perf -------------------------------------------------------

function perfLines(file) {
  let text = '';
  try { text = fs.readFileSync(file, 'utf8'); } catch (_) { return null; }
  return text.split('\n').filter((l) => l !== '');
}

// Where each server writes perf.log: the Node server into its working
// directory; the Rust server into the config directory (BT-006 FR-15).
const perfLog = (s) => path.join(s.kind === 'rust' ? s.dir : s.cwd, 'perf.log');
const otherPerfLog = (s) => path.join(s.kind === 'rust' ? s.cwd : s.dir, 'perf.log');

const post = (s, p, body, opts = {}) => request(s, 'POST', p, { body, ...opts });

const PERF_CHECKS = [
  {
    id: 'F03', title: 'POST /perf: token, 64 KiB limit, a JSON object only; one stamped line per accepted snapshot — in the config directory (Rust, BT-006 FR-15) / the working directory (Node)',
    async run({ s }) {
      const before = (await (await request(s, 'GET', '/sessions')).json()).length;
      assertEq((await post(s, '/perf', { kind: 'bt-perf' }, { auth: 'none' })).status, 401, 'without the token');
      assertEq((await post(s, '/perf', { kind: 'bt-perf' }, { auth: 'Bearer wrong' })).status, 401, 'with a wrong token');
      assertEq((await post(s, '/perf', 'x'.repeat(70 * 1024))).status, 413, 'a body over 64 KiB');
      for (const bad of ['[1,2,3]', '42', 'null', '"text"', '{not json', '{"a":1}{"b":2}']) {
        assertEq((await post(s, '/perf', bad)).status, 400, `body ${bad}`);
      }
      assertEq(perfLines(perfLog(s)), null, 'nothing was written for the refused posts');

      // The page's way: the token in the query string.
      const first = await post(s, '/perf', { kind: 'bt-perf', renders: { count: 3 }, feeds: { bytes: 42 } }, { auth: 'query' });
      assertEq([first.status, first.headers.get('content-type'), await first.text()], [200, 'application/json', '{"ok":true}'], 'accepted');
      assertEq((await post(s, '/perf', { z: 1, a: '日本語 テスト', server_ts: 'mine', note: 'two\nlines' })).status, 200, 'a second snapshot');
      // A refused post after accepted ones appends nothing either.
      assertEq((await post(s, '/perf', '{not json')).status, 400, 'bad JSON again');
      assertEq((await request(s, 'GET', '/perf')).status, 404, 'GET /perf');
      assertEq((await request(s, 'DELETE', '/perf')).status, 404, 'DELETE /perf');

      const lines = perfLines(perfLog(s));
      assert(lines, `no perf.log at ${perfLog(s)}`);
      assertEq(lines.length, 2, 'lines in perf.log');
      assertEq(perfLines(otherPerfLog(s)), null,
        s.kind === 'rust' ? 'nothing is written into the working directory' : 'nothing is written into the config directory');
      const one = JSON.parse(lines[0]);
      assertEq(Object.keys(one), ['server_ts', 'kind', 'renders', 'feeds'], 'the stamp first, then the body in its order');
      assert(RFC3339.test(one.server_ts), `server_ts is a local RFC 3339 time: ${one.server_ts}`);
      assertEq([one.kind, one.renders.count, one.feeds.bytes], ['bt-perf', 3, 42], 'the body is kept');
      const two = JSON.parse(lines[1]);
      assertEq(Object.keys(two), ['server_ts', 'z', 'a', 'note'], 'the stamp keeps its place');
      assertEq([two.server_ts, two.z, two.a, two.note], ['mine', 1, '日本語 テスト', 'two\nlines'], 'values, Japanese and a line break included');
      assert(fs.readFileSync(perfLog(s), 'utf8').endsWith('\n'), 'every line ends with a line feed');
      assertEq((await (await request(s, 'GET', '/sessions')).json()).length, before, 'no session was started for any of it');
      return `2 lines in ${s.kind === 'rust' ? 'the config directory' : 'the working directory'}`;
    },
  },
  {
    id: 'F04', title: 'POST /perf: an unwritable perf.log is 500, the checks before the write are unchanged, the server goes on, and it recovers',
    async run({ s }) {
      const file = perfLog(s);
      const aside = `${file}.aside`;
      fs.renameSync(file, aside);
      fs.mkdirSync(file); // a directory in the file's place: appends fail
      try {
        assertEq((await post(s, '/perf', { kind: 'bt-perf' })).status, 500, 'the write fails');
        assertEq((await post(s, '/perf', { kind: 'bt-perf' }, { auth: 'none' })).status, 401, 'the token is still checked first');
        assertEq((await post(s, '/perf', '[]')).status, 400, 'the body is still checked first');
        assertEq((await request(s, 'GET', '/version')).status, 200, 'the server still answers');
      } finally {
        fs.rmdirSync(file);
        fs.renameSync(aside, file);
      }
      assertEq((await post(s, '/perf', { kind: 'bt-perf', back: true })).status, 200, 'writable again');
      const lines = perfLines(file);
      assertEq([lines.length, JSON.parse(lines[2]).back], [3, true], 'the line after the recovery');
    },
  },
  {
    id: 'F05', title: 'E2E: the page posts its snapshots only with ?perf=1 — every 5 s, and a final one when the page goes away',
    async run({ s, browser }) {
      const file = perfLog(s);
      const start = perfLines(file).length;
      // Without ?perf=1 the page measures nothing.
      const plain = await browser.newContext({ viewport: { width: 1000, height: 700 } });
      const quiet = await plain.newPage();
      await quiet.goto(`${s.base}/?token=${s.token}`);
      await ui.attached(quiet, null, null);
      await sleep(7000);
      assertEq(perfLines(file).length, start, 'snapshots posted by a page without ?perf=1');
      await plain.close();

      const context = await browser.newContext({ viewport: { width: 1000, height: 700 } });
      const page = await context.newPage();
      const errors = [];
      page.on('pageerror', (e) => errors.push(String(e.message)));
      await page.goto(`${s.base}/?perf=1&token=${s.token}`);
      await ui.attached(page, null, null);
      await ui.runInTab(page, "echo ('pe'+'rf-'+(6*7))", 'perf-42');
      const got = await pollFor(() => perfLines(file), (l) => l.length > start, 15000);
      assert(got.ok, 'no snapshot arrived within 15 s of opening /?perf=1');
      const snap = JSON.parse(got.value[start]);
      assertEq(Object.keys(snap)[0], 'server_ts', 'the stamp comes first');
      const size = await page.evaluate(() => ({ cols: term.cols, rows: term.rows }));
      assertEq([snap.kind, snap.final, snap.cols, snap.rows], ['bt-perf', false, size.cols, size.rows], 'kind / final / the terminal size');
      for (const key of ['clientTs', 'windowMs', 'frames', 'longtasks', 'renders', 'feeds']) {
        assert(key in snap, `the snapshot has ${key}`);
      }
      assert(snap.frames.count > 0, 'frames were counted');
      // Leaving the page sends the last window (sendBeacon).
      const seen = perfLines(file).length;
      await page.goto('about:blank');
      const last = await pollFor(() => perfLines(file), (l) => l.slice(seen).some((x) => JSON.parse(x).final === true), 10000);
      assert(last.ok, 'no final snapshot after the page went away');
      assertEq(errors, [], 'page errors');
      await context.close();
      return `${perfLines(file).length - start} snapshots from the page, the last one final`;
    },
  },
];

// --- F06-F08: the idle timeout -------------------------------------------------

// 0.05 minutes = 3 s; the sweep then runs every 1.5 s.
const IDLE_CONFIG = ['idle_timeout_minutes = 0.05'];
const IDLE_MS = 3000;

const IDLE_CHECKS = [
  {
    id: 'F06', title: 'idle timeout: a session with no input and no output is closed — note, audit line, sockets closed; kept as a past session (Rust, BT-003 FR-34) / discarded (Node)',
    async run({ s }) {
      assert(outputHas(s, 'session idle timeout: 0.05 minute(s)'), `the timeout is announced at start: ${s.output()}`);
      const c = await wsOpen(s, {});
      await c.waitFor((x) => x.hello());
      const id = c.hello().id;
      await run(c, "echo ('id'+'le-'+(6*7))", 'idle-42');
      await c.idle(800);
      const quietFrom = c.lastFrameAt;
      assert(await c.waitFor((x) => x.closed, 15000), 'the socket was never closed');
      const waited = Date.now() - quietFrom;
      assert(waited >= IDLE_MS - 200, `closed after only ${waited} ms of quiet (timeout ${IDLE_MS} ms)`);
      const binary = c.frames.filter((f) => f.kind === 'binary');
      assertEq(binary[binary.length - 1].data.toString('utf8'), IDLE_NOTE, 'the last output is the note, on its own');
      assertEq((await (await request(s, 'GET', '/sessions')).json()).map((x) => x.id), [], '/sessions');
      assert(outputHas(s, `closing idle session shell-1 (${id})`), 'the console names the session it closed');
      const audit = await pollFor(() => readAudit(s.dir), (l) => l.some((x) => x.text === 'session closed: idle timeout'), 5000);
      assert(audit.ok, 'no audit line');
      const line = audit.value.find((x) => x.text === 'session closed: idle timeout');
      assertEq([line.session, line.via, AUDIT_LINE.test(line.raw)], ['shell-1', 'server', true], 'the audit line');
      const last = c.frames[c.frames.length - 1];
      if (s.kind === 'node') {
        assertEq(last.kind, 'binary', 'the note is the last message');
        const gone = await wsOpen(s, { session: id });
        await gone.waitFor((x) => x.closed, 5000);
        assertEq(JSON.parse(gone.frames[0].data).code, 'no_such_session', 'attaching again');
        const saved = await pollFor(() => readStore(s.dir), (st) => st.sessions.length === 0, 5000);
        assert(saved.ok, 'the session is still in the store');
        return `closed after ${waited} ms of quiet; discarded (Node)`;
      }
      // Rust: the tab is closed, not discarded. The page is told why.
      assertEq([last.kind, last.data], ['text', '{"type":"closed","reason":"idle"}'], 'the last message says why the socket closes');
      const past = (await (await request(s, 'GET', '/past-sessions')).json()).sessions;
      assertEq(past.map((x) => [x.id, x.name]), [[id, 'shell-1']], 'kept as a past session');
      const saved = await pollFor(() => readStore(s.dir),
        (st) => st.sessions.length === 0 && (st.store.past_sessions || []).length === 1, 5000);
      assert(saved.ok, 'the store does not hold it as a past session');
      const kept = Buffer.from(saved.value.store.past_sessions[0].scrollback, 'base64').toString('utf8');
      assert(kept.endsWith(IDLE_NOTE) && kept.includes('idle-42'), 'the kept history ends with the note');
      assert(!kept.includes('[process exited]'), 'no exit note on top: the shell was ended, it did not exit');
      // It can be reopened, and the reopened tab idles out again in turn.
      const again = await (await request(s, 'POST', `/past-sessions/${id}/reopen`)).json();
      const c2 = await wsOpen(s, { session: again.id });
      assert(await c2.waitFor((x) => x.output().includes('idle-42')), 'the reopened tab shows the history');
      assert(await c2.waitFor((x) => x.closed, 15000), 'the reopened tab never idled out');
      assertEq((await (await request(s, 'GET', '/past-sessions')).json()).sessions.map((x) => x.id), [again.id], 'the past sessions');
      assertEq((await request(s, 'DELETE', `/past-sessions/${again.id}`)).status, 200, 'clean up');
      return `closed after ${waited} ms of quiet; past session, reopened and closed again`;
    },
  },
  {
    id: 'F07', title: 'idle timeout: a session that keeps printing is not idle; it is closed only after it falls silent; two sessions idle out independently',
    async run({ s }) {
      const busy = await wsOpen(s, { name: 'busy' });
      const still = await wsOpen(s, { name: 'still' });
      await busy.waitFor((x) => x.hello());
      await still.waitFor((x) => x.hello());
      const started = Date.now();
      // Nine ticks, one a second: three timeouts long.
      busy.input("1..9 | % { echo ('ti'+'ck'+$_); Start-Sleep -Milliseconds 1000 }\r");
      assert(await still.waitFor((x) => x.closed, 15000), 'the silent session was never closed');
      assertEq(busy.closed, false, 'the printing session is still open when the silent one closes');
      assert(await busy.waitFor((x) => x.plain().includes('tick9'), 20000), `the loop did not finish: ${JSON.stringify(busy.plain().slice(-120))}`);
      const ran = Date.now() - started;
      assert(ran >= 8000, `the loop ran ${ran} ms`);
      assertEq(busy.closed, false, 'still open at the last tick, three timeouts in');
      assert(await busy.waitFor((x) => x.closed, 15000), 'it was never closed after falling silent');
      assert(busy.output().includes('[session closed: idle timeout]'), 'it got the note');
      assertEq((await (await request(s, 'GET', '/sessions')).json()).length, 0, 'no session is left');
      if (s.kind === 'rust') {
        const past = (await (await request(s, 'GET', '/past-sessions')).json()).sessions;
        assertEq(past.map((x) => x.name).sort(), ['busy', 'still'], 'both are past sessions');
        for (const p of past) await request(s, 'DELETE', `/past-sessions/${p.id}`);
      }
      return `the printing session lived ${ran} ms, then idled out`;
    },
  },
  {
    id: 'F08', title: 'E2E idle timeout: the page\'s tabs close one by one; with none left it shows "no session" and starts no shell on its own (Rust). Node: the session is replaced by a fresh one',
    async run({ s, browser }) {
      const context = await browser.newContext({ viewport: { width: 1000, height: 700 } });
      const page = await context.newPage();
      const errors = [];
      page.on('pageerror', (e) => errors.push(String(e.message)));
      try {
        await page.goto(`${s.base}/?token=${s.token}`);
        const first = await ui.attached(page, null, null);
        if (s.kind === 'node') {
          // The reference discards the session; the page's recovery path
          // then opens a fresh one. Only that much is asserted there.
          const deadline = Date.now() + 20000;
          let listed = true;
          while (listed && Date.now() < deadline) {
            listed = (await ui.openSessions(s)).some((x) => x.id === first);
            if (listed) await sleep(300);
          }
          assert(!listed, 'the idle session is still listed');
          return 'Node: the idle session was discarded';
        }
        await ui.runInTab(page, "echo ('fi'+'rst')", 'first');
        await page.click('#new');
        const second = await ui.attached(page, null, first);
        await ui.waitTabs(page, (t) => t.length === 2);
        // Nobody touches the page: both idle out, the tabs go.
        await ui.waitTabs(page, (t) => t.length === 0, 25000);
        await page.waitForFunction(() => sessionId === null && ws === null, null, { timeout: 5000 });
        assert(await ui.waitRows(page, (r) => r.some((l) => l.startsWith('No open session.')), 5000),
          'the screen says there is no open session');
        await sleep(6000); // past the list poll and the reconnect delays
        assertEq(await ui.openSessions(s), [], 'no shell was started on its own');
        const past = await ui.pastSessions(s);
        assertEq(past.map((x) => x.id).sort(), [first, second].sort(), 'both sessions are past sessions');
        // The dialog offers them; the first one still shows what was typed.
        await page.click('#past');
        const dlg = await ui.waitPastDialog(page, (d) => d.open && d.rows.length === 2);
        assertEq(dlg.rows.map((r) => r.id).sort(), [first, second].sort(), 'the dialog');
        await page.click(`#pastlist .prow[data-id="${first}"] button`);
        const reopened = await ui.attached(page, null, null);
        const deadline = Date.now() + 15000;
        let lines = [];
        while (Date.now() < deadline && !(lines = await ui.allLines(page)).includes('first')) await sleep(200);
        assert(lines.includes('first'), 'the reopened tab shows its history');
        assert(lines.some((l) => l === '[session closed: idle timeout]'), 'the history says why the session ended');
        assertEq(errors, [], 'page errors');
        return `two tabs idled out, no session; ${first} reopened as ${reopened}`;
      } finally {
        await context.close();
      }
    },
  },
];

// Run the feature checks against `kind`.
async function runFeatures(kind, log = console.log) {
  const results = [];
  const browser = await ui.launchBrowser();
  const group = async (checks, opts, extra = {}) => {
    const ctx = { s: await startServer(kind, opts), browser, ...extra };
    try {
      results.push(...await runChecks(checks, ctx, log));
    } finally {
      await stopServer(ctx.s);
    }
  };
  try {
    await group(TRANSCRIPT_CHECKS, { api: true });
    // A working directory that is not the config directory: where
    // perf.log lands is then visible.
    const cwd = fs.mkdtempSync(path.join(os.tmpdir(), 'bt-conf-cwd-'));
    try {
      await group(PERF_CHECKS, { cwd });
    } finally {
      // The server's handle on its working directory goes a moment after it.
      for (let i = 0; i < 20; i++) {
        try { fs.rmSync(cwd, { recursive: true, force: true }); break; } catch (_) { await sleep(250); }
      }
    }
    await group(IDLE_CHECKS, { api: true, config: IDLE_CONFIG });
  } finally {
    await browser.close().catch(() => {});
  }
  return results;
}

module.exports = { runFeatures, EXIT_NOTE, IDLE_NOTE, STOPPED_NOTE, RESTORE_TEXT, transcript, exec, transcriptWhen, restart };

if (require.main === module) {
  const kind = process.argv[2] || 'rust';
  runFeatures(kind).then((results) => {
    const bad = results.filter((r) => r.verdict !== r.expect);
    console.log(`${kind}: ${results.length - bad.length}/${results.length} as expected`);
    process.exit(bad.length ? 1 : 0);
  }).catch((e) => { console.error(e); process.exit(2); });
}

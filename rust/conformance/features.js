// Feature checks: what the existing Node suites verified beyond the wire
// protocol and the store (BT-008 FR-10/FR-11), and what the Rust server
// adds — each against whichever server `kind` names, the regular path, the
// irregular ones, and through the real page where a page is involved.
//
//   F01-F02  the agent API reads a past session's transcript (Issue #82)
//   F03-F05  POST /perf and perf.log (BT-006 FR-15)
//   F06      the idle timeout is not part of 0.5.0 (idle_timeout_minutes is read past)
//   F09-F13  config keys end to end, small wire cases, a missing shell
//   F14-F17  the process: a refused start, Ctrl+C, Ctrl+C during a restore
//   F19      leftover backlog files of a killed server (BT-006 FR-25)
//   R01-R08  delivery that goes on across a broken connection (BT-006 FR-26; resume.js)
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
  REPO, sleep, startServer, stopServer, interruptServer, armInterrupt, request, wsOpen, readStore, readAudit, pollFor, backlogBytes,
  assert, assertEq, runChecks, CheckError, KnownIssue,
} = require('./lib');
const { run, AUDIT_LINE } = require('./protocol');
const ui = require('./ui');
const { RESUME_CHECKS, RESUME_OPTS } = require('./resume');

const EXIT_NOTE = '\r\n\x1b[33m[process exited]\x1b[0m\r\n';
const IDLE_NOTE = '\r\n\x1b[33m[session closed: idle timeout]\x1b[0m\r\n';
const STOPPED_NOTE = '\r\n\x1b[33m[session closed: server stopped]\x1b[0m\r\n';
const RFC3339 = /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}[+-]\d\d:\d\d$/;
const TRANSCRIPT_KEYS = ['session', 'name', 'seq', 'alive', 'text'];
const RESTORE_TEXT = '--- session restored after restart';
// A shell that does not exist (forward slashes: also a valid TOML literal).
const MISSING_SHELL = process.platform === 'win32' ? 'C:/nonexistent/bt-shell.exe' : '/nonexistent/bt-shell';

const json = async (res) => (res.status === 200 ? res.json() : (await res.arrayBuffer(), null));

async function transcript(s, id, since, signal) {
  const res = await request(s, 'GET', `/api/transcript?session=${id}${since === undefined ? '' : `&since=${since}`}`, signal ? { signal } : {});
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
    // The time limit covers the request and its body too: an answer that
    // stops halfway is a failed check, not a hang.
    try {
      last = await transcript(s, id, undefined, AbortSignal.timeout(Math.max(1000, deadline - Date.now())));
    } catch (e) {
      throw new CheckError(`${what}: /api/transcript did not answer in time (${e && e.message}); last answer ${JSON.stringify(last).slice(0, 400)}`);
    }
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
      // The newest seq the session was seen to have while it was alive: an
      // agent may hold that one instead of the one `exit` was accepted with.
      let newestAlive = held;
      const after = await transcriptWhen(s, id, (b) => {
        if (b.alive) newestAlive = Math.max(newestAlive, b.seq);
        return b.alive === false && b.text.includes(note);
      }, 'the transcript never showed the exit');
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
      assert(after.seq > newestAlive, `the kept history is numbered above everything the session had (seq ${after.seq} > ${newestAlive}, the newest seen alive; the agent held ${held})`);
      // An agent that holds the newest live seq still reads the end.
      const fromNewest = (await transcript(s, id, newestAlive)).body;
      assert(fromNewest.text.includes('[process exited]'), `since=${newestAlive} (the newest seq seen alive) reads the kept history: ${JSON.stringify(fromNewest.text.slice(-80))}`);
      assertEq(fromNewest.seq, after.seq, 'and is told the same seq');
      // Still the token, and still nothing for the wrong id.
      assertEq((await request(s, 'GET', `/api/transcript?session=${id}`, { auth: 'none' })).status, 401, 'without the token');
      // (An id of digits only has no other spelling; ids are hex.)
      const shouted = id.toUpperCase() !== id ? id.toUpperCase() : `${id.slice(0, -1)}${id.endsWith('0') ? '1' : '0'}`;
      assertEq((await transcript(s, shouted)).status, 404, 'ids are exact');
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
      // Periodic: a second window follows the first while the page stays open.
      const periodic = () => perfLines(file).slice(start).map((x) => JSON.parse(x)).filter((x) => x.final === false);
      const twice = await pollFor(periodic, (l) => l.length >= 2, 15000);
      assert(twice.ok, `only ${twice.value.length} periodic snapshot(s) within 15 s more: the page does not go on posting`);
      const gap = Date.parse(twice.value[1].clientTs) - Date.parse(twice.value[0].clientTs);
      assert(gap >= 3000 && gap <= 12000, `the two snapshots are one window apart (${gap} ms)`);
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

// --- F06: the idle timeout is not part of 0.5.0 --------------------------------

// Owner's decision of 2026-12-05 (BT-003 FR-34, BT-006 FR-24): the Rust
// server has no idle timeout. The key may be in a config file the Node
// server wrote; it is read past. 0.05 minutes = 3 s for the reference.
const IDLE_CONFIG = ['idle_timeout_minutes = 0.05'];
const IDLE_MS = 3000;

const IDLE_CHECKS = [
  {
    id: 'F06', title: 'idle_timeout_minutes is set: the Rust server has no idle timeout (not in 0.5.0, BT-003 FR-34) — a silent session, on the wire and in the page, stays open, nothing is announced, noted or logged. Node (reference): closes it',
    async run({ s, browser }) {
      const c = await wsOpen(s, {});
      await c.waitFor((x) => x.hello());
      const id = c.hello().id;
      await run(c, "echo ('id'+'le-'+(6*7))", 'idle-42');
      await c.idle(800);
      const quietFrom = c.lastFrameAt;
      if (s.kind === 'node') {
        assert(outputHas(s, 'session idle timeout: 0.05 minute(s)'), `the timeout is announced at start: ${s.output()}`);
        assert(await c.waitFor((x) => x.closed, 15000), 'the reference never closed the silent session');
        const waited = Date.now() - quietFrom;
        assert(waited >= IDLE_MS - 200, `closed after only ${waited} ms of quiet (timeout ${IDLE_MS} ms)`);
        assert(c.output().endsWith(IDLE_NOTE), 'the last output is the note');
        assertEq((await (await request(s, 'GET', '/sessions')).json()).map((x) => x.id), [], '/sessions');
        return `Node: closed and discarded after ${waited} ms of quiet`;
      }
      // The page, on a session of its own, left alone just the same.
      const context = await browser.newContext({ viewport: { width: 1000, height: 700 } });
      const page = await context.newPage();
      const errors = [];
      page.on('pageerror', (e) => errors.push(String(e.message)));
      try {
        await page.goto(`${s.base}/?token=${s.token}`);
        const own = await ui.attached(page, null, null);
        await ui.runInTab(page, "echo ('pa'+'ge-'+(6*7))", 'page-42');
        // Four timeouts long, well past the reference's sweep.
        await sleep(4 * IDLE_MS);
        assertEq(c.closed, false, 'the silent session\'s socket is still open');
        assert(Date.now() - quietFrom >= 4 * IDLE_MS, 'the session was silent for four timeouts');
        assert(!c.output().includes('idle timeout'), 'no note was sent');
        assertEq(c.frames.filter((f) => f.kind === 'text' && /"closed"/.test(f.data)).length, 0, 'no closed message');
        assertEq((await (await request(s, 'GET', '/sessions')).json()).map((x) => [x.id, x.alive]).sort(),
          [[id, true], [own, true]].sort(), 'both sessions are still listed, alive');
        assertEq((await (await request(s, 'GET', '/past-sessions')).json()).sessions, [], 'nothing became a past session');
        assert(!/idle/i.test(s.output()), `the console says nothing about an idle timeout: ${s.output()}`);
        assertEq(readAudit(s.dir).filter((x) => /idle/.test(x.text)), [], 'no audit line');
        // Both still take input: the shells are the ones that were started.
        await run(c, "echo ('st'+'ill-'+(7*6))", 'still-42');
        assertEq(await page.evaluate(() => sessionId), own, 'the page is still on its session');
        await ui.waitTabs(page, (t) => t.length === 2);
        await ui.runInTab(page, "echo ('pa'+'ge-still')", 'page-still');
        const lines = await ui.allLines(page);
        assert(lines.includes('page-42') && !lines.some((l) => l.includes('idle timeout')), 'the page shows its history and no note');
        assertEq(errors, [], 'page errors');
        assertEq((await request(s, 'DELETE', `/sessions/${own}`)).status, 200, 'clean up');
        return `Rust: two silent sessions (wire, page) stayed open for ${Date.now() - quietFrom} ms with idle_timeout_minutes = 0.05`;
      } finally {
        await context.close();
      }
    },
  },
];

// --- F09-F13: config keys end to end, small wire cases, a missing shell --------

const KEYS_CONFIG = ['machine_label = "test-box"', 'audit_log = "custom-audit.log"', 'scrollback_bytes = 300'];

const CONFIG_CHECKS = [
  {
    id: 'F09', title: 'config end to end: machine_label is the hello\'s machine; audit_log (relative) is where the audit lines go; scrollback_bytes caps the replay and (x4) the transcript',
    async run({ s }) {
      const c = await wsOpen(s, {});
      await c.waitFor((x) => x.hello());
      assertEq(c.hello().machine, 'test-box', 'hello.machine');
      const id = c.hello().id;
      assertEq((await exec(s, id, "echo ('custom-'+'audit-line')")).status, 200, 'exec');
      const custom = path.join(s.dir, 'custom-audit.log');
      const logged = await pollFor(() => { try { return fs.readFileSync(custom, 'utf8'); } catch (_) { return null; } },
        (t) => t.includes("via=api\techo ('custom-'+'audit-line')"), 5000);
      assert(logged.ok, `the API command is not in ${custom}`);
      assert(!fs.existsSync(path.join(s.dir, 'audit.log')), 'nothing goes to the default audit.log');

      // 40 lines, far more than 300 bytes: the live client sees them all,
      // a later attach gets a replay within the cap.
      await run(c, "1..40 | % { echo ('line-'+$_+'-abcdefghij') }; echo ('do'+'ne-40')", 'done-40');
      await c.idle(800);
      assert(c.bytes().length > 300, 'the live client received more than the cap');
      const late = await wsOpen(s, { session: id });
      await late.waitFor((x) => x.frames.length >= 2);
      await sleep(500);
      const replay = late.frames.find((f) => f.kind === 'binary');
      assert(replay && replay.data.length > 0 && replay.data.length <= 300, `the replay is ${replay ? replay.data.length : 'missing'} bytes (cap 300)`);
      assert(replay.data.toString('utf8').includes('done-40'), 'the replay is the tail of the output');
      late.close();

      // The transcript keeps about four times the cap: old entries go.
      assertEq((await exec(s, id, "1..60 | % { echo ('row-{0:d2}-aaaaaaaaaaaaaaaaaaaa' -f $_); Start-Sleep -Milliseconds 60 }; echo ('ro'+'ws-done')")).status, 200, 'exec');
      const body = await transcriptWhen(s, id, (b) => b.text.includes('rows-done'), 'the rows never finished', 40000);
      const settled = await transcriptWhen(s, id, (b) => b.seq >= body.seq, 'transcript');
      assert(settled.text.length <= 1200 + 400, `the transcript holds ${settled.text.length} chars (limit 4 x 300 plus the newest entry)`);
      assert(!settled.text.includes('row-01-') && !settled.text.includes('line-1-'), 'the oldest output is gone from the transcript');
      assert(settled.seq >= 20, `entries are still numbered from the start (seq ${settled.seq})`);
      c.close();
      return `replay ${replay.data.length} bytes; transcript ${settled.text.length} chars at seq ${settled.seq}`;
    },
  },
];

const NO_PERSIST_CHECKS = [
  {
    id: 'F10', title: 'persist_sessions = false: nothing is saved, nothing is restored, and a store already there is neither read nor changed',
    async run(ctx) {
      const file = path.join(ctx.s.dir, 'sessions.json');
      const planted = fs.readFileSync(file);
      assertEq(ctx.s.startup.firstList, [], 'the planted store was not restored');
      const c = await wsOpen(ctx.s, {});
      await run(c, "echo ('no'+'-save')", 'no-save');
      await request(ctx.s, 'PATCH', `/sessions/${c.hello().id}`, { body: { name: 'unsaved' } });
      await sleep(2500); // past the save delay
      assert(planted.equals(fs.readFileSync(file)), 'the store file changed while the server ran');
      assertEq(fs.readdirSync(ctx.s.dir).filter((n) => /^sessions\.json\./.test(n)), [], 'no .bak, no .tmp, no quarantine');
      // A graceful stop saves nothing either.
      const info = await interruptServer(ctx.s);
      assertEq(info && info.code, 0, 'exit code of the graceful stop');
      assert(planted.equals(fs.readFileSync(file)), 'the store file changed at shutdown');
      const { kind, dir, port } = ctx.s;
      ctx.s = await startServer(kind, { dir, port });
      assertEq(ctx.s.startup.firstList, [], 'nothing comes back at the next start');
      assert(planted.equals(fs.readFileSync(file)), 'the store file changed at the next start');
    },
  },
];

function buildVersion(kind) {
  if (kind === 'node') return JSON.parse(fs.readFileSync(path.join(REPO, 'package.json'), 'utf8')).version;
  return /^version\s*=\s*"([^"]+)"/m.exec(fs.readFileSync(path.join(REPO, 'rust', 'Cargo.toml'), 'utf8'))[1];
}

// A raw WebSocket handshake on `p`: the HTTP status the server answers.
function upgradeStatus(s, p) {
  return new Promise((resolve) => {
    const WebSocket = require('ws');
    const ws = new WebSocket(`ws://127.0.0.1:${s.port}${p}`);
    ws.on('open', () => { ws.close(); resolve(101); });
    ws.on('unexpected-response', (_req, res) => resolve(res.statusCode));
    ws.on('error', () => resolve(0));
  });
}

const WIRE_CHECKS = [
  {
    id: 'F11', title: 'small wire cases of the Node suites: wrong token on /, wrong methods, exec without a session, an upgrade on another path, an empty session=, name edge cases, DELETE by query token, /version is the build\'s version',
    async run({ s }) {
      assert(outputHas(s, 'agent API: enabled'), 'the console says the agent API is on');
      const wrong = await request(s, 'GET', '/', { auth: 'Bearer wrong' });
      assertEq(wrong.status, 401, 'GET / with a wrong token');
      assert((await wrong.text()).includes('name="token"'), 'the token form');
      assertEq((await request(s, 'POST', '/sessions', { body: {} })).status, 404, 'POST /sessions');
      assertEq((await request(s, 'PUT', '/')).status, 404, 'PUT /');
      assertEq((await request(s, 'POST', '/api/exec', { body: { command: 'true' } })).status, 404, 'exec without `session`');
      assertEq((await request(s, 'GET', '/sessions')).status, 200, 'the server is fine');
      const version = await (await request(s, 'GET', '/version')).json();
      assertEq(version.version, buildVersion(s.kind), '/version is the version this build was made from');

      const up = await upgradeStatus(s, `/nope?token=${s.token}`);
      assert(up !== 101, `an upgrade on /nope must not open (answered ${up})`);
      assertEq((await (await request(s, 'GET', '/sessions')).json()).length, 0, 'the refused upgrade created no session');

      // session= (empty) is a new session, like no parameter at all.
      const empty = await wsOpen(s, { session: '' });
      await empty.waitFor((x) => x.hello());
      assertEq([empty.hello().name, empty.hello().restored], ['shell-1', false], 'session= (empty) creates a session');
      const id = empty.hello().id;

      const patch = async (body) => {
        const res = await request(s, 'PATCH', `/sessions/${id}`, { body });
        return { status: res.status, body: await json(res) };
      };
      const long = await patch({ name: 'n'.repeat(200) });
      assertEq([long.status, long.body.user_name.length, long.body.name], [200, 64, 'shell-1'], 'a 200-character name is cut to 64; the label stays');
      const cleared = await patch({ name: '' });
      assertEq([cleared.status, cleared.body.user_name], [200, null], 'an empty name clears it');
      const blank = await patch({ name: ' \t ' });
      assertEq([blank.status, blank.body.user_name], [200, null], 'a blank name clears it');
      const wide = await patch({ name: '日本語のタブ' });
      assertEq([wide.status, wide.body.user_name], [200, '日本語のタブ'], 'a Japanese name');
      const list = await (await request(s, 'GET', '/sessions')).json();
      assertEq(list.map((x) => x.user_name), ['日本語のタブ'], 'the list shows the name');

      // DELETE authorised by the query token; the socket closes.
      assertEq((await request(s, 'DELETE', `/sessions/${id}`, { auth: 'query' })).status, 200, 'DELETE with ?token=');
      assert(await empty.waitFor((x) => x.closed, 5000), 'the socket of the deleted session closes');
      return `version ${version.version}`;
    },
  },
  {
    id: 'F12', title: 'a connection survives what is not a control message, an abrupt disconnect and a 20 000-character frame; the server stays responsive',
    async run({ s }) {
      const c = await wsOpen(s, {});
      await c.waitFor((x) => x.hello());
      await c.idle(1500);
      // Control frames that mean nothing are swallowed.
      for (const frame of ['{"type":"input","data":42}', '{"type":"input"}', '{"type":"mystery","data":"x"}',
        '{"type":"resize","rows":-5,"cols":0}', '{"type":"resize","rows":"abc","cols":null}', '{"type":"resize"}']) {
        c.ws.send(frame);
      }
      await sleep(500);
      await run(c, "echo ('ali'+'ve-'+(1+1))", 'alive-2');
      // 20 000 characters in one frame, and the frame is not thrown away:
      // the command at its end runs (what precedes it is one long string
      // the shell evaluates and discards).
      const marks = c.plain().split('big-frame-42').length;
      c.input(`$null = '${'x'.repeat(20000)}'; echo ('big-fr'+'ame-'+(6*7))\r`);
      assert(await c.waitFor((x) => x.plain().split('big-frame-42').length > marks, 60000),
        'the command at the end of the 20 000-character frame never ran');
      await run(c, "echo ('aft'+'er-big')", 'after-big', 60000);
      assertEq((await request(s, 'GET', '/version')).status, 200, '/version after the big frame');

      // A client that vanishes without a close handshake.
      const rude = await wsOpen(s, { session: c.hello().id });
      await rude.waitFor((x) => x.frames.length >= 2);
      rude.ws.terminate();
      await sleep(300);
      await run(c, "echo ('aft'+'er-rude')", 'after-rude');
      assertEq((await request(s, 'GET', '/version')).status, 200, '/version after the abrupt disconnect');

      // Half a handshake, then silence; and a request cut off mid-headers.
      const net = require('net');
      for (const head of [`GET /ws?token=${s.token} HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\n`, 'POST /api/exec HTTP/1.1\r\nContent-Length: 500\r\n\r\n{"sess']) {
        await new Promise((resolve) => {
          const sock = net.connect(s.port, '127.0.0.1', () => { sock.write(head); setTimeout(() => { sock.destroy(); resolve(); }, 300); });
          sock.on('error', resolve);
        });
      }
      assertEq((await request(s, 'GET', '/sessions')).status, 200, '/sessions after the broken requests');
      assertEq((await (await request(s, 'GET', '/sessions')).json()).length, 1, 'the broken requests created no session');
      c.close();
    },
  },
];

// Print an OSC 7 report for `url` from the session's shell, then `tag`.
const osc7 = (url, tag) => `Write-Host -NoNewline ([char]27+']7;${url}'+[char]7); echo ('${tag[0]}'+'${tag.slice(1)}')`;

const CWD_CHECKS = [
  {
    id: 'F18', title: 'a working-directory report from the shell (OSC 7) reaches every attached client as {"type":"cwd"} once, is listed, and shows on the page; a report that is not a local file URL is ignored',
    async run({ s, browser }) {
      const c = await wsOpen(s, {});
      await c.waitFor((x) => x.hello());
      const id = c.hello().id;
      const other = await wsOpen(s, { session: id });
      await c.idle(1500);
      const cwds = (x) => x.text().filter((t) => t.includes('"type":"cwd"'));
      await run(c, osc7('file://localhost/C:/Windows', 'osc-a'), 'osc-a');
      assert(await c.waitFor((x) => cwds(x).length === 1, 5000), `no cwd message: ${JSON.stringify(c.text())}`);
      assertEq(cwds(c), ['{"type":"cwd","cwd":"C:/Windows"}'], 'the message, exactly');
      assert(await other.waitFor((x) => cwds(x).length === 1, 5000), 'the second client was not told');
      assertEq(cwds(other), ['{"type":"cwd","cwd":"C:/Windows"}'], 'the message to the second client, exactly');
      assertEq((await (await request(s, 'GET', '/sessions')).json())[0].cwd, 'C:/Windows', 'the list');
      // The same directory again says nothing new.
      await run(c, osc7('file://localhost/C:/Windows', 'osc-b'), 'osc-b');
      // Not a local file URL, a malformed escape, no path: all ignored.
      await run(c, osc7('file://elsewhere/C:/Temp', 'osc-c'), 'osc-c');
      await run(c, osc7('http://localhost/C:/Temp', 'osc-d'), 'osc-d');
      await run(c, osc7('file:///C:/bad%zzescape', 'osc-e'), 'osc-e');
      await run(c, osc7('file://nohostslash', 'osc-f'), 'osc-f');
      await sleep(800);
      assertEq(cwds(c).length, 1, 'cwd messages after the repeated and the unusable reports');
      assertEq(cwds(other).length, 1, 'cwd messages to the second client after the repeated and the unusable reports');
      assertEq((await (await request(s, 'GET', '/sessions')).json())[0].cwd, 'C:/Windows', 'the list is unchanged');
      // A percent-encoded Japanese directory name, and a space.
      await run(c, osc7('file:///C:/%E6%97%A5%E6%9C%AC%E8%AA%9E/a%20b', 'osc-g'), 'osc-g');
      assert(await c.waitFor((x) => cwds(x).length === 2, 5000), 'no cwd message for the Japanese path');
      assertEq(cwds(c)[1], '{"type":"cwd","cwd":"C:/日本語/a b"}', 'decoded');
      assert(await other.waitFor((x) => cwds(x).length === 2, 5000), 'no cwd message for the Japanese path to the second client');
      assertEq(cwds(other), cwds(c), 'the second client got the same messages');
      // A client that attaches now learns it from the hello.
      const late = await wsOpen(s, { session: id });
      await late.waitFor((x) => x.hello());
      assertEq(late.hello().cwd, 'C:/日本語/a b', 'hello.cwd of a later attach');
      for (const x of [other, late]) x.close();

      // The page: the header's directory label follows.
      const context = await browser.newContext({ viewport: { width: 1000, height: 700 } });
      try {
        const page = await context.newPage();
        await page.goto(`${s.base}/?token=${s.token}&session=${id}`);
        await ui.attached(page, id);
        const label = () => page.evaluate(() => document.getElementById('cwd').title);
        assertEq(await label(), 'Current directory: C:/日本語/a b', 'the label after attaching');
        await run(c, osc7('file://localhost/C:/Windows/System32', 'osc-h'), 'osc-h');
        await page.waitForFunction(() => document.getElementById('cwd').title === 'Current directory: C:/Windows/System32', null, { timeout: 10000 });
      } finally {
        await context.close();
      }
      c.close();
    },
  },
];

const BAD_SHELL_CHECKS = [
  {
    id: 'F13', title: 'a shell that cannot be started: the server starts and stays up; a new session is refused with the reason (Rust: 500 / session_create_failed, the page shows it) — Node: a session without a shell',
    async run({ s, browser }) {
      assertEq((await request(s, 'GET', '/version')).status, 200, 'the server serves');
      const res = await request(s, 'POST', '/api/sessions', { body: { name: 'x' } });
      if (s.kind === 'node' && res.status === 200 && process.platform !== 'win32') {
        // Where its PTY library forks first (POSIX), the reference creates
        // the session and finds out afterwards. On Windows it refuses at
        // once, as the Rust server does everywhere.
        const made = await res.json();
        const deadline = Date.now() + 10000;
        let dead = false;
        while (!dead && Date.now() < deadline) {
          const list = await (await request(s, 'GET', '/api/sessions')).json();
          dead = list.some((x) => x.id === made.id && x.alive === false);
          if (!dead) await sleep(200);
        }
        assert(dead, 'the session never showed as not alive');
        assertEq((await exec(s, made.id, 'x')).status, 410, 'exec into it');
        return 'Node: a session without a shell (alive false, exec 410)';
      }
      assertEq(res.status, 500, 'POST /api/sessions');
      const reason = (await res.json()).error;
      assert(/^spawn shell failed: /.test(reason), `the reason: ${reason}`);
      const c = await wsOpen(s, {});
      assert(await c.waitFor((x) => x.closed, 5000), 'the socket of a session that could not be created was left open');
      const err = JSON.parse(c.frames[0].data);
      assertEq([c.frames.length, err.type, err.code], [1, 'error', 'session_create_failed'], 'the WebSocket answer');
      assert(/^spawn shell failed: /.test(err.message), `the message: ${err.message}`);
      assertEq(await (await request(s, 'GET', '/sessions')).json(), [], 'no session was created');
      assertEq(readStore(s.dir), null, 'and none was saved');

      // The page says what went wrong and does not hammer the server.
      const context = await browser.newContext({ viewport: { width: 1000, height: 700 } });
      try {
        const page = await context.newPage();
        const errors = [];
        page.on('pageerror', (e) => errors.push(String(e.message)));
        let sockets = 0;
        page.on('websocket', () => { sockets += 1; });
        await page.goto(`${s.base}/?token=${s.token}`);
        // Opening the page is not something to raise a red bar for (the
        // page's own rule); its automatic retries back off.
        await sleep(10000);
        // The first connection, and at least one retry of the page's own.
        assert(sockets >= 2 && sockets <= 8, `the page opened ${sockets} sockets in 10 s (it must retry by itself, with a backoff)`);
        const bar = () => page.evaluate(() => {
          const e = document.getElementById('errbar');
          return { shown: getComputedStyle(e).display !== 'none', text: e.textContent };
        });
        assertEq((await bar()).shown, false, 'no error bar for attempts the user did not make');
        // The user asks for a session: now the reason is shown.
        await page.click('#new');
        await page.waitForFunction(() => {
          const e = document.getElementById('errbar');
          return getComputedStyle(e).display !== 'none' && e.textContent.includes('spawn shell failed');
        }, null, { timeout: 15000 });
        assertEq(await ui.tabs(page), [], 'no tab appeared');
        assertEq(await (await request(s, 'GET', '/sessions')).json(), [], 'still no session');
        assertEq(errors, [], 'page errors');
      } finally {
        await context.close();
      }
      return `refused: ${reason}`;
    },
  },
];

// --- F14-F17: the process ------------------------------------------------------

// Wait for the process to end; its exit info, or null at the deadline.
const ended = (s, timeoutMs = 15000) => Promise.race([s.exited, sleep(timeoutMs).then(() => null)]);

function dirListing(dir) {
  return fs.readdirSync(dir).sort();
}

// The processes the server `s` started (Windows; [] elsewhere): what a
// server that ended must not leave behind.
//
// Windows keeps only the NUMBER of a process's parent, and numbers are
// reused: a process whose parent ended long ago (csrss.exe and
// winlogon.exe, started by a session manager that is gone) shows up as a
// child of whatever process gets that number next — this server, on an
// unlucky run. So a child also has to be younger than the server: created
// after the server was started (a second of slack for the clocks' steps).
function childrenOf(s) {
  if (process.platform !== 'win32') return [];
  const pid = s.child.pid;
  const r = spawnSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command',
    `$ErrorActionPreference = 'Stop'; Get-CimInstance Win32_Process -Filter "ParentProcessId=${pid}" | ForEach-Object { $_.Name + ':' + $_.ProcessId + '@' + ([DateTimeOffset]$_.CreationDate).ToUnixTimeMilliseconds() }; 'QUERY-OK'`],
  { encoding: 'utf8', windowsHide: true, timeout: 30000 });
  const lines = String(r.stdout || '').split(/\r?\n/).map((l) => l.trim()).filter(Boolean);
  // An empty answer counts only when the query itself ran to its end.
  if (r.error || r.status !== 0 || lines[lines.length - 1] !== 'QUERY-OK') {
    throw new CheckError(`the processes under pid ${pid} could not be listed (exit ${r.status}): ${r.error || r.stderr || r.stdout}`);
  }
  return ownChildren(lines.slice(0, -1), s.spawnedAt);
}

// Of `name:pid@created-ms` lines, those created since `spawnedAt`. A line
// without a readable time is kept: unknown is not "older".
function ownChildren(lines, spawnedAt) {
  return lines.filter((line) => {
    const created = Number((/@(\d+)$/.exec(line) || [])[1]);
    return !(created < spawnedAt - 1000);
  });
}

async function noChildren(s, what) {
  const pid = s.child.pid;
  const deadline = Date.now() + 10000;
  let left = [];
  for (;;) {
    left = childrenOf(s);
    if (left.length === 0) return;
    if (Date.now() >= deadline) throw new CheckError(`${what}: processes left behind by pid ${pid}: ${left.join(', ')}`);
    await sleep(500);
  }
}

// A store of `n` live sessions, each with a history of its own — of
// about `padBytes` more than its two lines when that is given (a store
// that takes a while to restore and to save).
function manyFixture(n, padBytes = 0) {
  const sessions = [];
  let pad = '';
  for (let k = 0; pad.length < padBytes; k++) pad += `filler-${k} ${'f'.repeat(60)}\r\n`;
  for (let i = 1; i <= n; i++) {
    sessions.push({
      id: `feed00${String(i).padStart(2, '0')}`,
      name: `shell-${i}`,
      user_name: i % 2 ? `tab ${i}` : null,
      cwd: null,
      created_at: '2026-12-01T09:00:00.000+09:00',
      alive: true,
      scrollback: Buffer.from(`PS> echo history-of-${i}\r\nhistory-of-${i}\r\n${pad}PS> `, 'utf8').toString('base64'),
    });
  }
  return JSON.stringify({ version: 1, sessions }, null, 2) + '\n';
}

const markersIn = (bytes) => bytes.toString('utf8').split(RESTORE_TEXT).length - 1;

const PROCESS_CHECKS = [
  {
    id: 'F14', title: 'a start that must be refused exits 1 with the reason and changes nothing: invalid TOML, an empty token, a port already taken',
    async run({ s }) {
      const kind = s.kind;
      const plant = (dir) => fs.writeFileSync(path.join(dir, 'sessions.json'), manyFixture(2));
      const cases = [
        ['invalid TOML', { rawConfig: 'this is = = not toml =\n' }, 'failed to load config'],
        ['an empty token', { rawConfig: 'port = 1\ntoken = ""\n' }, 'empty token'],
        ['a token of the wrong type', { rawConfig: `port = ${s.port}\ntoken = []\n` }, 'empty token'],
        ['the port already taken', { port: s.port }, 'failed to bind'],
      ];
      const notes = [];
      for (const [what, opts, message] of cases) {
        const refused = await startServer(kind, { wait: false, prepare: plant, ...opts });
        try {
          const info = await ended(refused);
          assert(info, `${what}: the process did not end:\n${refused.output()}`);
          assertEq(info.code, 1, `${what}: exit code`);
          assert(refused.output().includes(message), `${what}: the output names the reason (${message}): ${refused.output()}`);
          await noChildren(refused, what);
          if (kind === 'node' && message === 'failed to bind') {
            // The reference restores before it binds: by the time the
            // start is refused it has started shells and written the audit
            // line. The Rust server binds first (BT-003 FR-8) — asserted
            // below. Here only: the stored sessions are still there.
            const st = readStore(refused.dir);
            assertEq(st && st.sessions.map((r) => r.id), ['feed0001', 'feed0002'], `${what}: the stored sessions`);
            notes.push(`${what} (Node restores before binding)`);
            continue;
          }
          // Nothing was restored, moved or written: the store is as planted.
          assertEq(fs.readFileSync(path.join(refused.dir, 'sessions.json'), 'utf8'), manyFixture(2), `${what}: the store`);
          assertEq(dirListing(refused.dir), ['config.toml', 'jp.txt', 'sessions.json'], `${what}: the config directory`);
          notes.push(what);
        } finally {
          await stopServer(refused);
        }
      }
      // The server that holds the port never noticed.
      assertEq((await request(s, 'GET', '/sessions')).status, 200, 'the running server still answers');
      return notes.join('; ');
    },
  },
  {
    id: 'F15', title: 'Ctrl+C: the server exits 0; the clients get the note and are closed; the final snapshot holds what was printed a moment before; no shell is left; the tabs come back at the next start (not as past sessions)',
    async run(ctx) {
      const { s } = ctx;
      const c = await wsOpen(s, {});
      await c.waitFor((x) => x.hello());
      const id = c.hello().id;
      const other = await wsOpen(s, { name: 'second' });
      await other.waitFor((x) => x.hello());
      await request(s, 'PATCH', `/sessions/${id}`, { body: { name: 'kept-tab' } });
      // The shell's pid, to see it gone afterwards.
      const from = c.frames.length;
      c.input("echo ('pid='+$PID)\r");
      const pidLine = await c.waitFor((x) => /pid=(\d+)/.exec(require('./lib').stripAnsi(
        Buffer.concat(x.frames.slice(from).filter((f) => f.kind === 'binary').map((f) => f.data)).toString('utf8').replace(/pid='\+\$PID/g, ''))));
      assert(pidLine, 'the shell did not report its pid');
      const shellPid = Number(pidLine[1]);
      // Printed right before the stop: inside the save delay.
      await run(c, "echo ('last-'+'words-'+(40+2))", 'last-words-42');
      const info = await interruptServer(s);
      assert(info, `the server did not end on Ctrl+C:\n${s.output()}`);
      assertEq(info.code, 0, 'exit code');
      for (const [who, client] of [['the first client', c], ['the second client', other]]) {
        assert(await client.waitFor((x) => x.closed, 5000), `${who} was not closed`);
        const binary = client.frames.filter((f) => f.kind === 'binary');
        assertEq(binary[binary.length - 1].data.toString('utf8'), STOPPED_NOTE, `${who}: the last output is the note`);
      }
      const stopped = readAudit(s.dir).filter((l) => l.text === 'session closed: server stopped');
      // (The reference ends before its audit lines for the stop are
      // written; the Rust server lets the disk thread finish first.)
      if (s.kind === 'rust') {
        assertEq(stopped.map((l) => [l.session, l.via]), [['shell-1', 'server'], ['second', 'server']], 'the audit lines');
      }
      const st = readStore(s.dir);
      assert(st, 'the store is not readable after the stop');
      assertEq(st.sessions.map((r) => [r.id, r.user_name, r.alive]), [[id, 'kept-tab', true], [other.hello().id, null, true]], 'the final snapshot');
      assert(st.sessions[0].bytes.toString('utf8').includes('last-words-42'), 'the snapshot holds the last output');
      assert(!st.sessions[0].bytes.toString('utf8').includes('server stopped'), 'the note is not part of the saved history');
      assertEq(st.store.past_sessions === undefined || st.store.past_sessions.length === 0, true, 'no tab became a past session');
      assertEq(dirListing(s.dir).filter((n) => /\.tmp$|corrupt/.test(n)), [], 'no temporary or quarantined file');
      await noChildren(s, 'after Ctrl+C');
      let alive = true;
      for (let i = 0; i < 20 && alive; i++) {
        try { process.kill(shellPid, 0); await sleep(250); } catch (_) { alive = false; }
      }
      assert(!alive, `the session's shell (pid ${shellPid}) outlived the server`);

      // The next start: both tabs are back, each with a shell.
      const { kind, dir, port } = s;
      ctx.s = await startServer(kind, { dir, port });
      assertEq(ctx.s.startup.firstList.map((x) => [x.id, x.user_name, x.alive]),
        [[id, 'kept-tab', true], [other.hello().id, null, true]], 'the restored tabs');
      const back = await wsOpen(ctx.s, { session: id });
      await back.waitFor((x) => x.frames.length >= 3);
      assertEq(markersIn(back.frames[1].data), 1, 'the restore marker, once');
      assert(back.frames[1].data.toString('utf8').includes('last-words-42'), 'the history is back');
      await run(back, "echo ('ba'+'ck-'+(1+1))", 'back-2');
      back.close();
      return `exit 0; shell ${shellPid} gone; 2 tabs restored`;
    },
  },
  {
    id: 'F16', title: 'Ctrl+C in the middle of a restore (6 sessions), at three moments, and in bursts (during the restore and after it): exit 0, the store whole, every session still a tab, no shell left behind; the next start restores all six. (Rust: the Ctrl+C is seen to arrive while sessions still answer 503. Node restores before it listens: its earliest moment is the listening line)',
    async run({ s }) {
      const kind = s.kind;
      const ids = [1, 2, 3, 4, 5, 6].map((i) => `feed000${i}`);
      let dir;
      let port;
      let server = null;
      const notes = [];
      const known = [];
      try {
        // [delay after the listening line, how many Ctrl+C, the gap between them]
        // A stop is over within milliseconds, so "Ctrl+C again while the
        // server is stopping" is a burst: eight, 2 ms apart, of which the
        // server must have been there for two at least.
        const rounds = [[0, 1, 0], [40, 1, 0], [600, 1, 0], [0, 8, 2], [600, 8, 2]];
        const PLANNED_ROUNDS = rounds.length;
        let inside = 0;
        const late = [];
        for (const [n, [delay, presses, gapMs]] of rounds.entries()) {
          const round = `round ${n + 1} (+${delay} ms${presses > 1 ? `, a burst of ${presses}` : ''})`;
          // The helper waits, ready, before the server exists: the Ctrl+C
          // then lands within milliseconds of the moment chosen.
          const arm = armInterrupt({ count: presses, gapMs });
          let sent;
          let info;
          // When the restore was over, as a client sees it: the Rust server
          // answers 503 until then. Each probe is kept with the time it was sent.
          const probes = [];
          try {
            assert(await arm.armed, `${round}: the Ctrl+C helper did not get ready`);
            server = await startServer(kind, n === 0
              ? { wait: false, api: true, prepare: (d) => fs.writeFileSync(path.join(d, 'sessions.json'), manyFixture(6, 180 * 1024)) }
              : { wait: false, dir, port });
            ({ dir, port } = server);
            const deadline = Date.now() + 20000;
            while (!server.output().includes('listening') && !server.exitInfo() && Date.now() < deadline) await sleep(2);
            assert(server.output().includes('listening'), `${round}: the server did not start:\n${server.output()}`);
            let probing = true;
            const target = server;
            const prober = (async () => {
              while (probing && !target.exitInfo()) {
                const at = Date.now();
                try {
                  const res = await request(target, 'GET', '/sessions', { signal: AbortSignal.timeout(2000) });
                  await res.arrayBuffer();
                  probes.push({ at, status: res.status });
                } catch (_) { /* not accepting (yet, or any more) */ }
                await sleep(3);
              }
            })();
            await sleep(delay);
            if (delay >= 600) {
              // A round for AFTER the restore: wait until the sessions are
              // served, however long the restore takes on this machine.
              const served = await pollFor(() => probes.some((p) => p.status === 200), (ok) => ok, 30000);
              assert(served.ok, `${round}: the restore never finished: ${JSON.stringify(probes.slice(-5))}`);
            }
            sent = await arm.fire(server.child.pid);
            info = await Promise.race([server.exited, sleep(20000).then(() => null)]);
            probing = false;
            await prober;
          } finally {
            arm.cancel();
          }
          const pid = server.child.pid;
          assertEq(sent.status, 0, `${round}: the Ctrl+C helper's exit code (${sent.output.trim()})`);
          assertEq(sent.raised.length, presses, `${round}: Ctrl+C events raised`);
          assert(sent.raised[0].alive, `${round}: the server was gone before the Ctrl+C`);
          if (!info && kind === 'node' && process.platform === 'win32' && /conpty_console_list_agent[\s\S]*AttachConsole failed/.test(server.output())) {
            // A defect of the reference, seen by its own symptom: node-pty's
            // helper for killing a ConPTY shell fails while the shells of a
            // restore are still starting, and the server never exits. The
            // round is noted and the rest goes on from a hard kill.
            known.push(`+${delay} ms${presses > 1 ? ` x${presses}` : ''}`);
            await stopServer(server, { keep: true });
            await sleep(1500);
            continue;
          }
          if (info && info.code === 0xC0000005 && kind === 'node' && process.platform === 'win32') {
            // The same defect of the reference in its other form (seen once
            // in many runs): instead of hanging, the Node process dies of
            // an access violation inside node-pty while it ends the shells.
            known.push(`+${delay} ms${presses > 1 ? ` x${presses}` : ''} (crashed: 0xC0000005)`);
            await sleep(1500);
            continue;
          }
          assert(info, `${round}: the server did not end on Ctrl+C:\n${server.output()}`);
          assertEq(info.code, 0, `${round}: exit code`);
          // Two in a row means two the server was there for.
          const heard = sent.raised.filter((r) => r.alive).length;
          if (presses > 1) assert(heard >= 2, `${round}: the server had already ended before the second Ctrl+C (${sent.raised[1].at - sent.raised[0].at} ms after the first): the round did not test a repeated Ctrl+C`);
          // Where in the restore the Ctrl+C fell.
          const raisedAt = sent.raised[0].at;
          const before = probes.filter((p) => p.at <= raisedAt);
          const after = probes.filter((p) => p.at > raisedAt);
          let where;
          if (kind === 'node') {
            where = 'at the listening line';
          } else {
            const last = before[before.length - 1];
            const during = before.length > 0 && before.every((p) => p.status === 503) && raisedAt - last.at <= 250;
            // How long a restore takes is the machine's business: a
            // round at +0 ms may find it already over (seen on CI, 12 ms
            // late). What is required is below: one of them was inside.
            if (during) inside += 1;
            else if (delay === 0) late.push(`${round}: ${JSON.stringify(before.slice(-5).map((p) => [p.at - raisedAt, p.status]))}`);
            where = during
              ? `during the restore (503 ${raisedAt - last.at} ms before${after.some((p) => p.status === 503) ? ' and after' : ''} the Ctrl+C)`
              : 'after the restore';
          }
          const st = readStore(dir);
          assert(st, `${round}: the store is not readable`);
          assertEq(st.sessions.map((r) => [r.id, r.alive]), ids.map((id) => [id, true]), `${round}: every session is still an open tab, in order`);
          for (const [i, r] of st.sessions.entries()) {
            assert(r.bytes.toString('utf8').startsWith(`PS> echo history-of-${i + 1}\r\nhistory-of-${i + 1}\r\n`), `${round}: ${r.id} kept its history`);
          }
          assertEq((st.store.past_sessions || []).length, 0, `${round}: no tab became a past session`);
          assertEq(dirListing(dir).filter((x) => /\.tmp$|corrupt/.test(x)), [], `${round}: no temporary or quarantined file`);
          await noChildren(server, round);
          const marks = st.sessions.map((r) => markersIn(r.bytes));
          assert(marks.every((m) => m === marks[0]), `${round}: the sessions disagree on how often they were restored: ${marks}`);
          assert(marks[0] <= n + 1, `${round}: ${marks[0]} markers after ${n + 1} starts`);
          notes.push(`+${delay}ms${presses > 1 ? ` x${presses} (${heard} while it was still there)` : ''}: ${where}, ${marks[0]} marker(s)`);
          // Whether a Ctrl+C at +0 ms falls inside the restore is a race
          // between this machine's restore (some tens of ms) and the
          // delivery of the event, and on a fast or busy machine the
          // planned rounds can all lose it (seen on CI: the restore over
          // 4 ms and 14 ms before the event). The requirement below is
          // about the server, not about that race: so the race is run
          // again, a few times at the most, until one round is inside.
          if (kind === 'rust' && inside === 0 && n === rounds.length - 1 && rounds.length < PLANNED_ROUNDS + 4) rounds.push([0, 1, 0]);
        }
        if (kind === 'rust') {
          assert(inside >= 1, `no Ctrl+C fell inside the restore — answers before it: ${late.join('; ')}`);
        }
        // A start that is left alone: all six, each with a shell.
        const before = markersIn(readStore(dir).sessions[0].bytes);
        server = await startServer(kind, { dir, port });
        assertEq(server.startup.firstList.map((x) => [x.id, x.alive]), ids.map((id) => [id, true]), 'the final start restores all six');
        for (const id of [ids[0], ids[5]]) {
          const c = await wsOpen(server, { session: id });
          await c.waitFor((x) => x.frames.length >= 3);
          assertEq(markersIn(c.frames[1].data), before + 1, `${id}: one marker per restore, no more`);
          await run(c, "echo ('wor'+'ks-'+(2+2))", 'works-4');
          c.close();
        }
      } finally {
        if (server) await stopServer(server);
      }
      if (known.length) {
        throw new KnownIssue(`Node: Ctrl+C at the start of a 6-session restore (${known.join('; ')}) — node-pty's kill helper failed ` +
          '(conpty_console_list_agent: AttachConsole failed) and the server did not exit within 20 s' +
          (notes.length ? `. The other rounds and the final start were as required: ${notes.join('; ')}` : '. No round ended as required; the final start restored all six'));
      }
      return notes.join('; ');
    },
  },
  {
    id: 'F17', title: 'Ctrl+C while a client has stopped reading and its shell floods output (seen by a second client: MiBs of it; Rust: once output waits on disk for it): the server still exits 0 — the client that does not read gets its 5 s and no more — with a good final snapshot, no shell and no backlog file left',
    async run({ s }) {
      const kind = s.kind;
      const server = await startServer(kind, {});
      try {
        const c = await wsOpen(server, {});
        await c.waitFor((x) => x.hello());
        await c.idle(1500);
        // A second client on the same session reads: the witness of the load.
        const reader = await wsOpen(server, { session: c.hello().id });
        await reader.waitFor((x) => x.frames.some((f) => f.kind === 'binary'));
        // Stop reading at the socket, then let the shell print without end.
        c.ws._socket.pause();
        const stalledAt = c.bytes().length;
        reader.frames.length = 0;
        reader.input("while ($true) { 'flood ' * 200 }\r");
        const NEED = 3 * 1048576;
        let got = 0;
        const deadline = Date.now() + 90000;
        while (got < NEED && Date.now() < deadline) {
          for (const f of reader.frames) if (f.kind === 'binary') got += f.data.length;
          reader.frames.length = 0;
          await sleep(100);
        }
        assert(got >= NEED, `the load never built up: the reading client got ${got} bytes of the flood`);
        let onDisk = 0;
        if (kind === 'rust') {
          // Stop only once the client that does not read has output
          // waiting on disk (past the 16 MiB held in memory).
          const spilled = await pollFor(() => { reader.frames.length = 0; return backlogBytes(server.dir); }, (n) => n > 0, 240000);
          assert(spilled.ok, 'nothing ever waited on disk for the client that had stopped reading');
          onDisk = spilled.value;
        }
        const leaked = c.bytes().length - stalledAt;
        assert(leaked < 1048576, `the stalled client was reading after all (${leaked} bytes since it stopped)`);
        const pid = server.child.pid;
        const started = Date.now();
        const info = await interruptServer(server, 30000);
        assert(info, 'the server did not end on Ctrl+C with a stalled client attached');
        assertEq(info.code, 0, 'exit code');
        const st = readStore(server.dir);
        assert(st && st.sessions.length === 1 && st.sessions[0].alive === true, 'the final snapshot holds the session');
        assert(st.sessions[0].bytes.length <= 256 * 1024 + 4096, `the saved history is capped (${st.sessions[0].bytes.length} bytes)`);
        assert(st.sessions[0].bytes.includes('flood flood'), 'the saved history is the flood');
        await noChildren(server, 'after Ctrl+C under load');
        // What waited on disk for the client that did not read went with the server.
        assertEq(fs.existsSync(path.join(server.dir, 'backlog')), false, 'no backlog/ is left after the stop');
        c.ws.terminate();
        reader.ws.terminate();
        return `exit 0 in ${Date.now() - started} ms with ${(got / 1048576).toFixed(1)} MiB printed past a client that had stopped reading` +
          (kind === 'rust' ? `; ${onDisk} bytes waited on disk for it when Ctrl+C came` : '');
      } finally {
        await stopServer(server);
      }
    },
  },
  {
    id: 'F19', title: 'backlog files left behind by a server that was killed (BT-006 FR-25): the Rust server removes that server\'s directory at its next start, after the bind — a start that is refused removes nothing; a file of the same ending that is not a server\'s, another directory and a directory without the lock file are left alone; a backlog/ left empty goes too; a working server and a Ctrl+C leave nothing behind. Node: not its directory, nothing is touched',
    async run({ s }) {
      const kind = s.kind;
      // What a killed server leaves: its directory <pid>-<8 hex>, the lock
      // file nobody holds any more, backlog files.
      const DEAD = { '4242-0badc0de': ['owner.lock', '1-1.backlog', '1-2.backlog'] };
      const OTHER = { 'mine': ['owner.lock', '1-1.backlog'], '4243-0badc0de': ['1-1.backlog'] };
      const LOOSE = ['notes.backlog', 'notes.txt'];
      const plant = (dirs, loose) => (dir) => {
        fs.mkdirSync(path.join(dir, 'backlog'));
        for (const [name, files] of Object.entries(dirs)) {
          fs.mkdirSync(path.join(dir, 'backlog', name));
          for (const f of files) fs.writeFileSync(path.join(dir, 'backlog', name, f), Buffer.alloc(4096, 7));
        }
        for (const f of loose) fs.writeFileSync(path.join(dir, 'backlog', f), 'keep');
      };
      // Every path under backlog/, or null when it is not there.
      const listing = (dir) => {
        const root = path.join(dir, 'backlog');
        if (!fs.existsSync(root)) return null;
        const out = [];
        for (const name of fs.readdirSync(root).sort()) {
          if (fs.statSync(path.join(root, name)).isDirectory()) {
            out.push(`${name}/`);
            for (const f of fs.readdirSync(path.join(root, name)).sort()) out.push(`${name}/${f}`);
          } else {
            out.push(name);
          }
        }
        return out;
      };
      const ALL = ['4242-0badc0de/', '4242-0badc0de/1-1.backlog', '4242-0badc0de/1-2.backlog', '4242-0badc0de/owner.lock',
        '4243-0badc0de/', '4243-0badc0de/1-1.backlog', 'mine/', 'mine/1-1.backlog', 'mine/owner.lock', 'notes.backlog', 'notes.txt'];
      const KEPT = ALL.filter((x) => !x.startsWith('4242-'));
      // A start that is refused (the port is taken) changes nothing. The
      // port is taken by this group's server — if an earlier check stopped
      // it and failed before starting it again, say that, not "the refused
      // start did not end".
      assert(!s.exitInfo(), 'the server of this group is not running (an earlier check stopped it and did not get to start it again): its port is free, so no start would be refused');
      const refused = await startServer(kind, { wait: false, prepare: plant({ ...DEAD, ...OTHER }, LOOSE), port: s.port });
      try {
        const info = await ended(refused);
        assert(info, `the refused start did not end:\n${refused.output()}`);
        assertEq(info.code, 1, 'the refused start: exit code');
        assertEq(listing(refused.dir), ALL, 'the refused start: backlog/');
      } finally {
        await stopServer(refused);
      }
      // A start that goes through removes the dead server's directory, and only that.
      const after = kind === 'rust' ? KEPT : ALL;
      const server = await startServer(kind, { prepare: plant({ ...DEAD, ...OTHER }, LOOSE) });
      try {
        assertEq(listing(server.dir), after, 'after the start: backlog/');
        assertEq(fs.readFileSync(path.join(server.dir, 'backlog', 'notes.backlog'), 'utf8'), 'keep', 'the file that is not a server\'s');
        const c = await wsOpen(server, {});
        await c.waitFor((x) => x.hello());
        await run(c, "echo ('back'+'log-'+(6*7))", 'backlog-42');
        assertEq(listing(server.dir), after, 'with a client that reads: backlog/');
        const info = await interruptServer(server, 20000);
        assert(info, 'the server did not end on Ctrl+C');
        assertEq(info.code, 0, 'exit code');
        assertEq(listing(server.dir), after, 'after Ctrl+C: backlog/');
        c.ws.terminate();
      } finally {
        await stopServer(server);
      }
      // Only a dead server's directory in there: the emptied backlog/ goes too.
      const only = await startServer(kind, { prepare: plant(DEAD, []) });
      try {
        assertEq(listing(only.dir), kind === 'rust' ? null : ALL.filter((x) => x.startsWith('4242-')), 'a backlog/ of leftovers only');
        assertEq((await request(only, 'GET', '/sessions')).status, 200, 'the server answers');
      } finally {
        await stopServer(only);
      }
      // The server that holds the port never noticed.
      assertEq((await request(s, 'GET', '/sessions')).status, 200, 'the running server still answers');
      return kind === 'rust' ? 'the dead server\'s directory removed after the bind only; everything else kept; an emptied backlog/ removed' : 'Node: backlog/ is not touched';
    },
  },
];

// The checks of a group that BT_ONLY selects; in a chain, with every check
// before the last selected one.
function selected(all, only, chain) {
  if (!only) return all;
  if (!chain) return all.filter((c) => only.test(c.id));
  let last = -1;
  all.forEach((c, i) => { if (only.test(c.id)) last = i; });
  return all.slice(0, last + 1);
}

// Run the feature checks against `kind`.
async function runFeatures(kind, log = console.log) {
  const results = [];
  const browser = await ui.launchBrowser();
  // BT_ONLY=<regex> (a development aid): only the checks whose id matches.
  const only = process.env.BT_ONLY ? new RegExp(process.env.BT_ONLY) : null;
  // In a `chain` group a check builds on the ones before it (the session
  // F01 made, the perf.log F03 wrote): those run too.
  const group = async (all, opts, extra = {}, chain = false) => {
    const checks = selected(all, only, chain);
    if (checks.length === 0) return;
    const ctx = { s: await startServer(kind, opts), browser, ...extra };
    try {
      results.push(...await runChecks(checks, ctx, log));
    } finally {
      await stopServer(ctx.s);
    }
  };
  try {
    await group(TRANSCRIPT_CHECKS, { api: true }, {}, true);
    // A working directory that is not the config directory: where
    // perf.log lands is then visible.
    const cwd = fs.mkdtempSync(path.join(os.tmpdir(), 'bt-conf-cwd-'));
    try {
      await group(PERF_CHECKS, { cwd }, {}, true);
    } finally {
      // The server's handle on its working directory goes a moment after it.
      for (let i = 0; i < 20; i++) {
        try { fs.rmSync(cwd, { recursive: true, force: true }); break; } catch (_) { await sleep(250); }
      }
    }
    await group(IDLE_CHECKS, { api: true, config: IDLE_CONFIG });
    await group(CONFIG_CHECKS, { api: true, config: KEYS_CONFIG });
    await group(NO_PERSIST_CHECKS, { restore: true, config: ['persist_sessions = false'] });
    await group(WIRE_CHECKS, { api: true });
    await group(CWD_CHECKS, {});
    await group(BAD_SHELL_CHECKS, { api: true, config: [`shell = '${MISSING_SHELL}'`] });
    await group(PROCESS_CHECKS, {});
    await group(RESUME_CHECKS, RESUME_OPTS);
  } finally {
    await browser.close().catch(() => {});
  }
  return results;
}

module.exports = { runFeatures, selected, ownChildren, EXIT_NOTE, STOPPED_NOTE, RESTORE_TEXT, transcript, exec, transcriptWhen, restart };

if (require.main === module) {
  const kind = process.argv[2] || 'rust';
  runFeatures(kind).then((results) => {
    const bad = results.filter((r) => r.verdict !== r.expect);
    console.log(`${kind}: ${results.length - bad.length}/${results.length} as expected`);
    process.exit(bad.length ? 1 : 0);
  }).catch((e) => { console.error(e); process.exit(2); });
}

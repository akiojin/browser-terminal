// Protocol checks. What is asserted is the wire: status codes, exact message texts, message
// order and message boundaries (BT-006 FR-6) — not just "it works".
'use strict';

const fs = require('fs');
const os = require('os');
const {
  UI_HTML, JP_TEXT, RESTORE_HISTORY, POSIX, sh, sleep, startServer, stopServer, request, wsOpen, stripAnsi,
  assert, assertEq, runChecks, checkIssue73, markerCommand, readMarked, streamLines, readAudit, pollFor, readStore,
} = require('./lib');

const EXIT_NOTE = '\r\n\x1b[33m[process exited]\x1b[0m\r\n';
// (DECSC / DECRC around the scroll-region reset keep the cursor where the
// history ended: Issue #80.)
const RESTORE_BOUNDARY = '\x07\x1b\\\x1b[?2026l\x1b]7373;bt;keep-screen\x07\x1b[?1049l\x1b[?1;66;1000;1002;1003;1004;1005;1006;1015;2004l\x1b[?25h\x1b7\x1b[r\x1b8';
const RESTORE_MARKER = RESTORE_BOUNDARY +
  '\r\n\x1b[33m--- session restored after restart; the previous shell and its programs ended ---\x1b[0m\r\n';
const HELLO_KEYS = ['type', 'id', 'name', 'user_name', 'machine', 'alive', 'restored', 'cwd', 'replay_bytes', 'replay_from', 'history_from', 'history_stopped', 'escapes', 'starting', 'answer_after', 'cast', 'assignment', 'run'];
// (`cast`: the server takes input for other tabs along with this one's — BT-006 FR-11, item 17.)
// (`unseen`, `bell`: what a tab nobody is looking at has to say — BT-003 FR-68. `profile`: the profile the tab was opened with — FR-70. `title`: the title the program gave its terminal — FR-72. `pinned`, `color`: a tab that is pinned, and its colour — FR-77, FR-78.)
const SESSION_KEYS = ['id', 'name', 'user_name', 'subtitle', 'created_at', 'alive', 'cwd', 'unseen', 'bell', 'profile', 'title', 'pinned', 'color', 'group', 'profile_ref', 'launch_revision', 'assignment', 'profile_pending', 'run'];
// One audit log line: local RFC 3339 time, session label, origin, text.
const AUDIT_LINE = /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}[+-]\d\d:\d\d\tsession=[^\t]+\tvia=(ws|api|server)\t[^\t\r\n]*$/;

// Type a command and wait for `expected` to be printed. The command builds
// the expected text from pieces, so the echo of the typed line never
// contains it. Commands are written in the PowerShell dialect and typed in
// the dialect of the run's shell (`sh`).
async function run(client, command, expected, timeoutMs = 30000) {
  const from = client.frames.length;
  client.input(sh(command) + '\r');
  const seen = await client.waitFor(
    (c) => require('./lib').stripAnsi(Buffer.concat(c.frames.slice(from).filter((f) => f.kind === 'binary').map((f) => f.data)).toString('utf8')).includes(expected),
    timeoutMs);
  assert(seen, `"${expected}" was not printed after: ${command}`);
}

// --- checks on a server that started empty -------------------------------------

const MAIN_CHECKS = [
  {
    id: 'P01', title: '/version without a token is 401 with no body',
    async run({ s }) {
      const res = await request(s, 'GET', '/version', { auth: 'none' });
      assertEq(res.status, 401, 'status');
      assertEq(await res.text(), '', 'body');
      assertEq((await request(s, 'GET', '/version', { auth: 'Bearer wrong' })).status, 401, 'wrong token status');
    },
  },
  {
    id: 'P02', title: '/version shape: {name, version, pid}, token accepted three ways',
    async run({ s }) {
      for (const auth of ['bearer', 'bare', 'query']) {
        const res = await request(s, 'GET', '/version', { auth });
        assertEq(res.status, 200, `status (${auth})`);
        assertEq(res.headers.get('content-type'), 'application/json', `content-type (${auth})`);
        const v = await res.json();
        assertEq(Object.keys(v), ['name', 'version', 'pid'], 'keys, in order');
        assertEq(v.name, 'browser-terminal', 'name');
        assert(typeof v.version === 'string' && /^\d+\.\d+\.\d+/.test(v.version), `version is semver-like: ${v.version}`);
        assertEq(v.pid, s.child.pid, 'pid is the server process');
      }
    },
  },
  {
    // BT-006 FR-11 item 19 (Issue #240), an intended difference from the
    // Node server: the form goes by POST to /auth and carries everything
    // the page was asked for (not perf=1 alone) in `next`; the right token
    // gives the browser its cookie and the page that was asked for.
    id: 'P03', title: 'GET / without a token is 401 + the token form (what was asked for carried); its form gives the cookie',
    async run({ s }) {
      let res = await request(s, 'GET', '/', { auth: 'none' });
      assertEq(res.status, 401, 'status');
      assertEq(res.headers.get('content-type'), 'text/html; charset=utf-8', 'content-type');
      assertEq(res.headers.get('set-cookie'), null, 'no cookie at the gate');
      const gate = await res.text();
      assert(gate.includes('Access token required.'), 'gate text');
      assert(gate.includes('<form method="POST" action="/auth">'), 'the form goes by POST to /auth');
      assert(gate.includes('<input type="hidden" name="next" value="">'), 'nothing carried without parameters');
      res = await request(s, 'GET', '/?perf=1&session=abc', { auth: 'none' });
      assertEq(res.status, 401, 'status with perf=1');
      const gatePerf = await res.text();
      assert(gatePerf.includes('<input type="hidden" name="next" value="perf=1&amp;session=abc">'), 'perf and the session carried in next');
      assert(!gatePerf.includes(s.token), 'no token in the gate');

      const form = (fields) => fetch(s.base + '/auth', {
        method: 'POST', redirect: 'manual',
        headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
        body: new URLSearchParams(fields).toString(),
      });
      res = await form({ next: 'perf=1&session=abc', token: s.token + 'x' });
      assertEq(res.status, 401, 'another token: the gate again');
      assertEq(res.headers.get('set-cookie'), null, 'no cookie for another token');
      assert((await res.text()).includes('That token did not match.'), 'said');
      res = await form({ next: 'perf=1&session=abc', token: s.token });
      assertEq(res.status, 303, 'the token: sent to the page');
      assertEq(res.headers.get('location'), '/?perf=1&session=abc', 'the page that was asked for');
      const cookie = String(res.headers.get('set-cookie'));
      assert(/^bt_auth_\d+=[0-9a-f]{64}; Path=\/; Max-Age=\d+; HttpOnly; SameSite=Lax$/.test(cookie), `the cookie: ${cookie}`);
      assert(!cookie.includes(s.token), 'the cookie is not the token');
      const pair = cookie.split(';')[0];
      res = await request(s, 'GET', '/', { auth: 'none', headers: { Cookie: pair } });
      assertEq(res.status, 200, 'the page with the cookie');
      res = await request(s, 'GET', '/sessions', { auth: 'none', headers: { Cookie: pair, Origin: 'http://another.example' } });
      assertEq(res.status, 401, 'not for another site\'s page');
      return `form ${gate.length} bytes; cookie ${pair.split('=')[0]}`;
    },
  },
  {
    id: 'P04', title: 'GET / with the token serves src/ui.html byte for byte',
    async run({ s }) {
      const res = await request(s, 'GET', '/', { auth: 'query' });
      assertEq(res.status, 200, 'status');
      assertEq(res.headers.get('content-type'), 'text/html; charset=utf-8', 'content-type');
      const body = Buffer.from(await res.arrayBuffer());
      const file = fs.readFileSync(UI_HTML);
      assert(body.equals(file), `body (${body.length} bytes) differs from src/ui.html (${file.length} bytes)`);
      return `${body.length} bytes, identical`;
    },
  },
  {
    id: 'P05', title: 'unknown paths and methods are 404',
    async run({ s }) {
      assertEq((await request(s, 'GET', '/nope')).status, 404, 'GET /nope');
      assertEq((await request(s, 'POST', '/')).status, 404, 'POST /');
      assertEq((await request(s, 'GET', '/ws')).status, 404, 'GET /ws without upgrade');
      assertEq((await request(s, 'GET', '/api/sessions')).status, 404, 'agent API while api_enabled = false');
    },
  },
  {
    id: 'P06', title: 'WS upgrade without / with a wrong token is refused with 401',
    async run({ s }) {
      const none = await wsOpen(s, { session: 'new' }, { token: null });
      assertEq([none.opened, none.rejected], [false, 401], 'no token');
      const wrong = await wsOpen(s, { session: 'new' }, { token: 'wrong' });
      assertEq([wrong.opened, wrong.rejected], [false, 401], 'wrong token');
      const list = await (await request(s, 'GET', '/sessions')).json();
      assertEq(list.length, 0, 'a refused upgrade creates no session');
    },
  },
  {
    id: 'P07', title: 'hello: first message, text, exact shape and field order',
    async run(ctx) {
      const c = await wsOpen(ctx.s, { session: 'new' });
      ctx.c = c;
      assert(c.opened, 'socket opened');
      await c.waitFor((x) => x.frames.length > 0);
      assertEq(c.frames[0].kind, 'text', 'first frame kind');
      const hello = JSON.parse(c.frames[0].data);
      assertEq(Object.keys(hello), HELLO_KEYS, 'keys, in order');
      assertEq(hello.type, 'session', 'type');
      assert(/^[0-9a-f]{8}$/.test(hello.id), `id is 8 hex chars: ${hello.id}`);
      assertEq(hello.name, 'shell-1', 'name');
      assertEq(hello.user_name, null, 'user_name');
      assertEq(hello.machine, os.hostname(), 'machine');
      assertEq(hello.alive, true, 'alive');
      assertEq(hello.restored, false, 'restored');
      assertEq(hello.cwd, ctx.s.home, 'cwd');
      ctx.id = hello.id;
      return c.frames[0].data;
    },
  },
  {
    id: 'P08', title: 'input -> output round trip ({"type":"input"})',
    async run({ c }) {
      await run(c, "echo ('bt'+'RT'+(40+2))", 'btRT42');
    },
  },
  {
    id: 'P09', title: 'a plain text frame and a binary frame are raw input',
    async run({ c }) {
      const from = c.frames.length;
      c.ws.send(sh("echo ('pl'+'ain'+(1+1))") + '\r');
      c.ws.send(Buffer.from(sh("echo ('bin'+'ary'+(2+1))") + '\r', 'utf8'), { binary: true });
      const seen = await c.waitFor((x) => {
        const t = x.plain();
        return t.includes('plain2') && t.includes('binary3');
      });
      assert(seen, `plain2 / binary3 not printed (frames since: ${c.frames.length - from})`);
    },
  },
  {
    id: 'P10', title: 'resize takes effect; an unusable resize is ignored',
    async run({ c }) {
      // At a prompt, not on the way to one: a shell's line editor reads
      // the window size and sets it again as it prepares a prompt, which
      // undoes a resize that falls in between (bash, under any terminal).
      await c.idle(600);
      c.resize(100, 30);
      await run(c, "echo ('W='+[Console]::WindowWidth+';H='+[Console]::WindowHeight)", 'W=100;H=30');
      c.ws.send(JSON.stringify({ type: 'resize', rows: 0, cols: 50 }));
      c.ws.send(JSON.stringify({ type: 'resize', rows: 'x', cols: 50 }));
      c.ws.send(JSON.stringify({ type: 'unknown-control', rows: 9 }));
      await run(c, "echo ('w2='+[Console]::WindowWidth+';h2='+[Console]::WindowHeight)", 'w2=100;h2=30');
    },
  },
  {
    id: 'P11', title: 'Japanese via the Unicode console API prints exactly',
    async run({ c }) {
      await run(c, 'cd $env:BT_CONF_DIR', '');
      await run(c, "echo ('U['+(Get-Content -Encoding utf8 jp.txt)+']')", `U[${JP_TEXT}]`);
    },
  },
  {
    id: 'P12', title: 'Japanese as UTF-8 bytes from a native program prints exactly (#73)',
    // A server that leaves the console output code page as it finds it
    // (932 on a Japanese system) garbles this: Issue #73. The server sets
    // it to UTF-8 itself; what is asserted is in checkIssue73.
    async run({ c }) {
      const exec = async (command, tag, after) => {
        await c.idle(800);
        const from = c.frames.length;
        const lines = () => streamLines(stripAnsi(Buffer.concat(
          c.frames.slice(from).filter((f) => f.kind === 'binary').map((f) => f.data)).toString('utf8')));
        c.input(`${markerCommand(command, tag, after)}\r`);
        const got = await c.waitFor(() => readMarked(lines(), tag));
        assert(got, `the command did not complete: ${command}`);
        return got;
      };
      return checkIssue73(exec, JP_TEXT);
    },
  },
  {
    id: 'P13', title: '/sessions lists the session: shape and field order',
    async run({ s, id }) {
      assertEq((await request(s, 'GET', '/sessions', { auth: 'none' })).status, 401, 'without token');
      const res = await request(s, 'GET', '/sessions');
      assertEq(res.status, 200, 'status');
      const list = await res.json();
      assertEq(list.length, 1, 'session count');
      assertEq(Object.keys(list[0]), SESSION_KEYS, 'keys, in order');
      assertEq(list[0].id, id, 'id');
      assertEq([list[0].name, list[0].user_name, list[0].alive], ['shell-1', null, true], 'name / user_name / alive');
      assert(/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}[+-]\d\d:\d\d$/.test(list[0].created_at),
        `created_at is local RFC 3339 with milliseconds: ${list[0].created_at}`);
      return list[0].created_at;
    },
  },
  {
    id: 'P14', title: 'reattach: hello, then the replay as ONE binary message, no replay_end',
    async run(ctx) {
      const { s, c, id } = ctx;
      assert(await c.idle(1500), 'the shell went quiet');
      const before = c.bytes().length;
      const r = await wsOpen(s, { session: id });
      ctx.r = r;
      assert(await r.waitFor((x) => x.frames.length >= 2), 'hello and the replay arrived');
      assertEq(r.frames.slice(0, 2).map((f) => f.kind), ['text', 'binary'], 'first two frame kinds');
      const hello = JSON.parse(r.frames[0].data);
      assertEq(Object.keys(hello), HELLO_KEYS, 'hello keys');
      assertEq([hello.id, hello.restored, hello.alive], [id, false, true], 'hello id / restored / alive');
      // The hello says how large the replay that follows it is (Issue #119).
      assertEq(hello.replay_bytes, r.frames[1].data.length, 'hello.replay_bytes is the size of the replay frame');
      // Where the replay begins in the session's stream, and the oldest
      // place the server can give (Issue #140): nothing was let go here.
      assertEq([hello.replay_from, hello.history_from, hello.history_stopped], [0, 0, false], 'hello.replay_from, hello.history_from and hello.history_stopped of a short history');
      // The replay is ONE message: that single frame holds at least all
      // that was printed before the attach (the first client was attached
      // from the start, so it has the whole stream to compare with) …
      const replay = r.frames[1].data;
      assert(replay.length >= before,
        `the replay message (${replay.length} bytes) is shorter than the stream before the attach (${before} bytes)`);
      // … and, with whatever is live after it, the second client's stream
      // is the first client's: nothing lost, nothing repeated. Both sockets
      // receive independently, so the two are compared up to a marker
      // printed after the attach — a point both are known to have reached —
      // not at whatever each happens to hold at some moment.
      c.input(sh("echo ('P14'+'END')") + '\r');
      const cut = (x) => { const b = x.bytes(); const at = b.indexOf('P14END'); return at < 0 ? null : b.subarray(0, at + 6); };
      assert(await c.waitFor(() => cut(c)) && await r.waitFor(() => cut(r)), 'both clients saw the marker');
      const [mine, theirs] = [cut(r), cut(c)];
      assert(mine.equals(theirs),
        `replay + live up to the marker (${mine.length} bytes) is not the stream up to it (${theirs.length} bytes)`);
      assert(mine.length > replay.length, 'the marker came live, after the replay');
      // (On POSIX a cwd message may follow as well: the shell's directory
      // is read back from the OS a moment after it is asked, and P11
      // changed it.)
      const isCwd = (f) => { try { return JSON.parse(f.data).type === 'cwd'; } catch (_) { return false; } };
      assert(r.frames.slice(2).every((f) => f.kind === 'binary' || (POSIX && isCwd(f))), 'only live output follows the replay');
      assert(r.plain().includes('btRT42') && r.plain().includes(JP_TEXT), 'replay carries the earlier output');
      assertEq(r.count('replay_end'), 0, 'replay_end count');
      await Promise.all([c.idle(800), r.idle(800)]);
      return `replay: 1 message, ${replay.length} bytes`;
    },
  },
  {
    id: 'P15', title: 'live output reaches every attached client, byte-identical',
    async run({ c, r }) {
      const cFrom = c.bytes().length;
      const rFrom = r.bytes().length;
      await run(c, "echo ('bo'+'th'+(3+4))", 'both7');
      await c.idle(1200);
      assert(r.plain().includes('both7'), 'second client saw the output');
      assert(c.bytes().subarray(cFrom).equals(r.bytes().subarray(rFrom)), 'both clients received the same bytes');
      assertEq(r.count('replay_end') + c.count('replay_end'), 0, 'replay_end count');
    },
  },
  {
    id: 'P16', title: 'attach to an unknown session: coded error, then close',
    async run({ s }) {
      const x = await wsOpen(s, { session: 'deadbeef' });
      await x.waitFor((y) => y.closed, 5000);
      assertEq(x.frames.map((f) => f.kind), ['text'], 'frames');
      assertEq(x.frames[0].data, '{"type":"error","code":"no_such_session","message":"no such session"}', 'error text');
      assertEq(x.closed, true, 'closed');
    },
  },
  {
    id: 'P17', title: 'PATCH /sessions/:id renames, sanitizes, notifies attached clients',
    async run({ s, c, id }) {
      const before = c.text().length;
      let res = await request(s, 'PATCH', `/sessions/${id}`, { body: { name: '  build\u0007 box ' } });
      assertEq(res.status, 200, 'status');
      const info = await res.json();
      assertEq(Object.keys(info), SESSION_KEYS, 'keys, in order');
      assertEq(info.user_name, 'build box', 'sanitized name');
      await c.waitFor((x) => x.text().length > before, 5000);
      assertEq(c.text()[before], '{"type":"renamed","user_name":"build box"}', 'renamed message');
      assertEq((await request(s, 'PATCH', `/sessions/${id}`, { body: '{not json' })).status, 400, 'bad JSON');
      assertEq((await request(s, 'PATCH', `/sessions/${id}`, { body: [1] })).status, 400, 'array body');
      assertEq((await request(s, 'PATCH', `/sessions/${id}`, { body: { name: 5 } })).status, 400, 'non-string name');
      assertEq((await request(s, 'PATCH', '/sessions/deadbeef', { body: { name: 'x' } })).status, 404, 'unknown id');
      assertEq((await request(s, 'PATCH', `/sessions/${id}`, { auth: 'none', body: { name: 'x' } })).status, 401, 'no token');
      res = await request(s, 'PATCH', `/sessions/${id}`, { body: { name: null } });
      assertEq((await res.json()).user_name, null, 'null clears the name');
    },
  },
  {
    id: 'P18', title: 'shell exit: the exit note ends the stream; the tab is closed and the session is a past session (BT-003 v3)',
    async run(ctx) {
      const { s, c, id } = ctx;
      c.input('exit\r');
      const seen = await c.waitFor((x) => x.output().includes('[process exited]'), 20000);
      assert(seen, 'no exit note');
      await sleep(1500);
      const tailNote = () => {
        // What precedes the note is implementation detail worth reporting:
        // direct ConPTY delivers the shell's last 19 bytes (spike S5; the
        // former Node implementation, on node-pty, dropped them).
        const before = c.bytes().subarray(0, c.bytes().length - Buffer.byteLength(EXIT_NOTE));
        return `19 bytes before the note: ${JSON.stringify(before.subarray(Math.max(0, before.length - 19)).toString('utf8'))}`;
      };
      // An exit closes the tab (BT-003 FR-32): the note, then the reason
      // for the close, then the close itself.
      assert(await c.waitFor((x) => x.closed, 5000), 'the socket is closed after the exit');
      const [note, why] = c.frames.slice(-2);
      assertEq([note.kind, note.data.toString('utf8')], ['binary', EXIT_NOTE], 'the exit note is the last output, on its own');
      assertEq([why.kind, why.data], ['text', '{"type":"closed","reason":"exit"}'], 'the last message says why the socket closes');
      assertEq(await (await request(s, 'GET', '/sessions')).json(), [], 'no longer listed as a session');
      const past = (await (await request(s, 'GET', '/past-sessions')).json()).sessions;
      assertEq(past.map((x) => [x.id, x.name]), [[id, 'shell-1']], 'kept as a past session');
      const gone = await wsOpen(s, { session: id });
      await gone.waitFor((x) => x.closed, 5000);
      assertEq(JSON.parse(gone.frames[0].data).code, 'no_such_session', 'attaching to the closed tab');
      // The next check (DELETE) needs an open session with two sockets:
      // the past session, reopened. It keeps its label, which the later
      // checks (the audit log, P22) rely on.
      const res = await request(s, 'POST', `/past-sessions/${id}/reopen`);
      assertEq(res.status, 200, 'reopen');
      const info = await res.json();
      assert(info.id !== id && info.name === 'shell-1', `a new id, the same label: ${JSON.stringify(info)}`);
      const note19 = tailNote();
      ctx.id = info.id;
      ctx.c = await wsOpen(s, { session: info.id });
      ctx.again = await wsOpen(s, { session: info.id });
      await ctx.again.waitFor((x) => x.frames.length >= 2);
      assert(ctx.again.output().includes(EXIT_NOTE), 'the reopened history holds the exit note');
      return `${note19}; tab closed, past session, reopened as ${info.id}`;
    },
  },
  {
    id: 'P19', title: 'DELETE /sessions/:id closes attached sockets and forgets the session',
    async run({ s, c, again, id }) {
      assertEq((await request(s, 'DELETE', `/sessions/${id}`, { auth: 'none' })).status, 401, 'no token');
      const res = await request(s, 'DELETE', `/sessions/${id}`);
      assertEq(res.status, 200, 'status');
      assertEq(await res.text(), '{"ok":true}', 'body');
      assert(await c.waitFor((x) => x.closed, 5000), 'first socket closed');
      assert(await again.waitFor((x) => x.closed, 5000), 'second socket closed');
      assertEq((await (await request(s, 'GET', '/sessions')).json()).length, 0, 'session list');
      assertEq((await request(s, 'DELETE', `/sessions/${id}`)).status, 404, 'second delete');
      // DELETE discards: the session is not kept as a past session
      // (that is what closing the tab is for).
      assertEq((await (await request(s, 'GET', '/past-sessions')).json()).sessions, [], 'past sessions after DELETE');
    },
  },
  {
    id: 'P20', title: 'several sessions at once: separate ids, labels and streams',
    async run({ s }) {
      const a = await wsOpen(s, { session: 'new' });
      const b = await wsOpen(s, { session: 'new', name: 'named-tab' });
      await a.waitFor((x) => x.hello());
      await b.waitFor((x) => x.hello());
      assert(a.hello().id !== b.hello().id, 'distinct ids');
      assertEq([a.hello().name, b.hello().name], ['shell-2', 'named-tab'], 'labels');
      await run(a, "echo ('only'+'-A'+(5+5))", 'only-A10');
      await run(b, "echo ('only'+'-B'+(6+6))", 'only-B12');
      assert(!b.plain().includes('only-A10') && !a.plain().includes('only-B12'), 'streams did not cross');
      const list = await (await request(s, 'GET', '/sessions')).json();
      assertEq(list.map((x) => x.name), ['shell-2', 'named-tab'], 'listed in creation order');
      for (const x of [a, b]) await request(s, 'DELETE', `/sessions/${x.hello().id}`);
    },
  },
  {
    id: 'P21', title: 'agent API disabled: every route is 404; a malformed POST body is 400',
    async run({ s }) {
      assertEq((await request(s, 'GET', '/api/sessions')).status, 404, 'GET /api/sessions');
      assertEq((await request(s, 'GET', '/api/sessions', { auth: 'none' })).status, 404, 'GET /api/sessions without token');
      assertEq((await request(s, 'GET', '/api/transcript?session=x')).status, 404, 'GET /api/transcript');
      assertEq((await request(s, 'POST', '/api/sessions', { body: {} })).status, 404, 'POST /api/sessions');
      assertEq((await request(s, 'POST', '/api/exec', { body: { session: 'x', command: 'y' } })).status, 404, 'POST /api/exec');
      // The body is read before the switch is looked at.
      assertEq((await request(s, 'POST', '/api/sessions', { body: '{not json' })).status, 400, 'POST /api/sessions, bad JSON');
      assertEq((await request(s, 'POST', '/api/exec', { body: '{not json' })).status, 400, 'POST /api/exec, bad JSON');
      assertEq((await (await request(s, 'GET', '/sessions')).json()).length, 0, 'nothing was created');
    },
  },
  {
    id: 'P22', title: 'audit log: lines typed in text frames are recorded by session label; binary input is not',
    async run({ s }) {
      const want = ["echo ('bt'+'RT'+(40+2))", "echo ('pl'+'ain'+(1+1))", 'exit'].map((w) => sh(w));
      // The last line typed in the run (P20, the named session) is waited
      // for too: the log is then complete up to it.
      const named = (l) => l.session === 'named-tab' && l.via === 'ws' && l.text === sh("echo ('only'+'-B'+(6+6))");
      const got = await pollFor(() => readAudit(s.dir),
        (lines) => lines.some(named) &&
          want.every((w) => lines.some((l) => l.session === 'shell-1' && l.via === 'ws' && l.text === w)), 5000);
      const lines = got.value;
      assert(got.ok, `missing typed lines; the log has: ${JSON.stringify(lines.map((l) => l.raw)).slice(0, 900)}`);
      for (const l of lines) assert(AUDIT_LINE.test(l.raw), `not an audit line: ${JSON.stringify(l.raw)}`);
      // P09 sent this one as a BINARY frame: typed into the shell, not logged.
      assert(!lines.some((l) => l.text.includes("'bin'") && l.text.includes("'ary'")), 'binary-frame input was logged');
      return `${lines.length} lines`;
    },
  },
  {
    id: 'P23', title: 'POST /sessions/:id/move moves a tab: the list is in the order of the tabs, every attached client is told, no session is touched (BT-003 FR-59 to FR-61)',
    async run({ s }) {
      const clients = [];
      // (One after the other: a connection is open before its tab is made.)
      for (let n = 0; n < 3; n++) {
        clients.push(await wsOpen(s, { session: 'new' }));
        await clients[n].waitFor((x) => x.hello());
      }
      const [a, b, c] = clients.map((x) => x.hello().id);
      const order = async () => (await (await request(s, 'GET', '/sessions')).json()).map((x) => x.id);
      assertEq(await order(), [a, b, c], 'a new tab is the last one');
      const told = () => clients.map((x) => x.text().filter((t) => t === '{"type":"tabs_moved"}').length);

      // The last tab to the front: the answer is the list as it is then.
      let res = await request(s, 'POST', `/sessions/${c}/move`, { body: { before: a } });
      assertEq(res.status, 200, 'status');
      const list = await res.json();
      for (const info of list) assertEq(Object.keys(info), SESSION_KEYS, 'the answer is the list: keys, in order');
      assertEq(list.map((x) => x.id), [c, a, b], 'the answer');
      assertEq(await order(), [c, a, b], '/sessions after the move');
      await clients[0].waitFor(() => told().every((n) => n === 1), 5000);
      assertEq(told(), [1, 1, 1], 'every attached client is told, whichever tab it shows');
      // To the end: null. And a move to where the tab is changes nothing
      // and tells nobody.
      res = await request(s, 'POST', `/sessions/${c}/move`, { body: { before: null } });
      assertEq([res.status, (await res.json()).map((x) => x.id)], [200, [a, b, c]], 'to the end');
      await clients[0].waitFor(() => told().every((n) => n === 2), 5000);
      res = await request(s, 'POST', `/sessions/${a}/move`, { body: { before: b } });
      assertEq([res.status, (await res.json()).map((x) => x.id)], [200, [a, b, c]], 'a move to where it is');
      // What is refused, and changes nothing.
      assertEq((await request(s, 'POST', '/sessions/deadbeef/move', { body: { before: null } })).status, 404, 'unknown id');
      assertEq((await request(s, 'POST', `/sessions/${a}/move`, { body: { before: 'deadbeef' } })).status, 409, 'unknown place');
      assertEq((await request(s, 'POST', `/sessions/${a}/move`, { body: { before: 5 } })).status, 400, 'a place that is no id');
      assertEq((await request(s, 'POST', `/sessions/${a}/move`, { body: '{not json' })).status, 400, 'bad JSON');
      assertEq((await request(s, 'POST', `/sessions/${a}/move`, { auth: 'none', body: { before: null } })).status, 401, 'no token');
      assertEq(await order(), [a, b, c], 'nothing was moved by any of it');
      // No session was touched: each is alive, attached, and its shell answers.
      await run(clients[2], "echo ('still'+'-C'+(7+7))", 'still-C14');
      assert((await (await request(s, 'GET', '/sessions')).json()).every((x) => x.alive), 'a session ended');
      assertEq(told(), [2, 2, 2], 'nothing more was said');
      for (const id of [a, b, c]) await request(s, 'DELETE', `/sessions/${id}`);
    },
  },
  {
    id: 'P24', title: 'the groups of tabs: every tab is in one, the default group is always there; /groups lists, makes, changes, moves and deletes; a move says the group; a group remembers the tab that was chosen; every attached client is told; no session is touched (BT-003 FR-63 to FR-65, FR-83, FR-84)',
    async run({ s }) {
      const clients = [];
      // (One after the other: a connection is open before its tab is made.)
      for (let n = 0; n < 4; n++) {
        clients.push(await wsOpen(s, { session: 'new' }));
        await clients[n].waitFor((x) => x.hello());
      }
      const [a, b, c, d] = clients.map((x) => x.hello().id);
      const list = async () => (await request(s, 'GET', '/sessions')).json();
      const order = async () => (await list()).map((x) => x.id);
      const groups = async () => (await request(s, 'GET', '/groups')).json();
      const tabsOf = async () => (await groups()).map((x) => x.sessions);
      const told = () => clients.map((x) => x.text().filter((t) => t === '{"type":"tabs_moved"}').length);
      const toldAll = async (n) => { await clients[0].waitFor(() => told().every((k) => k === n), 5000); };
      // Every tab is in a group: the default group, to begin with.
      const general = { id: 'default', name: 'General', color: 'grey', collapsed: false, sessions: [a, b, c, d], last_active: null };
      assertEq(await groups(), [general], 'the default group, with every tab');
      assertEq((await list()).map((x) => x.group), ['default', 'default', 'default', 'default'], 'each session says its group');
      const before = told()[0];

      // A new group of two tabs: it stands behind the group they were in.
      let res = await request(s, 'POST', '/groups', { body: { name: ' build ', sessions: [c, a] } });
      assertEq(res.status, 200, 'status');
      const made = await res.json();
      assertEq(Object.keys(made), ['id', 'name', 'color', 'collapsed', 'sessions', 'last_active'], 'a group: keys, in order');
      assertEq([made.name, made.color, made.collapsed, made.sessions, made.last_active], ['build', 'blue', false, [a, c], null], 'the new group');
      const g = made.id;
      assertEq(await groups(), [{ ...general, sessions: [b, d] }, made], '/groups');
      assertEq(await order(), [b, d, a, c], 'the list is group after group');
      assertEq((await list()).map((x) => x.group), ['default', 'default', g, g], 'each session says its group');
      await toldAll(before + 1);
      // Its name, its colour, its folding.
      res = await request(s, 'PATCH', `/groups/${g}`, { body: { color: 'red', collapsed: true } });
      assertEq([res.status, await res.json()], [200, { ...made, color: 'red', collapsed: true }], 'changed');
      await toldAll(before + 2);
      // A tab into the group (the place and the group go together), and out.
      res = await request(s, 'POST', `/sessions/${d}/move`, { body: { before: c, group: g } });
      assertEq([res.status, (await res.json()).map((x) => x.id)], [200, [b, a, d, c]], 'into the group');
      assertEq(await tabsOf(), [[b], [a, d, c]], 'its tabs');
      await toldAll(before + 3);
      assertEq((await request(s, 'POST', `/sessions/${b}/move`, { body: { before: c, group: null } })).status, 409, 'a place inside one group, and the default group');
      assertEq((await request(s, 'POST', `/sessions/${b}/move`, { body: { before: a, group: 'deadbeef' } })).status, 404, 'unknown group');
      assertEq((await request(s, 'POST', `/sessions/${b}/move`, { body: { before: null, group: 3 } })).status, 400, 'a group that is no id');
      // (A move that does not say the group takes the one the place lies inside of.)
      res = await request(s, 'POST', `/sessions/${b}/move`, { body: { before: c } });
      assertEq([res.status, await tabsOf()], [200, [[], [a, d, b, c]]], 'a move that does not say the group');
      await toldAll(before + 4);
      // (The default group has no tab now: it is still there.)
      res = await request(s, 'POST', `/sessions/${b}/move`, { body: { before: null, group: null } });
      assertEq([res.status, await tabsOf(), await order()], [200, [[b], [a, d, c]], [b, a, d, c]], 'out of the group: into the default group');
      await toldAll(before + 5);
      // The group, whole: in front of another group, or behind the last.
      res = await request(s, 'POST', `/groups/${g}/move`, { body: { before_group: 'default' } });
      assertEq([res.status, (await res.json()).map((x) => x.id)], [200, [a, d, c, b]], 'the group moved');
      await toldAll(before + 6);
      res = await request(s, 'POST', `/groups/${g}/move`, { body: { before: null } });
      assertEq([res.status, (await res.json()).map((x) => x.id)], [200, [b, a, d, c]], 'the group moved to the end');
      await toldAll(before + 7);
      // A group with no tab is made, and deleted.
      res = await request(s, 'POST', '/groups', { body: { name: 'later' } });
      const empty = await res.json();
      assertEq([res.status, empty.name, empty.sessions], [200, 'later', []], 'a group without tabs');
      assertEq((await request(s, 'DELETE', `/groups/${empty.id}`)).status, 200, 'deleted');
      await toldAll(before + 9);
      // What a group remembers (FR-84): the tab a person chose. Said to no one: nothing shown has changed.
      assertEq([(await request(s, 'POST', `/sessions/${d}/active`)).status, (await groups())[1].last_active], [200, d], 'the group remembers the tab');
      assertEq([(await request(s, 'POST', `/sessions/${b}/active`)).status, (await groups()).map((x) => x.last_active)], [200, [b, d]], 'each group its own');
      assertEq((await request(s, 'POST', '/sessions/deadbeef/active')).status, 404, 'unknown tab');
      assertEq((await request(s, 'POST', `/sessions/${d}/active`, { auth: 'none' })).status, 401, 'no token');
      // What is refused, and changes nothing.
      assertEq((await request(s, 'POST', '/groups', { body: { sessions: ['deadbeef'] } })).status, 404, 'unknown tab');
      assertEq((await request(s, 'POST', '/groups', { body: { sessions: [b], color: 'mauve' } })).status, 400, 'no such colour');
      assertEq((await request(s, 'PATCH', '/groups/deadbeef', { body: { name: 'n' } })).status, 404, 'unknown group');
      assertEq((await request(s, 'POST', `/groups/${g}/move`, { body: { before: 'deadbeef' } })).status, 409, 'unknown place');
      assertEq((await request(s, 'POST', `/groups/${g}/move`, { body: { before_group: 'deadbeef' } })).status, 409, 'unknown group to stand in front of');
      assertEq((await request(s, 'DELETE', '/groups/default')).status, 409, 'the default group is not deleted');
      assertEq((await request(s, 'GET', '/groups', { auth: 'none' })).status, 401, 'no token');
      assertEq((await request(s, 'DELETE', `/groups/${g}`, { auth: 'none' })).status, 401, 'no token');
      assertEq(told(), [0, 0, 0, 0].map(() => before + 9), 'nothing more was said');
      // A tab of the group is closed: it is in the group no more, and the
      // group remembers it no more. After ungrouping its tabs are all
      // still there, in the default group.
      await request(s, 'DELETE', `/sessions/${d}`);
      assertEq([(await groups())[1].sessions, (await groups())[1].last_active], [[a, c], null], 'without the closed tab');
      assertEq((await request(s, 'DELETE', `/groups/${g}`)).status, 409, 'nonempty group requires confirmation');
      assertEq((await request(s, 'POST', `/groups/${g}/ungroup`)).status, 200, 'ungrouped');
      assertEq((await request(s, 'DELETE', `/groups/${g}`)).status, 404, 'it is gone');
      assertEq([await groups(), await order()], [[{ ...general, sessions: [b, a, c], last_active: b }], [b, a, c]], 'the default group, every tab');
      // No session was touched: each is alive, attached, and its shell answers.
      await run(clients[2], "echo ('still'+'-C'+(8+8))", 'still-C16');
      assert((await list()).every((x) => x.alive), 'a session ended');
      for (const id of [a, b, c]) await request(s, 'DELETE', `/sessions/${id}`);
    },
  },
];

// --- checks on a server with api_enabled = true --------------------------------

const AGENT_COMMAND = sh("echo ('at'+'pty'+(1+0))");
async function transcript(s, id, since) {
  const res = await request(s, 'GET', `/api/transcript?session=${id}${since === undefined ? '' : `&since=${since}`}`);
  return { status: res.status, body: res.status === 200 ? await res.json() : null };
}

const API_CHECKS = [
  {
    id: 'A229', title: 'a running tab can only be explicitly closed by its lock owner; audit identifies the requesting surface',
    async run() {
      const s = await startServer({ api: true });
      try {
        const { id, name } = await (await request(s, 'POST', '/api/sessions', { body: {} })).json();
        const tab = '/sessions/' + id;
        const past = '/past-sessions/' + id;
        const close = (body, headers) => request(s, 'POST', '/api' + tab + '/close', { body, headers });
        const explicit = { close_running: true };
        const viewer = await wsOpen(s, { session: id });
        assert(await viewer.waitFor(c => c.hello()), 'viewer attached');
        // The child emits a marker that is absent from the command's echo.
        const command = "node -e \"console.log('RUN'+'NING229');setTimeout(()=>{},60000)\"";
        assertEq((await request(s, 'POST', '/api/exec', { body: {
          session: id, expected_session: id, expected_name: name, command,
        } })).status, 200, 'start a child');
        assert(await viewer.waitFor(c => c.plain().includes('RUNNING229')), 'child started');
        viewer.close();
        const guarded = async (headers) => {
          const res = await close({}, headers);
          assertEq(res.status, 409, 'default close while running');
          assertEq(await res.json(), { running: true }, 'running refusal');
        };
        await guarded();
        assertEq(await (await close(explicit)).json(), { code: 'locked' }, 'explicit close needs a lock');
        const { key } = await (await request(s, 'POST', '/api' + tab + '/lock', { body: { owner: 'A229' } })).json();
        const headers = { 'X-BT-Operation-Key': key };
        await guarded(headers);
        const edit = { name: 'secretName229', subtitle: 'secretNote229' };
        for (const prefix of ['', '/api']) {
          assertEq((await request(s, 'PATCH', prefix + tab, { body: edit })).status, 409, 'rename needs key');
          assertEq((await request(s, 'POST', prefix + tab + '/close')).status, 409, 'close needs key');
        }
        assertEq((await request(s, 'PATCH', '/api' + tab, { body: edit, headers })).status, 200, 'owner rename');
        assertEq((await close(explicit, headers)).status, 200, 'explicit owner close');
        for (const prefix of ['', '/api']) {
          assertEq((await request(s, 'POST', prefix + past + '/reopen')).status, 409, 'reopen needs key');
        }
        const reopened = await (await request(s, 'POST', '/api' + past + '/reopen', { headers })).json();
        assert(reopened.id && reopened.id !== id, 'new tab');
        const audit = await pollFor(() => readAudit(s.dir), rows => rows.some(r =>
          r.session === id && r.via === 'api' && r.text.includes('reopen') && r.text.includes(reopened.id)));
        assert(audit.ok, 'audit identifies the reopened tab');
        const actions = audit.value.filter(r => r.session === id);
        for (const label of ['rename', 'close', 'reopen']) {
          for (const via of ['http', 'api']) {
            assert(actions.some(r => r.via === via && r.text === 'lock denied ' + label), via + ' denied ' + label);
          }
          assertEq(actions.filter(r => r.via === 'api' && r.text.startsWith(label)).length, 1, label + ' success');
        }
        assert(actions.some(r => r.text.includes('close_running=true')), 'explicit close recorded');
        for (const value of [key, s.token, edit.name, edit.subtitle]) {
          assert(!actions.some(r => r.raw.includes(value)), 'audit excludes secrets and labels');
        }
      } finally { await stopServer(s); }
    },
  },
  {
    id: 'A229P', title: 'the agent only lists config names, even when a managed definition has the same name',
    async run() {
      const program = POSIX ? '/bin/bash' : 'powershell.exe';
      let s = await startServer({ api: true });
      try {
        const managed = await request(s, 'POST', '/profiles', { body: { revision: 0, name: 'Same',
          env: [{ name: 'PRIVATE229', value: 'secret', mode: 'private' }] } });
        assertEq(managed.status, 200, 'managed definition');
        const { dir, port } = s;
        await stopServer(s, { keep: true });
        // A hand-edited config can introduce an otherwise prohibited name conflict.
        for (const name of ['Zulu', 'Same']) {
          fs.appendFileSync(require('path').join(dir, 'config.toml'),
            '\n[[profiles]]\nname="' + name + '"\nprogram="' + program + '"\n');
        }
        s = await startServer({ dir, port });
        const listed = await request(s, 'GET', '/api/profiles');
        assertEq(listed.status, 200, 'list config names');
        const names = await listed.json();
        assertEq(names, [{ name: 'Zulu' }, { name: 'Same' }], 'only names in config order');
        assertEq(names, await (await request(s, 'GET', '/profiles')).json(), 'same list as UI');
        const create = body => request(s, 'POST', '/api/sessions', { body });
        assertEq((await create({ profile: 'Same' })).status, 400, 'ambiguous name');
        const seat = await (await create({ profile: 'Same', profile_source: 'config' })).json();
        assertEq(seat.profile_ref, { source: 'config', key: 'Same' }, 'explicit source');
      } finally { await stopServer(s); }
    },
  },
  {
    id: 'A278', title: 'BT-011: environment isolation, explicit unset and guarded nested starts',
    async run() {
      const { spawnSync } = require('child_process');
      const { RUST_EXE } = require('./lib');
      const path = require('path');
      const s = await startServer({ api: true });
      const post = (p, body) => request(s, 'POST', p, { body });
      try {
        const managed = [];
        for (const [i,name] of ['one','two'].entries()) {
          const env = [{ name:'BT_PROFILE_ONLY', mode:'private', value:'x'.repeat(i+1) }];
          if (!i) env.push({ name:'NO_COLOR', mode:'private', value:'x' });
          const p = await (await post('/profiles', { name, revision:i, env, unset:['BT_CONF_DIR'] })).json();
          managed.push(p.id);
        }
        const sockets = await Promise.all([...managed, null].map(id => wsOpen(s, id ? {session:'new',profile_id:id} : {session:'new'})));
        await Promise.all(sockets.map(async (socket,i) => {
          assert(await socket.waitFor(c => c.hello()), 'session attached');
          const expected = i === 2 ? 0 : i+1;
          const check = POSIX
            ? 'test "${#BT_PROFILE_ONLY}" = ' + expected + ' && test "${#NO_COLOR}" = ' + Number(!i) + ' && test ' + (i === 2 ? '-n' : '-z') + ' "$BT_CONF_DIR" && echo IS"OLATED"'
            : 'if ($env:BT_PROFILE_ONLY.Length -eq ' + expected + ' -and $env:NO_COLOR.Length -eq ' + Number(!i) + ' -and [bool]$env:BT_CONF_DIR -eq $' + (i === 2) + ') { echo (\'IS\'+\'OLATED\') }';
          socket.input(check + '\r');
          assert(await socket.waitFor(c => c.plain().includes('ISOLATED')), 'child environment ' + i);
          socket.close();
        }));
        const blocked = path.join(s.dir, 'blocked');
        const env = {...process.env, BROWSER_TERMINAL_MANAGED:'1', BT_NO_TRAY:'1'};
        for (const args of [['install','--dir',blocked,'--no-start','--no-autostart','--yes'], ['--config',path.join(blocked,'config.toml')]]) {
          const out = spawnSync(RUST_EXE, args, {env,encoding:'utf8',timeout:5000,windowsHide:true});
          assert(out.status !== 0 && out.stderr.includes('unassigned session'), 'nested start refused');
          assert(!fs.existsSync(blocked), 'no launch files created');
        }
        const status = spawnSync(RUST_EXE, ['update','status','--config',path.join(s.dir,'config.toml')], {env,timeout:10000,windowsHide:true});
        assertEq(status.status,0,'resident update request still available');
        const bad = await wsOpen(s,{session:'new',profile:'one',profile_id:managed[0]});
        assert(await bad.waitFor(c => c.closed) && !bad.hello(), 'invalid WS selection');
      } finally { await stopServer(s); }
    },
  },
  {
    id: 'A277', title: 'BT-011: masked editing, injection, rotation, held restore and explicit recovery',
    async run() {
      let s = await startServer({ api: true });
      const post = (p, body, headers) => request(s, 'POST', p, { body, headers });
      const restart = async () => {
        const { dir, port } = s;
        await stopServer(s, { keep: true });
        s = await startServer({ dir, port });
      };
      const list = async () => (await request(s, 'GET', '/api/sessions')).json();
      try {
        for (const body of [{ profile: '' }, { profile: 7 }, { profile_id: 'missing' }, { env: {} }, { profile_id: null, profile: null }]) {
          assertEq((await post('/api/sessions', body)).status, 400, 'invalid profile');
        }
        const edit = { revision: 0, name: 'Project', env: [{ name: 'BT_TEST_VAR', value: 'privateMarker', mode: 'private' }] };
        const made = await post('/profiles', edit);
        assertEq(made.status, 200, 'edit');
        const { id } = await made.json();
        assertEq((await post('/profiles', edit)).status, 409, 'stale editor');
        assert(!(await (await request(s, 'GET', '/profiles/manage')).text()).includes('privateMarker'), 'masked');
        assertEq((await post('/profiles/reveal', { id, name: 'BT_TEST_VAR' })).status, 403, 'private');
        const session = await (await post('/api/sessions', { profile_id: id })).json();
        assertEq(session.profile_ref.key, id, 'id binding');
        const ws = await wsOpen(s, { session: session.id });
        assert(await ws.waitFor(c => c.hello()), 'attached');
        ws.input((POSIX ? 'test "${#BT_TEST_VAR}" = 13 && echo PRO"FILEOK"' : 'if ($env:BT_TEST_VAR.Length -eq 13) { echo (\'PRO\'+\'FILEOK\') }') + '\r');
        assert(await ws.waitFor(c => c.plain().includes('PROFILEOK')), 'injected');
        ws.close();
        const send = expected_assignment => post('/api/exec', { session: session.id, expected_session: session.id, expected_name: session.name, expected_assignment, command: 'echo hi' });
        assertEq((await post('/profiles', { ...edit, id, revision: 1, env: [] })).status, 200, 'rotated');
        assertEq((await send(0)).status, 200, 'still applied');
        assert((await pollFor(() => readStore(s.dir), r => r.sessions.some(t => t.id === session.id && t.binding))).ok, 'initial binding saved');
        await restart();
        const [next] = await list();
        assert(next.assignment && next.assignment !== 0, 'assignment changed');
        assertEq((await send(0)).status, 409, 'stale assignment');
        assertEq((await send()).status, 409, 'missing assignment');
        assertEq((await send(next.assignment)).status, 200, 'fresh assignment');
        const lock = await (await post('/api/sessions/' + session.id + '/lock', { owner: 'test' })).json();
        assertEq((await post('/profiles/delete', { id, revision: 2, counts: [1,0,0] })).status, 200, 'delete');
        assert(lock.key, 'lock acquired');
        // stopServer kills the process without waiting for the disk queue.
        assert((await pollFor(() => readStore(s.dir), r => r.sessions.some(t => t.id === session.id && t.lock && t.binding.assignment === next.assignment))).ok, 'lock and applied assignment saved');
        await restart();
        const [held] = await list();
        assert(held.profile_pending && !held.alive, 'held');
        assertEq(held.profile_pending_reason, 'deleted', 'specific reason for hold');
        const recovery = { session: session.id, profile_id: null };
        assertEq((await post('/profiles/start', recovery)).status, 409, 'owner only');
        const headers = { 'X-BT-Operation-Key': lock.key };
        const preview = await (await post('/profiles/start', {...recovery, preview:true}, headers)).json();
        assert(preview.cwd && preview.before && !preview.after, 'resolved working directory and assignments');
        assertEq((await post('/profiles/start', {...recovery, confirmed:{...preview,cwd:'stale'}}, headers)).status,409,'stale confirmation');
        assertEq((await post('/profiles/start', {...recovery, confirmed:preview}, headers)).status, 200, 'start without assignment');
        assert((await list())[0].alive, 'running again');
      } finally { await stopServer(s); }
    },
  },
  {
    id: 'A01', title: 'agent API token: header or query for GET; header or body `token` for POST (not the query)',
    async run({ s }) {
      assertEq((await request(s, 'GET', '/api/sessions', { auth: 'none' })).status, 401, 'GET without token');
      assertEq((await request(s, 'GET', '/api/transcript?session=x', { auth: 'none' })).status, 401, 'transcript without token');
      for (const auth of ['bearer', 'bare', 'query']) {
        const res = await request(s, 'GET', '/api/sessions', { auth });
        assertEq([res.status, await res.text()], [200, '[]'], `GET (${auth})`);
      }
      assertEq((await request(s, 'POST', '/api/sessions', { auth: 'none', body: {} })).status, 401, 'POST without token');
      assertEq((await request(s, 'POST', '/api/sessions', { auth: 'query', body: {} })).status, 401, 'POST with the token in the query');
      assertEq((await request(s, 'POST', '/api/exec', { auth: 'none', body: { token: 'wrong', session: 'x' } })).status, 401,
        'POST with a wrong body token');
      assertEq((await (await request(s, 'GET', '/sessions')).json()).length, 0, 'a refused POST creates nothing');
    },
  },
  {
    id: 'A02', title: 'POST /api/sessions creates a session nobody is attached to: shape and field order',
    async run(ctx) {
      const { s } = ctx;
      // The token in the body, no header.
      const res = await request(s, 'POST', '/api/sessions', { auth: 'none', body: { token: s.token, name: 'agent-1' } });
      assertEq(res.status, 200, 'status');
      assertEq(res.headers.get('content-type'), 'application/json', 'content-type');
      const info = await res.json();
      assertEq(Object.keys(info), SESSION_KEYS, 'keys, in order');
      assert(/^[0-9a-f]{8}$/.test(info.id), `id is 8 hex chars: ${info.id}`);
      assertEq([info.name, info.user_name, info.alive, info.cwd], ['agent-1', null, true, s.home], 'name / user_name / alive / cwd');
      ctx.id = info.id;
      const list = await (await request(s, 'GET', '/api/sessions')).json();
      assertEq(list.map((x) => [x.id, x.name]), [[info.id, 'agent-1']], '/api/sessions lists it');
      assertEq(Object.keys(list[0]), SESSION_KEYS, 'list entry keys, in order');
      // A session created without a name gets the next label.
      const other = await (await request(s, 'POST', '/api/sessions', { body: {} })).json();
      assertEq(other.name, 'shell-2', 'default label');
      ctx.other = other.id;
    },
  },
  {
    id: 'A03', title: 'AT-PTY-1: a command runs with no WebSocket ever attached; its output shows in the transcript',
    async run(ctx) {
      const { s, id } = ctx;
      const target = { session: id, expected_session: id, expected_name: 'agent-1' };
      for (const [fields, status] of [[{ session: id }, 400], [{ ...target, expected_session: ctx.other }, 409], [{ ...target, expected_name: 'old' }, 409]]) {
        const denied = await request(s, 'POST', '/api/exec', { body: { ...fields, command: 'exit' } });
        assertEq(denied.status, status, 'AC-9: reject missing or mismatched target');
      }
      const res = await request(s, 'POST', '/api/exec', { body: { ...target, command: AGENT_COMMAND } });
      assertEq(res.status, 200, 'status');
      const sent = await res.json();
      assertEq(Object.keys(sent), ['ok', 'session', 'seq'], 'keys, in order');
      assertEq([sent.ok, sent.session], [true, id], 'ok / session');
      assert(Number.isInteger(sent.seq) && sent.seq >= 0, `seq is a non-negative integer: ${sent.seq}`);
      const started = Date.now();
      let last = null;
      const deadline = Date.now() + 30000;
      while (Date.now() < deadline) {
        last = await transcript(s, id);
        if (last.body && last.body.text.includes('atpty1')) break;
        await sleep(200);
      }
      assert(last && last.body && last.body.text.includes('atpty1'),
        `"atpty1" never showed in the transcript: ${JSON.stringify(last && last.body && last.body.text.slice(-300))}`);
      assertEq(Object.keys(last.body), ['session', 'name', 'seq', 'alive', 'text'], 'transcript keys, in order');
      assertEq([last.body.session, last.body.name, last.body.alive], [id, 'agent-1', true], 'session / name / alive');
      assert(!last.body.text.includes('\x1b'), 'the transcript is plain text (no ESC)');
      assert(last.body.seq > sent.seq, `seq advanced: ${sent.seq} -> ${last.body.seq}`);
      ctx.seq = last.body.seq;
      return `output after ${Date.now() - started} ms, seq ${sent.seq} -> ${last.body.seq}`;
    },
  },
  {
    id: 'A04', title: 'transcript: `since` reads what came after that entry; unknown session is 404',
    async run({ s, id }) {
      // Let the shell go quiet, so the position does not move under the check.
      let at = await transcript(s, id);
      for (let i = 0; i < 20; i++) {
        await sleep(500);
        const next = await transcript(s, id);
        if (next.body.seq === at.body.seq) break;
        at = next;
      }
      const all = at.body;
      assertEq((await transcript(s, id, all.seq)).body.text, '', 'nothing after the newest entry');
      assertEq((await transcript(s, id, 0)).body.text, all.text, 'since=0 is everything');
      assertEq((await transcript(s, id, 'abc')).body.text, all.text, 'an unusable since is everything');
      const marker = sh("echo ('si'+'nce'+(4+3))");
      await request(s, 'POST', '/api/exec', { body: { session: id, expected_session: id, expected_name: 'agent-1', command: marker } });
      let tail = null;
      for (let i = 0; i < 100; i++) {
        tail = (await transcript(s, id, all.seq)).body;
        if (tail.text.includes('since7')) break;
        await sleep(200);
      }
      assert(tail.text.includes('since7'), 'the new output is after the remembered position');
      assert(!tail.text.includes('atpty1'), 'what came before the position is not repeated');
      assertEq((await transcript(s, 'deadbeef')).status, 404, 'unknown session');
      assertEq((await request(s, 'GET', '/api/transcript')).status, 404, 'no session parameter');
    },
  },
  {
    id: 'A05', title: 'exec: unknown session 404, malformed body 400, exited session 404, its tab being closed (its transcript still answers)',
    async run({ s, other }) {
      assertEq((await request(s, 'POST', '/api/exec', { body: { session: 'deadbeef', expected_session: 'deadbeef', expected_name: 'missing', command: 'x' } })).status, 404, 'unknown session');
      assertEq((await request(s, 'POST', '/api/exec', { body: '{not json' })).status, 400, 'bad JSON');
      assertEq((await request(s, 'POST', '/api/sessions', { body: '{not json' })).status, 400, 'bad JSON (sessions)');
      assertEq((await request(s, 'POST', '/api/exec', { body: { session: other, expected_session: other, expected_name: 'shell-2', command: 'exit' } })).status, 200, 'exit');
      // The exit closes the tab (BT-003 FR-32): no such session any
      // more for exec. Its transcript still answers (BT-006 FR-23; the
      // details are F01).
      let past = [];
      for (let i = 0; i < 100 && !past.some((x) => x.id === other); i++) {
        past = (await (await request(s, 'GET', '/past-sessions')).json()).sessions;
        if (!past.some((x) => x.id === other)) await sleep(200);
      }
      assert(past.some((x) => x.id === other), 'the session is kept as a past session');
      assertEq((await request(s, 'POST', '/api/exec', { body: { session: other, expected_session: other, expected_name: 'shell-2', command: 'x' } })).status, 404, 'exec into it');
      const view = await transcript(s, other);
      assertEq([view.status, view.body.alive], [200, false], 'the transcript of the session whose shell exited');
      return 'the exit closed the tab: exec 404, the transcript still answers, and the session is a past session';
    },
  },
  {
    id: 'A06', title: 'audit log: API commands are recorded by session label (via=api)',
    async run({ s, id }) {
      // A command sent now is logged after everything A05 did: once its
      // line is there, a refused command would be there too.
      const last = sh("echo ('la'+'st')");
      assertEq((await request(s, 'POST', '/api/exec', { body: { session: id, expected_session: id, expected_name: 'agent-1', command: last } })).status, 200, 'the closing command');
      const got = await pollFor(() => readAudit(s.dir),
        (lines) => lines.some((l) => l.session === 'agent-1' && l.via === 'api' && l.text === AGENT_COMMAND)
          && lines.some((l) => l.session === 'shell-2' && l.via === 'api' && l.text === 'exit')
          && lines.some((l) => l.session === 'agent-1' && l.via === 'api' && l.text === last), 5000);
      assert(got.ok, `missing API lines; the log has: ${JSON.stringify(got.value.map((l) => l.raw)).slice(0, 600)}`);
      for (const l of got.value) assert(AUDIT_LINE.test(l.raw), `not an audit line: ${JSON.stringify(l.raw)}`);
      // The refused commands (unknown / exited session) are not in the log.
      assertEq(got.value.filter((l) => l.via === 'api' && l.text === 'x').length, 0, 'refused commands logged');
    },
  },
];

// --- checks on a server that started from the restore fixture ------------------

const RESTORE_CHECKS = [
  {
    id: 'R01', title: 'restored session is listed with its stored id, label and name',
    async run({ s }) {
      const list = await (await request(s, 'GET', '/sessions')).json();
      assertEq(list.length, 1, 'session count');
      assertEq([list[0].id, list[0].name, list[0].user_name, list[0].created_at, list[0].alive],
        ['c0ffee01', 'shell-7', 'restored-tab', '2026-12-01T09:00:00.000+09:00', true], 'stored fields');
    },
  },
  {
    id: 'R02', title: 'first attach: hello(restored) -> ONE binary replay -> replay_end, in that order',
    async run(ctx) {
      const { s } = ctx;
      // Give the fresh shell time to print its prompt, so that live output
      // exists and could (wrongly) land between replay and replay_end.
      await sleep(2500);
      const c = await wsOpen(s, { session: 'c0ffee01' });
      ctx.first = c;
      await c.waitFor((x) => x.frames.length >= 3);
      assertEq(c.frames.slice(0, 3).map((f) => f.kind), ['text', 'binary', 'text'], 'first three frame kinds');
      const hello = JSON.parse(c.frames[0].data);
      assertEq(Object.keys(hello), HELLO_KEYS, 'hello keys');
      assertEq([hello.id, hello.name, hello.user_name, hello.restored, hello.alive],
        ['c0ffee01', 'shell-7', 'restored-tab', true, true], 'hello fields');
      assertEq(c.frames[2].data, '{"type":"replay_end","restored":true}', 'replay_end text');
      const replay = c.frames[1].data.toString('utf8');
      const expectedHead = RESTORE_HISTORY + '\r\n' + RESTORE_MARKER;
      assertEq(replay.slice(0, expectedHead.length), expectedHead, 'replay starts with history + CRLF + marker');
      ctx.freshShellBytes = replay.length - expectedHead.length;
      return `replay ${c.frames[1].data.length} bytes (${ctx.freshShellBytes} from the fresh shell)`;
    },
  },
  {
    id: 'R03', title: 'the restore marker appears once, on a line of its own',
    async run({ first }) {
      const replay = first.frames[1].data.toString('utf8');
      assertEq(replay.split('--- session restored after restart').length - 1, 1, 'marker count');
      assert(replay.includes('half-typed\r\n' + RESTORE_BOUNDARY + '\r\n\x1b[33m--- session restored'),
        'the half-typed line is completed before the marker');
    },
  },
  {
    id: 'R04', title: 'the restored session has a working fresh shell',
    async run({ first }) {
      await run(first, "echo ('re'+'stored'+(8+1))", 'restored9');
    },
  },
  {
    id: 'R05', title: 'replay_end is sent exactly once: a second attach gets none',
    async run({ s, first }) {
      await first.idle(1500);
      const second = await wsOpen(s, { session: 'c0ffee01' });
      await second.waitFor((x) => x.frames.length >= 2);
      await sleep(1500);
      assertEq(second.frames.map((f) => f.kind), ['text', 'binary'], 'second attach frame kinds');
      assertEq(second.hello().restored, true, 'hello.restored stays true');
      assert(second.output().includes('restored9'), 'replay carries the fresh shell output');
      assertEq(second.count('replay_end'), 0, 'replay_end on the second attach');
      assertEq(first.count('replay_end'), 1, 'replay_end on the first attach, whole connection');
      return 'replay_end total across both attaches: 1';
    },
  },
];

// Run every protocol check. Returns [{ id, title, verdict, detail, expect }].
async function runProtocol(log = console.log) {
  const results = [];
  const groups = [
    { checks: MAIN_CHECKS, opts: {} },
    { checks: RESTORE_CHECKS, opts: { restore: true } },
    { checks: API_CHECKS, opts: { api: true } },
  ];
  for (const { checks, opts } of groups) {
    const s = await startServer(opts);
    try {
      const group = await runChecks(checks, { s }, log);
      results.push(...group);
    } finally {
      await stopServer(s);
    }
  }
  return results;
}

module.exports = { runProtocol, MAIN_CHECKS, RESTORE_CHECKS, API_CHECKS, AUDIT_LINE, RESTORE_BOUNDARY, RESTORE_MARKER, run };

if (require.main === module) {
  runProtocol().then((results) => {
    const bad = results.filter((r) => r.verdict !== r.expect);
    console.log(`protocol:${results.length - bad.length}/${results.length} as expected`);
    process.exit(bad.length ? 1 : 0);
  }).catch((e) => { console.error(e); process.exit(2); });
}

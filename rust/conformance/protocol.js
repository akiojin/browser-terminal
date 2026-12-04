// Protocol checks: the same assertions against whichever server `kind`
// names. The Node server is the reference; a check that fails there means
// the check (or the reference) is wrong, not the Rust server.
//
// What is asserted is the wire: status codes, exact message texts, message
// order and message boundaries (BT-006 FR-6) — not just "it works".
'use strict';

const fs = require('fs');
const os = require('os');
const {
  UI_HTML, JP_TEXT, RESTORE_HISTORY, sleep, startServer, stopServer, request, wsOpen, stripAnsi,
  assert, assertEq, runChecks, judgeIssue73,
} = require('./lib');

const EXIT_NOTE = '\r\n\x1b[33m[process exited]\x1b[0m\r\n';
const RESTORE_BOUNDARY = '\x07\x1b\\\x1b[?2026l\x1b[?1049l\x1b[r';
const RESTORE_MARKER = RESTORE_BOUNDARY +
  '\r\n\x1b[33m--- session restored after restart; the previous shell and its programs ended ---\x1b[0m\r\n';
const HELLO_KEYS = ['type', 'id', 'name', 'user_name', 'machine', 'alive', 'restored', 'cwd'];
const SESSION_KEYS = ['id', 'name', 'user_name', 'created_at', 'alive', 'cwd'];

// Type a command and wait for `expected` to be printed. The command builds
// the expected text from pieces, so the echo of the typed line never
// contains it.
async function run(client, command, expected, timeoutMs = 30000) {
  const from = client.frames.length;
  client.input(command + '\r');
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
    id: 'P03', title: 'GET / without a token is 401 + the token form (perf=1 carried)',
    async run({ s }) {
      let res = await request(s, 'GET', '/', { auth: 'none' });
      assertEq(res.status, 401, 'status');
      assertEq(res.headers.get('content-type'), 'text/html; charset=utf-8', 'content-type');
      const gate = await res.text();
      assert(gate.includes('Access token required.'), 'gate text');
      assert(!gate.includes('name="perf"'), 'no perf field without perf=1');
      res = await request(s, 'GET', '/?perf=1', { auth: 'none' });
      assertEq(res.status, 401, 'status with perf=1');
      const gatePerf = await res.text();
      assert(gatePerf.includes('<input type="hidden" name="perf" value="1">'), 'perf carried as hidden field');
      return `form ${gate.length} bytes`;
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
      assertEq(hello.cwd, os.homedir(), 'cwd');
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
      c.ws.send("echo ('pl'+'ain'+(1+1))\r");
      c.ws.send(Buffer.from("echo ('bin'+'ary'+(2+1))\r", 'utf8'), { binary: true });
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
    // The Node server leaves the console output code page as it finds it
    // (932 on a Japanese system), so this garbles there: the known Issue
    // #73. Only that confirmed garbling is accepted as a known FAIL — see
    // judgeIssue73; a command that does not complete is a plain FAIL.
    async run({ s, c }) {
      const since = (from) => stripAnsi(Buffer.concat(
        c.frames.slice(from).filter((f) => f.kind === 'binary').map((f) => f.data)).toString('utf8'));
      // The precondition first: which code page does this session have?
      let from = c.frames.length;
      c.input("echo ('CP='+[Console]::OutputEncoding.CodePage+';')\r");
      const cp = await c.waitFor(() => { const m = /CP=(\d+);/.exec(since(from)); return m && Number(m[1]); });
      assert(cp, 'the session did not report its console output code page');
      // `cmd /c type` decodes the file with the console OUTPUT code page.
      // The end marker shows that the command completed.
      await c.idle(800);
      from = c.frames.length;
      c.input("cmd /d /c type jp.txt; echo ('EN'+'D73')\r");
      assert(await c.waitFor(() => since(from).includes('END73')), 'the command did not complete');
      const lines = since(from).split(/\r?\n/).map((l) => l.trim());
      const end = lines.indexOf('END73');
      const printed = lines.slice(0, end).filter((l) => l && !l.includes('type jp.txt')).pop();
      assert(printed !== undefined, `no output line before the end marker: ${JSON.stringify(lines)}`);
      return judgeIssue73(s.kind, cp, printed, JP_TEXT);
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
      const framesBefore = c.frames.length;
      const r = await wsOpen(s, { session: id });
      ctx.r = r;
      await r.waitFor((x) => x.frames.length >= 2);
      // Let anything else the server would send arrive on both sockets.
      await sleep(1500);
      await Promise.all([c.idle(800), r.idle(800)]);
      assertEq(r.frames.slice(0, 2).map((f) => f.kind), ['text', 'binary'], 'first two frame kinds');
      const hello = JSON.parse(r.frames[0].data);
      assertEq(Object.keys(hello), HELLO_KEYS, 'hello keys');
      assertEq([hello.id, hello.restored, hello.alive], [id, false, true], 'hello id / restored / alive');
      // The first client was attached from the start, so it holds the whole
      // stream. Whatever the shell printed around the attach, the second
      // client's replay plus its live frames must be exactly that stream:
      // nothing lost, nothing repeated. (Comparing against a snapshot taken
      // before the attach would race with output arriving in between.)
      assert(r.bytes().equals(c.bytes()),
        `replay + live (${r.bytes().length} bytes) is not the stream (${c.bytes().length} bytes)`);
      assert(r.frames.slice(2).every((f) => f.kind === 'binary'), 'only live output follows the replay');
      // The replay is one message: when the shell printed nothing meanwhile
      // (the normal case), the second client has exactly hello + replay.
      const quiet = c.frames.length === framesBefore;
      if (quiet) assertEq(r.frames.length, 2, 'frames on a quiet session');
      assert(r.plain().includes('btRT42') && r.plain().includes(JP_TEXT), 'replay carries the earlier output');
      assertEq(r.count('replay_end'), 0, 'replay_end count');
      return `replay: 1 message, ${r.frames[1].data.length} bytes${quiet ? '' : ' (+ live output during the attach)'}`;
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
    id: 'P18', title: 'shell exit: the exit note ends the stream, session stays listed as exited',
    async run(ctx) {
      const { s, c, id } = ctx;
      c.input('exit\r');
      const seen = await c.waitFor((x) => x.output().includes('[process exited]'), 20000);
      assert(seen, 'no exit note');
      await sleep(1500);
      const last = c.frames[c.frames.length - 1];
      assertEq(last.kind, 'binary', 'last frame kind');
      assertEq(last.data.toString('utf8'), EXIT_NOTE, 'the exit note is the last message, on its own');
      assertEq(c.closed, false, 'socket stays open');
      const list = await (await request(s, 'GET', '/sessions')).json();
      assertEq([list.length, list[0].alive], [1, false], 'still listed, not alive');
      const again = await wsOpen(s, { session: id });
      await again.waitFor((x) => x.frames.length >= 2);
      assertEq(again.hello().alive, false, 'hello.alive on reattach');
      assert(again.output().endsWith(EXIT_NOTE), 'replay ends with the exit note');
      ctx.again = again;
      // What precedes the note is implementation detail worth reporting:
      // direct ConPTY delivers the 19-byte tail node-pty drops (spike S5).
      const before = c.bytes().subarray(0, c.bytes().length - Buffer.byteLength(EXIT_NOTE));
      const tail = before.subarray(Math.max(0, before.length - 19)).toString('utf8');
      return `19 bytes before the note: ${JSON.stringify(tail)}`;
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

// Run every protocol check against `kind`. Returns [{ id, title, verdict, detail, expect }].
async function runProtocol(kind, log = console.log) {
  const results = [];
  const groups = [
    { checks: MAIN_CHECKS, opts: {} },
    { checks: RESTORE_CHECKS, opts: { restore: true } },
  ];
  for (const { checks, opts } of groups) {
    const s = await startServer(kind, opts);
    try {
      const group = await runChecks(checks, { s }, log);
      results.push(...group);
    } finally {
      await stopServer(s);
    }
  }
  return results;
}

module.exports = { runProtocol, MAIN_CHECKS, RESTORE_CHECKS };

if (require.main === module) {
  const kind = process.argv[2] || 'rust';
  runProtocol(kind).then((results) => {
    const bad = results.filter((r) => r.verdict !== r.expect);
    console.log(`${kind}: ${results.length - bad.length}/${results.length} as expected`);
    process.exit(bad.length ? 1 : 0);
  }).catch((e) => { console.error(e); process.exit(2); });
}

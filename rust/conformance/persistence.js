// Persistence and restore, against the REAL store path: the server's own
// sessions.json in its (temp) config directory, across real restarts
// (BT-003 AC-1, AC-3, AC-4; BT-008 FR-15).
//
// A restart here is a kill and a new process on the same directory. The
// kill is hard (TerminateProcess on Windows): no shutdown code runs, so
// what the next start finds is what the server saved while it ran.
//
// Per server:   first run -> restart -> corrupt store with a backup ->
//               corrupt store without one.
// Across both:  the store written by one implementation is restored and
//               saved again by the other, then restored by the first
//               (Node -> Rust -> Node, and the reverse).
'use strict';

const fs = require('fs');
const path = require('path');
const {
  sleep, startServer, stopServer, request, wsOpen, assert, assertEq, runChecks,
  readStore, readAudit, pollFor, restoreFixture, sh,
} = require('./lib');
const { AUDIT_LINE, RESTORE_BOUNDARY, run } = require('./protocol');

const STORE_KEYS = ['id', 'name', 'user_name', 'cwd', 'created_at', 'alive', 'scrollback'];
const MARKER_TEXT = '--- session restored after restart';
const QUARANTINE_NAME = /^sessions\.json\.corrupt-\d{4}-\d\d-\d\dT\d\d-\d\d-\d\d-\d{3}Z$/;
const GARBAGE = Buffer.from('{ "version": 1, "sessions": [ this is not JSON \u0000ÿ', 'latin1');

const count = (text, needle) => text.split(needle).length - 1;
const files = (dir) => fs.readdirSync(dir).sort();
const storeFiles = (dir) => files(dir).filter((f) => f.startsWith('sessions.json'));
const quarantined = (dir) => files(dir).filter((f) => f.startsWith('sessions.json.corrupt-'));

// Stop the server of `ctx` and start it again on the same directory.
// `between` runs while it is down (to plant a store).
async function restart(ctx, between) {
  const { kind, dir, port } = ctx.s;
  await stopServer(ctx.s, { keep: true });
  if (between) between(dir);
  ctx.s = await startServer(kind, { dir, port });
  return ctx.s;
}

// "503, 503, 200" -> "503 x2, then 200"
function startupNote(s) {
  const waits = s.startup.statuses.filter((x) => x !== 200).length;
  return waits ? `503 x${waits}, then 200` : '200 at once';
}

function assertStartup(s, expectedIds, what) {
  assert(s.startup.statuses.every((x) => x === 200 || x === 503),
    `/sessions answered something other than 503 or 200 while starting: ${s.startup.statuses.join(',')}`);
  // The FIRST 200 already holds every restored session: a tab that saw a
  // shorter list would drop the sessions it holds (BT-003 FR-12).
  assertEq(s.startup.firstList.map((x) => x.id).sort(), [...expectedIds].sort(), `${what}: the first list /sessions served`);
}

const CHECKS = [
  {
    id: 'X01', title: 'sessions are saved as they change: created, output, renamed, exited (Rust: the exit closes the tab — a past session), killed',
    async run(ctx) {
      const { s } = ctx;
      const a = await wsOpen(s, { session: 'new' });
      await a.waitFor((x) => x.hello());
      await run(a, "echo ('per'+'sist'+(20+1))", 'persist21');
      assertEq((await request(s, 'PATCH', `/sessions/${a.hello().id}`, { body: { name: 'kept-name' } })).status, 200, 'rename');
      const b = await wsOpen(s, { session: 'new' });
      await b.waitFor((x) => x.hello());
      b.input('exit\r');
      assert(await b.waitFor((x) => x.output().includes('[process exited]'), 20000), 'the second session exited');
      const c = await wsOpen(s, { session: 'new' });
      await c.waitFor((x) => x.hello());
      assertEq((await request(s, 'DELETE', `/sessions/${c.hello().id}`)).status, 200, 'kill the third session');
      ctx.a = a.hello().id;
      ctx.b = b.hello().id;
      ctx.listed = await (await request(s, 'GET', '/sessions')).json();

      // Everything above is on disk without the server being stopped.
      const find = (st, id) => st.sessions.find((r) => r.id === id);
      if (s.kind === 'rust') {
        // BT-003 FR-32: the shell that exited closed its tab. The open
        // tabs hold the live session only; the exited one is a past
        // session, with its exit note.
        const got = await pollFor(() => readStore(s.dir), (st) => {
          const ra = find(st, ctx.a);
          return st.sessions.length === 1 && ra && ra.user_name === 'kept-name' &&
            ra.bytes.toString('utf8').includes('persist21') && (st.store.past_sessions || []).some((r) => r.id === ctx.b);
        }, 15000);
        assert(got.ok, `the store never showed the expected state: ${got.value ? got.value.text.slice(0, 400) : 'unreadable'}`);
        const { text, store, sessions } = got.value;
        assertEq(Object.keys(store), ['version', 'sessions', 'past_sessions'], 'top-level keys, in order');
        assertEq(store.version, 1, 'format version');
        assert(text.startsWith('{\n  "version": 1,\n  "sessions": [\n    {\n      "id": "') && text.endsWith('\n}\n'),
          `layout: ${JSON.stringify(text.slice(0, 60))} … ${JSON.stringify(text.slice(-8))}`);
        for (const r of store.sessions) assertEq(Object.keys(r), STORE_KEYS, 'record keys, in order');
        const ra = find({ sessions }, ctx.a);
        const la = ctx.listed.find((x) => x.id === ctx.a);
        assertEq([ra.name, ra.user_name, ra.created_at, ra.alive, ra.cwd], ['shell-1', 'kept-name', la.created_at, true, la.cwd],
          'the live session as stored');
        assertEq(ctx.listed.map((x) => x.id), [ctx.a], 'the sessions the server lists');
        assertEq(store.past_sessions.map((r) => [r.id, r.name]), [[ctx.b, 'shell-2']], 'the past sessions as stored (the killed one is not kept)');
        ctx.pastB = store.past_sessions[0];
        assert(Buffer.from(ctx.pastB.scrollback, 'base64').toString('utf8').includes('[process exited]'), 'the past session keeps its exit note');
        const closed = await pollFor(() => readAudit(s.dir),
          (lines) => lines.some((l) => l.session === 'shell-2' && l.via === 'server' && l.text === `tab closed: the shell exited (${ctx.b})`), 5000);
        assert(closed.ok, 'the audit log does not say that the exit closed the tab');
        ctx.clients = [a, b];
        return `1 open tab, 1 past session, ${text.length} bytes`;
      }
      const got = await pollFor(() => readStore(s.dir), (st) => {
        const [ra, rb] = [find(st, ctx.a), find(st, ctx.b)];
        return st.sessions.length === 2 && ra && rb && ra.user_name === 'kept-name' &&
          ra.bytes.toString('utf8').includes('persist21') && rb.alive === false;
      }, 15000);
      assert(got.ok, `the store never showed the expected state: ${got.value
        ? JSON.stringify(got.value.sessions.map((r) => ({ id: r.id, name: r.name, user_name: r.user_name, alive: r.alive, bytes: r.bytes.length })))
        : 'unreadable'}`);
      const { text, store, sessions } = got.value;
      // The file format (BT-003 FR-2, FR-4): version 1, the record fields
      // in order, two-space JSON with a final newline.
      assertEq(Object.keys(store), ['version', 'sessions'], 'top-level keys, in order');
      assertEq(store.version, 1, 'format version');
      assert(text.startsWith('{\n  "version": 1,\n  "sessions": [\n    {\n      "id": "') && text.endsWith('\n}\n'),
        `layout: ${JSON.stringify(text.slice(0, 60))} … ${JSON.stringify(text.slice(-8))}`);
      for (const r of store.sessions) assertEq(Object.keys(r), STORE_KEYS, 'record keys, in order');
      const [ra, rb] = [find({ sessions }, ctx.a), find({ sessions }, ctx.b)];
      const la = ctx.listed.find((x) => x.id === ctx.a);
      assertEq([ra.name, ra.user_name, ra.created_at, ra.alive, ra.cwd], ['shell-1', 'kept-name', la.created_at, true, la.cwd],
        'the live session as stored');
      assertEq([rb.name, rb.user_name, rb.alive], ['shell-2', null, false], 'the exited session as stored');
      assert(rb.bytes.toString('utf8').includes('[process exited]'), 'the exited session keeps its exit note');
      ctx.clients = [a, b];
      return `2 sessions, ${text.length} bytes`;
    },
  },
  {
    id: 'X02', title: 'a save is atomic and keeps the previous generation: sessions.json.bak, no tmp file left',
    async run(ctx) {
      const { s } = ctx;
      await sleep(1500); // past the save timer: nothing is in flight
      const before = fs.readFileSync(path.join(s.dir, 'sessions.json'));
      // One more save, with different content: a rename.
      assertEq((await request(s, 'PATCH', `/sessions/${ctx.a}`, { body: { name: 'kept-name-2' } })).status, 200, 'rename');
      const saved = await pollFor(() => readStore(s.dir),
        (st) => st.sessions.some((r) => r.id === ctx.a && r.user_name === 'kept-name-2'), 15000);
      assert(saved.ok, 'the rename was not saved');
      await sleep(300);
      // The backup is the generation that save replaced — not a copy of
      // the new one, not something older.
      const bak = fs.readFileSync(path.join(s.dir, 'sessions.json.bak'));
      assert(bak.equals(before), `sessions.json.bak (${bak.length} bytes) is not the previous sessions.json (${before.length} bytes)`);
      assert(!bak.equals(fs.readFileSync(path.join(s.dir, 'sessions.json'))), 'the backup differs from the current store');
      assertEq(storeFiles(s.dir), ['sessions.json', 'sessions.json.bak'], 'store files in the config directory');
      ctx.listed = await (await request(s, 'GET', '/sessions')).json();
    },
  },
  {
    id: 'X03', title: 'restart: /sessions waits (503) or answers the whole restored list — the same ids, names, exited stays exited',
    async run(ctx) {
      // The Rust server no longer leaves an exited tab among the open tabs
      // (BT-003 FR-32), but a store can hold one: the Node server's, an
      // earlier version's. Plant it while the server is down — the exited
      // session of X01, as an open tab the way those stores record it —
      // so the checks that follow see the same store on both servers.
      const plant = ctx.s.kind !== 'rust' ? null : (dir) => {
        const file = path.join(dir, 'sessions.json');
        const store = JSON.parse(fs.readFileSync(file, 'utf8'));
        const { id, name, user_name, cwd, created_at, scrollback } = ctx.pastB;
        store.sessions.push({ id, name, user_name, cwd, created_at, alive: false, scrollback });
        delete store.past_sessions;
        fs.writeFileSync(file, JSON.stringify(store, null, 2) + '\n');
        ctx.listed = [...ctx.listed, { id, name, user_name, created_at }];
      };
      const s = await restart(ctx, plant);
      assertStartup(s, [ctx.a, ctx.b], 'after the restart');
      const list = await (await request(s, 'GET', '/sessions')).json();
      const [before, after] = [ctx.listed, list].map((l) => l.map((x) => [x.id, x.name, x.user_name, x.created_at]));
      assertEq(after, before, 'id / name / user_name / created_at, in list order');
      assertEq(list.map((x) => x.alive), [true, false], 'alive: the live one has a fresh shell, the exited one stays exited');
      assertEq(list[0].cwd, ctx.listed[0].cwd, 'cwd of the live session');
      return startupNote(s);
    },
  },
  {
    id: 'X04', title: 'restored live session: hello(restored) -> ONE binary replay -> replay_end; history, then the marker once on its own line',
    async run(ctx) {
      const { s } = ctx;
      await sleep(2500); // let the fresh shell print, so live output exists before the attach
      const c = await wsOpen(s, { session: ctx.a });
      ctx.live = c;
      await c.waitFor((x) => x.frames.length >= 3);
      assertEq(c.frames.slice(0, 3).map((f) => f.kind), ['text', 'binary', 'text'], 'first three frame kinds');
      const hello = JSON.parse(c.frames[0].data);
      assertEq([hello.id, hello.name, hello.user_name, hello.restored, hello.alive],
        [ctx.a, 'shell-1', 'kept-name-2', true, true], 'hello fields');
      assertEq(c.frames[2].data, '{"type":"replay_end","restored":true}', 'replay_end text');
      const replay = c.frames[1].data.toString('utf8');
      assertEq(count(replay, MARKER_TEXT), 1, 'marker count');
      const at = replay.indexOf(MARKER_TEXT);
      assert(replay.lastIndexOf('persist21', at) >= 0, 'the output of the previous run comes before the marker');
      // On its own line: a line end, the boundary reset, the marker's CRLF.
      assert(replay.includes('\n' + RESTORE_BOUNDARY + '\r\n\x1b[33m' + MARKER_TEXT),
        `the marker is not on a line of its own: ${JSON.stringify(replay.slice(Math.max(0, at - 60), at + 40))}`);
      await run(c, "echo ('aga'+'in'+(20+2))", 'again22');
      return `replay ${c.frames[1].data.length} bytes`;
    },
  },
  {
    id: 'X05', title: 'restored exited session: no shell, hello(alive false, restored), marker once, no replay_end',
    async run(ctx) {
      const { s } = ctx;
      const c = await wsOpen(s, { session: ctx.b });
      await c.waitFor((x) => x.frames.length >= 2);
      await sleep(1500);
      assertEq(c.frames.map((f) => f.kind), ['text', 'binary'], 'frame kinds (nothing live, no replay_end)');
      const hello = c.hello();
      assertEq([hello.id, hello.name, hello.alive, hello.restored], [ctx.b, 'shell-2', false, true], 'hello fields');
      const replay = c.output();
      assertEq(count(replay, MARKER_TEXT), 1, 'marker count');
      assert(replay.indexOf('[process exited]') >= 0 && replay.indexOf('[process exited]') < replay.indexOf(MARKER_TEXT),
        'the exit note of the previous run comes before the marker');
      c.input(sh("echo ('gh'+'ost')") + '\r');
      await sleep(1500);
      assertEq(c.frames.length, 2, 'typing into it produces nothing');
      c.close();
    },
  },
  {
    id: 'X06', title: 'audit log: the restore outcome of every start is recorded (via=server)',
    async run({ s }) {
      const storePath = path.join(s.dir, 'sessions.json');
      const want = `session persistence: restored 2 session(s) from ${storePath}`;
      const got = await pollFor(() => readAudit(s.dir), (lines) => lines.some((l) => l.text === want), 5000);
      // The server's own lines (a session's lines — a tab the exit closed —
      // carry the session's label).
      const server = got.value.filter((l) => l.via === 'server' && l.session === 'server');
      assert(got.ok, `missing "${want}"; server lines: ${JSON.stringify(server.map((l) => l.text))}`);
      assertEq(server.map((l) => [l.session, l.text]), [
        ['server', 'session persistence: no saved sessions to restore'],
        ['server', want],
      ], 'the server lines, in order: first start, then the restart');
      for (const l of got.value) assert(AUDIT_LINE.test(l.raw), `not an audit line: ${JSON.stringify(l.raw)}`);
    },
  },
  {
    id: 'X07', title: 'a second restart restores again: the store the restored server saved is good, one more marker',
    async run(ctx) {
      // The restored server saved the fresh shell's output (X04 typed into it).
      const saved = await pollFor(() => readStore(ctx.s.dir),
        (st) => st.sessions.some((r) => r.id === ctx.a && r.bytes.toString('utf8').includes('again22')), 15000);
      assert(saved.ok, 'the restored server never saved the new output');
      const s = await restart(ctx);
      assertStartup(s, [ctx.a, ctx.b], 'after the second restart');
      const c = await wsOpen(s, { session: ctx.a });
      await c.waitFor((x) => x.frames.length >= 3);
      const replay = c.frames[1].data.toString('utf8');
      const [first, second] = [replay.indexOf('persist21'), replay.indexOf('again22')];
      assert(first >= 0 && second > first, `both runs are in the history, in order (at ${first} and ${second})`);
      assertEq(count(replay, MARKER_TEXT), 2, 'markers: one per restart');
      assertEq(c.count('replay_end'), 1, 'replay_end');
      c.close();
      return startupNote(s);
    },
  },
  {
    id: 'X08', title: 'corrupt store with a backup: quarantined byte for byte, the previous generation is restored, both recorded',
    async run(ctx) {
      const s = await restart(ctx, (dir) => {
        for (const f of storeFiles(dir)) fs.rmSync(path.join(dir, f));
        fs.writeFileSync(path.join(dir, 'sessions.json'), GARBAGE);
        fs.writeFileSync(path.join(dir, 'sessions.json.bak'), restoreFixture());
        fs.rmSync(path.join(dir, 'audit.log'), { force: true });
      });
      assertStartup(s, ['c0ffee01'], 'restored from the backup');
      const list = await (await request(s, 'GET', '/sessions')).json();
      assertEq(list.map((x) => [x.id, x.name, x.user_name, x.alive]), [['c0ffee01', 'shell-7', 'restored-tab', true]], 'sessions');
      const moved = quarantined(s.dir);
      assertEq(moved.length, 1, `quarantined files (${storeFiles(s.dir).join(', ')})`);
      assert(QUARANTINE_NAME.test(moved[0]), `quarantine name: ${moved[0]}`);
      assert(fs.readFileSync(path.join(s.dir, moved[0])).equals(GARBAGE), 'the quarantined file is the corrupt store, byte for byte');
      const want = [
        'session persistence: could not load sessions.json (parse: not valid session data (corrupt JSON or unexpected shape))' +
          `; original preserved at ${moved[0]}`,
        'session persistence: restored 1 session(s) from sessions.json.bak',
      ];
      const got = await pollFor(() => readAudit(s.dir), (lines) => lines.length >= 2, 5000);
      assertEq(got.value.map((l) => [l.session, l.via, l.text]), want.map((t) => ['server', 'server', t]), 'audit log');
      return moved[0];
    },
  },
  {
    id: 'X09', title: 'corrupt store, no backup: quarantined, the server starts empty and saves a fresh store beside it',
    async run(ctx) {
      const s = await restart(ctx, (dir) => {
        for (const f of storeFiles(dir)) fs.rmSync(path.join(dir, f));
        fs.writeFileSync(path.join(dir, 'sessions.json'), GARBAGE);
        fs.rmSync(path.join(dir, 'audit.log'), { force: true });
      });
      assertStartup(s, [], 'nothing to restore');
      const moved = quarantined(s.dir);
      assertEq(moved.length, 1, `quarantined files (${storeFiles(s.dir).join(', ')})`);
      assert(fs.readFileSync(path.join(s.dir, moved[0])).equals(GARBAGE), 'the quarantined file is the corrupt store, byte for byte');
      const got = await pollFor(() => readAudit(s.dir), (lines) => lines.length >= 2, 5000);
      assertEq(got.value.map((l) => l.text), [
        'session persistence: could not load sessions.json (parse: not valid session data (corrupt JSON or unexpected shape))' +
          `; original preserved at ${moved[0]}`,
        'session persistence: restored 0 session(s)',
      ], 'audit log');
      // Service goes on: a new session is saved to a fresh store; the
      // quarantined bytes are not touched.
      const c = await wsOpen(s, { session: 'new' });
      await c.waitFor((x) => x.hello());
      const saved = await pollFor(() => readStore(s.dir), (st) => st.sessions.some((r) => r.id === c.hello().id), 15000);
      assert(saved.ok, 'the new session was not saved');
      assert(fs.readFileSync(path.join(s.dir, moved[0])).equals(GARBAGE), 'the quarantined file is still intact');
      c.close();
    },
  },
];

// Run every persistence check against `kind`.
async function runPersistence(kind, log = console.log) {
  const ctx = { s: await startServer(kind) };
  try {
    return await runChecks(CHECKS, ctx, log);
  } finally {
    for (const c of ctx.clients || []) c.close();
    if (ctx.live) ctx.live.close();
    await stopServer(ctx.s);
  }
}

// --- the store across implementations -----------------------------------------

// One hop of a round trip: start `kind` on `dir`, check that the sessions
// of every earlier hop are there, add this hop's output, wait for it to be
// on disk, stop. Returns what the next hop needs.
async function hop(kind, state, n) {
  const s = await startServer(kind, state.dir ? { dir: state.dir, port: state.port } : {});
  try {
    Object.assign(state, { dir: s.dir, port: s.port });
    let c;
    if (n === 0) {
      c = await wsOpen(s, { session: 'new' });
      await c.waitFor((x) => x.hello());
      state.id = c.hello().id;
      state.created_at = (await (await request(s, 'GET', '/sessions')).json())[0].created_at;
      assertEq((await request(s, 'PATCH', `/sessions/${state.id}`, { body: { name: 'round-trip' } })).status, 200, 'rename');
    } else {
      assertEq(s.startup.firstList.map((x) => [x.id, x.name, x.user_name, x.created_at, x.alive]),
        [[state.id, 'shell-1', 'round-trip', state.created_at, true]], `hop ${n} (${kind}): the restored list`);
      c = await wsOpen(s, { session: state.id });
      await c.waitFor((x) => x.frames.length >= 3);
      assertEq(c.frames.slice(0, 3).map((f) => f.kind), ['text', 'binary', 'text'], `hop ${n} (${kind}): attach frames`);
      const replay = c.frames[1].data.toString('utf8');
      assertEq(count(replay, MARKER_TEXT), n, `hop ${n} (${kind}): markers in the replay (one per restart)`);
      let from = 0;
      for (let k = 0; k < n; k++) {
        const at = replay.indexOf(`trip${(k + 1) * 11}`, from);
        assert(at >= 0, `hop ${n} (${kind}): the output of hop ${k} is missing or out of order`);
        from = at;
      }
    }
    const token = `trip${(n + 1) * 11}`;
    await run(c, `echo ('tr'+'ip'+(${n + 1}*11))`, token);
    const saved = await pollFor(() => readStore(s.dir),
      (st) => st.sessions.some((r) => r.id === state.id && r.user_name === 'round-trip' && r.bytes.toString('utf8').includes(token)), 15000);
    assert(saved.ok, `hop ${n} (${kind}): the output was never saved`);
    c.close();
  } finally {
    await stopServer(s, { keep: true });
  }
}

// `order`: e.g. ['node', 'rust', 'node']. Returns one result row.
async function runRoundTrip(id, order, log = console.log) {
  const title = `store round trip ${order.join(' -> ')}: each start restores what the one before saved`;
  const state = { dir: null, port: null };
  const check = { id, title, run: async () => { for (const [n, kind] of order.entries()) await hop(kind, state, n); } };
  try {
    return (await runChecks([check], {}, log))[0];
  } finally {
    if (state.dir) {
      for (let i = 0; i < 20; i++) {
        try { fs.rmSync(state.dir, { recursive: true, force: true }); break; } catch (_) { await sleep(250); }
      }
    }
  }
}

// --- a store with past sessions, read by a server that knows none -------------

// BT-003 FR-28, AC-14: `past_sessions` is an addition at format version 1.
// A reader that does not know it — the Node server here, standing for any
// reader of the slice-2 format — must still restore every open tab. It
// then saves the store its own way, without the past sessions: that loss
// is the documented price of going back, and it is asserted here so it
// cannot change unnoticed.
async function runPastDowngrade(id, log = console.log) {
  const title = 'a Rust store with a past session, started by the Node server: the open tab is restored; the past session is dropped by that reader';
  const state = { dir: null, port: null };
  const check = {
    id, title,
    async run() {
      // Rust: one tab that stays open, one that is closed.
      let s = await startServer('rust');
      Object.assign(state, { dir: s.dir, port: s.port });
      let open; let closed;
      try {
        const a = await wsOpen(s, { session: 'new' });
        await a.waitFor((x) => x.hello());
        open = a.hello().id;
        await run(a, "echo ('ke'+'pt'+(30+3))", 'kept33');
        const b = await wsOpen(s, { session: 'new' });
        await b.waitFor((x) => x.hello());
        closed = b.hello().id;
        await run(b, "echo ('pa'+'st'+(40+4))", 'past44');
        assertEq((await request(s, 'POST', `/sessions/${closed}/close`)).status, 200, 'close the second tab');
        const saved = await pollFor(() => readStore(s.dir), (st) =>
          (st.store.past_sessions || []).some((r) => r.id === closed) &&
          st.sessions.length === 1 && st.sessions[0].bytes.toString('utf8').includes('kept33'), 15000);
        assert(saved.ok, 'the Rust server never saved the open tab and the past session');
        assertEq(saved.value.store.version, 1, 'format version of the store with past sessions');
        a.close();
      } finally {
        await stopServer(s, { keep: true });
      }

      // Node on the same directory: the open tab, and only it.
      s = await startServer('node', { dir: state.dir, port: state.port });
      try {
        assertEq(s.startup.firstList.map((x) => [x.id, x.name, x.alive]), [[open, 'shell-1', true]], 'the list the Node server restored');
        const c = await wsOpen(s, { session: open });
        await c.waitFor((x) => x.frames.length >= 2);
        const replay = c.frames[1].data.toString('utf8');
        assert(replay.includes('kept33'), 'the restored tab has its history');
        assertEq(count(replay, MARKER_TEXT), 1, 'restore markers');
        await run(c, "echo ('no'+'de'+(50+5))", 'node55');
        const saved = await pollFor(() => readStore(s.dir),
          (st) => st.sessions.some((r) => r.id === open && r.bytes.toString('utf8').includes('node55')), 15000);
        assert(saved.ok, 'the Node server never saved the restored tab');
        assertEq(Object.keys(saved.value.store), ['version', 'sessions'], 'the store as the Node server saves it');
        c.close();
      } finally {
        await stopServer(s, { keep: true });
      }

      // Back on Rust: the tab is still there; the past session is gone.
      s = await startServer('rust', { dir: state.dir, port: state.port });
      try {
        assertEq(s.startup.firstList.map((x) => [x.id, x.name]), [[open, 'shell-1']], 'the list the Rust server restored afterwards');
        assertEq((await (await request(s, 'GET', '/past-sessions')).json()).sessions, [], 'past sessions after the round through the Node server');
      } finally {
        await stopServer(s, { keep: true });
      }
      return `open tab ${open} restored by the Node server; past session ${closed} dropped by it`;
    },
  };
  try {
    return (await runChecks([check], {}, log))[0];
  } finally {
    if (state.dir) {
      for (let i = 0; i < 20; i++) {
        try { fs.rmSync(state.dir, { recursive: true, force: true }); break; } catch (_) { await sleep(250); }
      }
    }
  }
}

module.exports = { runPersistence, runRoundTrip, runPastDowngrade, CHECKS };

if (require.main === module) {
  const kind = process.argv[2] || 'rust';
  runPersistence(kind).then((results) => {
    const bad = results.filter((r) => r.verdict !== r.expect);
    console.log(`${kind}: ${results.length - bad.length}/${results.length} as expected`);
    process.exit(bad.length ? 1 : 0);
  }).catch((e) => { console.error(e); process.exit(2); });
}

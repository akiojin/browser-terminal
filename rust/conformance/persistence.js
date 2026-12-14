// Persistence and restore, against the REAL store path: the server's own
// sessions.json in its (temp) config directory, across real restarts
// (BT-003 AC-1, AC-3, AC-4; BT-008 FR-15).
//
// A restart here is a kill and a new process on the same directory. The
// kill is hard (TerminateProcess on Windows): no shutdown code runs, so
// what the next start finds is what the server saved while it ran.
//
// In order: first run -> restart -> corrupt store with a backup ->
// corrupt store without one.
'use strict';

const fs = require('fs');
const path = require('path');
const {
  sleep, startServer, stopServer, request, wsOpen, assert, assertEq, runChecks,
  readStore, readAudit, pollFor, restoreFixture, sh,
} = require('./lib');
const { AUDIT_LINE, RESTORE_BOUNDARY, run } = require('./protocol');

const STORE_KEYS = ['id', 'name', 'user_name', 'cwd', 'created_at', 'alive', 'scrollback'];
const INDEX_KEYS = ['id', 'name', 'user_name', 'cwd', 'created_at', 'alive', 'history'];
const MARKER_TEXT = '--- session restored after restart';
const MIGRATED_TEXT = 'session persistence: sessions.json (format 1) was read; the sessions are kept in sessions.index.json and history/ from now on, and sessions.json stays as it is';
const QUARANTINE_NAME = /^sessions\.(index\.)?json\.corrupt-\d{4}-\d\d-\d\dT\d\d-\d\d-\d\d-\d{3}Z$/;
const GARBAGE = Buffer.from('{ "version": 1, "sessions": [ this is not JSON \u0000ÿ', 'latin1');

const count = (text, needle) => text.split(needle).length - 1;
const files = (dir) => fs.readdirSync(dir).sort();
// The store's files in the config directory: the index and its backup,
// and a `sessions.json` (format 1) where there is one.
const storeFiles = (dir) => files(dir).filter((f) => f.startsWith('sessions.'));
const quarantined = (dir) => files(dir).filter((f) => /^sessions\.(index\.)?json\.corrupt-/.test(f));
// Take the whole store away: the files, and the histories.
const removeStore = (dir) => {
  for (const f of storeFiles(dir)) fs.rmSync(path.join(dir, f), { recursive: true });
  fs.rmSync(path.join(dir, 'history'), { recursive: true, force: true });
};

// Stop the server of `ctx` and start it again on the same directory.
// `between` runs while it is down (to plant a store).
async function restart(ctx, between) {
  const { dir, port } = ctx.s;
  await stopServer(ctx.s, { keep: true });
  if (between) between(dir);
  ctx.s = await startServer({ dir, port });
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
    id: 'X01', title: 'sessions are saved as they change: created, output, renamed, exited (the exit closes the tab — a past session), killed',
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
      // BT-003 FR-32: the shell that exited closed its tab. The open
      // tabs hold the live session only; the exited one is a past
      // session, with its exit note.
      const got = await pollFor(() => readStore(s.dir), (st) => {
        const ra = find(st, ctx.a);
        return st.sessions.length === 1 && ra && ra.user_name === 'kept-name' &&
          ra.bytes.toString('utf8').includes('persist21') && (st.store.past_sessions || []).some((r) => r.id === ctx.b);
      }, 15000);
      assert(got.ok, `the store never showed the expected state: ${got.value ? got.value.text.slice(0, 400) : 'unreadable'}`);
      const { text, index, store, sessions } = got.value;
      // The index (BT-003 FR-43): version 3 (whole histories, Issue #140), the record fields in order —
      // those of format 1, with where the history is in place of the
      // history — two-space JSON with a final newline. No `sessions.json`
      // was read, and none is written. `tab_order` (BT-003 FR-62, Issue
      // #168): the order of `sessions` is the order of the tabs.
      assertEq(Object.keys(index), ['version', 'migrated_from', 'tab_order', 'groups', 'sessions', 'past_sessions'], 'top-level keys of the index, in order');
      // The groups of the tabs (BT-003 FR-83, FR-85): the default group is always written.
      assertEq(index.groups.map((g) => [g.id, g.name, g.color, g.collapsed, g.last_active]), [['default', 'General', 'grey', false, null]], 'the default group');
      assertEq([index.version, index.migrated_from, index.tab_order], [3, null, true], 'format version; no sessions.json was read; the order is the tabs\'');
      assert(text.startsWith('{\n  "version": 3,\n  "migrated_from": null,\n  "tab_order": true,\n  "groups": [\n    {\n      "id": "default",') && text.endsWith('\n}\n'),
        `layout: ${JSON.stringify(text.slice(0, 80))} … ${JSON.stringify(text.slice(-8))}`);
      for (const r of index.sessions) assertEq(Object.keys(r), INDEX_KEYS, 'record keys of the index, in order');
      assertEq(index.sessions.map((r) => r.history.file), [`open-${ctx.a}.log`], 'the history file of the open tab');
      assertEq(index.past_sessions.map((r) => r.history.file), [`past-${ctx.b}.log`], 'the history file of the past session');
      assert(!fs.existsSync(path.join(s.dir, 'sessions.json')), 'a sessions.json was written');
      // What a check reads of it has the shape of format 1.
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
    },
  },
  {
    id: 'X02', title: 'a save is atomic and keeps the previous generation of the index: sessions.index.json.bak, no tmp file left; a rename writes no history',
    async run(ctx) {
      const { s } = ctx;
      await sleep(1500); // past the save timer: nothing is in flight
      const before = fs.readFileSync(path.join(s.dir, 'sessions.index.json'));
      const historyOf = () => fs.readdirSync(path.join(s.dir, 'history')).sort().map((f) => [f, fs.statSync(path.join(s.dir, 'history', f)).size]);
      // (The files the index names. The file of the session X01 killed
      // is named by nothing: such a file goes with the save after the one
      // that stopped naming it — which may be the rename below.)
      const named = new Set(JSON.parse(before.toString('utf8')).sessions.concat(JSON.parse(before.toString('utf8')).past_sessions || []).map((r) => r.history.file));
      // (Beside each history its marks: where the shell's terminal got
      // its size, at the least — BT-003 FR-53.)
      const histories = historyOf().filter(([f]) => named.has(f.replace(/\.marks$/, '.log')));
      // One more save, with different content: a rename.
      assertEq((await request(s, 'PATCH', `/sessions/${ctx.a}`, { body: { name: 'kept-name-2' } })).status, 200, 'rename');
      const saved = await pollFor(() => readStore(s.dir),
        (st) => st.sessions.some((r) => r.id === ctx.a && r.user_name === 'kept-name-2'), 15000);
      assert(saved.ok, 'the rename was not saved');
      await sleep(300);
      // The backup is the generation that save replaced — not a copy of
      // the new one, not something older.
      const bak = fs.readFileSync(path.join(s.dir, 'sessions.index.json.bak'));
      assert(bak.equals(before), `sessions.index.json.bak (${bak.length} bytes) is not the previous index (${before.length} bytes)`);
      assert(!bak.equals(fs.readFileSync(path.join(s.dir, 'sessions.index.json'))), 'the backup differs from the current index');
      assertEq(storeFiles(s.dir), ['sessions.index.json', 'sessions.index.json.bak'], 'store files in the config directory');
      // The histories: one file per session, nothing temporary — and a
      // save that changed a name wrote none of them (BT-003 NFR-6).
      // After it, nothing else is left: the killed session's file is gone
      // by now at the latest.
      assertEq(historyOf(), histories, 'the history files, with their sizes, before and after the rename');
      assertEq(histories.map(([f]) => f), [`open-${ctx.a}.log`, `open-${ctx.a}.marks`, `past-${ctx.b}.log`, `past-${ctx.b}.marks`], 'the history files');
      ctx.listed = await (await request(s, 'GET', '/sessions')).json();
    },
  },
  {
    id: 'X03', title: 'restart: /sessions waits (503) or answers the whole restored list — the same ids, names, exited stays exited',
    async run(ctx) {
      // The server does not leave an exited tab among the open tabs
      // (BT-003 FR-32), but a store can hold one: the former Node
      // implementation's, an earlier version's. Plant it while the server
      // is down — the exited session of X01, as an open tab the way those
      // stores record it, in a store without `past_sessions` — so the
      // checks that follow restore such a store.
      //
      // It is planted the way such a version leaves it: as a
      // `sessions.json` (format 1), next to the index this server wrote.
      // A `sessions.json` the index does not know is the newer store
      // (BT-003 FR-46): it is what is restored.
      const plant = (dir) => {
        const file = path.join(dir, 'sessions.json');
        const { store } = readStore(dir);
        const { id, name, user_name, cwd, created_at, scrollback } = ctx.pastB;
        store.sessions.push({ id, name, user_name, cwd, created_at, alive: false, scrollback });
        delete store.past_sessions;
        fs.writeFileSync(file, JSON.stringify(store, null, 2) + '\n');
        ctx.planted = fs.readFileSync(file);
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
        ['server', MIGRATED_TEXT],
      ], 'the server lines, in order: first start, then the restart (which read a sessions.json)');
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
      // Saved in the index and the histories: the `sessions.json` that was
      // read is as it was, byte for byte, and has no backup (FR-45). What
      // it replaced was set aside, not deleted (FR-46).
      const untouched = () => {
        assert(fs.readFileSync(path.join(ctx.s.dir, 'sessions.json')).equals(ctx.planted), 'sessions.json was written');
        assert(!fs.existsSync(path.join(ctx.s.dir, 'sessions.json.bak')), 'a sessions.json.bak was written');
      };
      untouched();
      assertEq(saved.value.index.migrated_from.len, ctx.planted.length, 'the index records the sessions.json it was read from');
      const aside = files(ctx.s.dir).filter((f) => f.includes('.stale-'));
      assert(aside.some((f) => f.startsWith('sessions.index.json.stale-')) && aside.some((f) => f.startsWith('history.stale-')),
        `the index and the histories from before were not set aside: ${files(ctx.s.dir).join(', ')}`);
      const s = await restart(ctx);
      untouched();
      assertEq((await pollFor(() => readAudit(s.dir), (lines) => lines.length > 0, 5000)).value.filter((l) => l.text === MIGRATED_TEXT).length, 1,
        'sessions.json is read once: the second restart restores from the index');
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
    id: 'X08', title: 'corrupt sessions.json with a backup (format 1, no index): quarantined byte for byte, the previous generation is restored, both recorded',
    async run(ctx) {
      const s = await restart(ctx, (dir) => {
        removeStore(dir);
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
        MIGRATED_TEXT,
      ];
      const got = await pollFor(() => readAudit(s.dir), (lines) => lines.length >= 3, 5000);
      assertEq(got.value.map((l) => [l.session, l.via, l.text]), want.map((t) => ['server', 'server', t]), 'audit log');
      return moved[0];
    },
  },
  {
    id: 'X09', title: 'corrupt sessions.json, no backup (format 1, no index): quarantined, the server starts empty and saves a fresh store beside it',
    async run(ctx) {
      const s = await restart(ctx, (dir) => {
        removeStore(dir);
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
      ctx.c = c.hello().id;
      c.close();
    },
  },
  {
    id: 'X10', title: 'corrupt index with a backup: quarantined byte for byte, the previous generation of the index is restored with the histories, both recorded',
    async run(ctx) {
      // Two generations of the index: the session of X09, and its rename.
      assertEq((await request(ctx.s, 'PATCH', `/sessions/${ctx.c}`, { body: { name: 'generation-2' } })).status, 200, 'rename');
      const saved = await pollFor(() => readStore(ctx.s.dir), (st) => st.sessions.some((r) => r.id === ctx.c && r.user_name === 'generation-2'), 15000);
      assert(saved.ok, 'the rename was not saved');
      await sleep(1500); // past the save timer
      const s = await restart(ctx, (dir) => {
        fs.writeFileSync(path.join(dir, 'sessions.index.json'), GARBAGE);
        fs.rmSync(path.join(dir, 'audit.log'), { force: true });
      });
      assertStartup(s, [ctx.c], 'restored from the index before');
      const moved = quarantined(s.dir).filter((f) => f.startsWith('sessions.index.json.corrupt-'));
      assertEq(moved.length, 1, `quarantined indexes (${storeFiles(s.dir).join(', ')})`);
      assert(QUARANTINE_NAME.test(moved[0]), `quarantine name: ${moved[0]}`);
      assert(fs.readFileSync(path.join(s.dir, moved[0])).equals(GARBAGE), 'the quarantined file is the corrupt index, byte for byte');
      const got = await pollFor(() => readAudit(s.dir), (lines) => lines.length >= 2, 5000);
      const lines = got.value.map((l) => l.text);
      assertEq(lines.length, 2, `audit lines: ${JSON.stringify(lines)}`);
      assert(lines[0].startsWith('session persistence: could not load sessions.index.json (parse: not a session index (') &&
        lines[0].endsWith(`; original preserved at ${moved[0]}`), `the first audit line: ${lines[0]}`);
      assertEq(lines[1], 'session persistence: restored 1 session(s) from sessions.index.json.bak', 'the second audit line');
      // The history came back with it: the replay holds the marker.
      const c = await wsOpen(s, { session: ctx.c });
      await c.waitFor((x) => x.frames.length >= 2);
      assertEq(count(c.frames[1].data.toString('utf8'), MARKER_TEXT), 1, 'marker count');
      c.close();
      return moved[0];
    },
  },
];

// Run every persistence check.
async function runPersistence(log = console.log) {
  const ctx = { s: await startServer() };
  try {
    return await runChecks(CHECKS, ctx, log);
  } finally {
    for (const c of ctx.clients || []) c.close();
    if (ctx.live) ctx.live.close();
    await stopServer(ctx.s);
  }
}

module.exports = { runPersistence, CHECKS };

if (require.main === module) {
  runPersistence().then((results) => {
    const bad = results.filter((r) => r.verdict !== r.expect);
    console.log(`persistence: ${results.length - bad.length}/${results.length} as expected`);
    process.exit(bad.length ? 1 : 0);
  }).catch((e) => { console.error(e); process.exit(2); });
}

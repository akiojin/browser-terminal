// POSIX-only checks (Linux, macOS): what has no counterpart on Windows.
//
//   - the session shell is a login + interactive shell on a terminal of
//     its own (the Node server's `-l -i`), started in the home directory;
//   - shell resolution: the config's `shell`, else $SHELL;
//   - the cwd follows the shell without OSC 7: it is read back from the OS
//     (the list, the message to attached clients, hello, the store);
//   - the store is readable by its owner only (mode 0600);
//   - what a shell prints right before it exits is not lost;
//   - ending a session ends the shell process;
//   - a shell that cannot be started does not take the server down.
//
// The commands here are bash/sh as they are (no `sh()` translation): the
// suite never runs on Windows.
'use strict';

const fs = require('fs');
const path = require('path');
const {
  LOGIN_MARKER, sleep, startServer, stopServer, request, wsOpen, stripAnsi, assert, assertEq, runChecks,
  readStore, pollFor,
} = require('./lib');

// Type `line` and wait for `expected` to be printed after it. The line
// builds the expected text from pieces, so its echo never contains it.
async function runRaw(client, line, expected, timeoutMs = 30000) {
  const from = client.frames.length;
  const since = () => stripAnsi(Buffer.concat(
    client.frames.slice(from).filter((f) => f.kind === 'binary').map((f) => f.data)).toString('utf8'));
  client.input(line + '\r');
  const seen = await client.waitFor(() => since().includes(expected), timeoutMs);
  assert(seen, `"${expected}" was not printed after: ${line}; got: ${JSON.stringify(since().slice(-400))}`);
}

// Type `line`, which prints `<tag>[value]`; the value.
async function ask(client, line, tag, timeoutMs = 30000) {
  const from = client.frames.length;
  const since = () => stripAnsi(Buffer.concat(
    client.frames.slice(from).filter((f) => f.kind === 'binary').map((f) => f.data)).toString('utf8'));
  const re = new RegExp(`${tag}\\[([^\\]\\r\\n]*)\\]`);
  client.input(line + '\r');
  const hit = await client.waitFor(() => re.exec(since()), timeoutMs);
  assert(hit, `no ${tag}[…] after: ${line}; got: ${JSON.stringify(since().slice(-400))}`);
  return hit[1];
}

function processAlive(pid) {
  try { process.kill(pid, 0); return true; } catch (_) { return false; }
}

const sessions = async (s) => (await request(s, 'GET', '/sessions')).json();
const mode = (file) => (fs.statSync(file).mode & 0o777).toString(8).padStart(3, '0');
const cwdMessages = (client) => client.json().filter((m) => m && m.type === 'cwd');

// --- on a server whose config names /bin/bash -----------------------------------

const MAIN_CHECKS = [
  {
    id: 'O01', title: 'the session shell is a login shell (its profile was read) and interactive',
    async run(ctx) {
      const c = await wsOpen(ctx.s, { session: 'new' });
      ctx.c = c;
      await c.waitFor((x) => x.hello());
      ctx.id = c.hello().id;
      assertEq(await ask(c, 'echo \'LM\'"[$BT_LOGIN_MARKER]"', 'LM'), LOGIN_MARKER, 'what ~/.bash_profile exported');
      assertEq(await ask(c, 'shopt -q login_shell; echo \'LS\'"[$?]"', 'LS'), '0', '`shopt -q login_shell`');
      const flags = await ask(c, 'echo \'FL\'"[$-]"', 'FL');
      assert(flags.includes('i'), `the shell is interactive ($- = ${flags})`);
      return `login shell, $- = ${flags}`;
    },
  },
  {
    id: 'O02', title: 'the shell runs on a terminal of its own, in the home directory, with the size the client set',
    async run({ s, c }) {
      const tty = await ask(c, 'echo \'TT\'"[$(tty)]"', 'TT');
      assert(/^\/dev\/(pts\/\d+|ttys?\d+)$/.test(tty), `stdin is a terminal device: ${tty}`);
      assertEq(await ask(c, 'echo \'PW\'"[$PWD]"', 'PW'), s.home, 'the directory the shell started in');
      assertEq(c.hello().cwd, s.home, 'hello.cwd');
      // At a prompt, not on the way to one (see P10).
      await c.idle(600);
      c.resize(97, 31);
      await sleep(300);
      assertEq(await ask(c, 'echo \'SZ\'"[$(stty size)]"', 'SZ'), '31 97', '`stty size` after a resize');
      // That terminal is the shell's CONTROLLING terminal (what Ctrl+C,
      // job control and the hangup at the end depend on): `ps` names it.
      const controlling = await ask(c, 'echo \'CT\'"[$(ps -o tty= -p $$ | tr -d \' \')]"', 'CT');
      assert(controlling !== '' && !controlling.includes('?') && tty.endsWith(controlling.replace(/^\/dev\//, '')),
        `the controlling terminal of the shell (ps: ${JSON.stringify(controlling)}) is its stdin (${tty})`);
      return `${tty}, controlling terminal ${controlling}`;
    },
  },
  {
    id: 'O03', title: 'cwd without OSC 7: read back from the OS — the list, the message to attached clients, hello, the store',
    async run({ s, c, id }) {
      const probe = path.join(s.dir, 'cwd-probe-日本');
      fs.mkdirSync(probe);
      const before = cwdMessages(c).length;
      await runRaw(c, 'cd "$BT_CONF_DIR"/cwd-probe-日本 && echo \'CD\'\'done\'', 'CDdone');
      assert(!c.output().includes('\x1b]7;'), 'the shell sent OSC 7 (the check is about a shell that does not)');
      // The Node server reads it on Linux as it lists; on macOS a moment later.
      let listed = null;
      const deadline = Date.now() + 15000;
      while (Date.now() < deadline) {
        listed = (await sessions(s)).find((x) => x.id === id);
        if (listed && listed.cwd === probe) break;
        await sleep(250);
      }
      assertEq(listed && listed.cwd, probe, 'cwd in GET /sessions');
      assert(await c.waitFor(() => cwdMessages(c).length > before, 5000), 'no cwd message reached the attached client');
      await sleep(500);
      assertEq(cwdMessages(c).slice(before), [{ type: 'cwd', cwd: probe }], 'the cwd messages (the change, once)');
      const again = await wsOpen(s, { session: id });
      await again.waitFor((x) => x.hello());
      assertEq(again.hello().cwd, probe, 'hello.cwd on a new attach');
      again.close();
      const saved = await pollFor(() => readStore(s.dir), (st) => st.sessions.some((r) => r.id === id && r.cwd === probe), 10000);
      assert(saved.ok, `the store never held the new cwd: ${JSON.stringify(saved.value && saved.value.sessions.map((r) => r.cwd))}`);
      return `cwd ${probe}`;
    },
  },
  {
    id: 'O04', title: 'the store is private to its owner: sessions.json (and its backup) are mode 0600',
    async run({ s }) {
      // A save in progress renames files (the temporary one to the store,
      // the store to its backup): a name listed a moment ago may be gone
      // when it is looked at. That is no finding — list again.
      const found = await pollFor(() => {
        const names = fs.readdirSync(s.dir).filter((f) => f.startsWith('sessions.json')).sort();
        try {
          return names.map((f) => [f, mode(path.join(s.dir, f))]);
        } catch (e) {
          if (e.code === 'ENOENT') return null;
          throw e;
        }
      }, (list) => !!list && list.some(([f]) => f === 'sessions.json'), 10000);
      assert(found.ok, 'no sessions.json in the config directory');
      const modes = found.value;
      for (const [f, m] of modes) assertEq(m, '600', `mode of ${f}`);
      return modes.map(([f, m]) => `${f} ${m}`).join(', ');
    },
  },
  {
    id: 'O05', title: 'ending a session ends the shell process',
    async run({ s, c, id }) {
      const pid = Number(await ask(c, 'echo \'PI\'"[$$]"', 'PI'));
      assert(pid > 1 && processAlive(pid), `the shell (pid ${pid}) is running`);
      assertEq((await request(s, 'DELETE', `/sessions/${id}`)).status, 200, 'DELETE');
      const deadline = Date.now() + 15000;
      while (processAlive(pid) && Date.now() < deadline) await sleep(100);
      assert(!processAlive(pid), `the shell (pid ${pid}) is still running after its session was ended`);
      return `shell pid ${pid} ended`;
    },
  },
  {
    id: 'O06', title: 'what the shell prints right before it exits is not lost',
    async run({ s }) {
      const c = await wsOpen(s, { session: 'new' });
      await c.waitFor((x) => x.hello());
      await runRaw(c, 'echo \'RE\'\'ADY\'', 'READY');
      c.input('printf \'%s\\n\' \'TA\'\'IL-1\' \'TA\'\'IL-2\'; exit\r');
      assert(await c.waitFor((x) => x.output().includes('[process exited]'), 20000), 'no exit note');
      const text = stripAnsi(c.output());
      const [one, two, note] = [text.indexOf('TAIL-1'), text.indexOf('TAIL-2'), text.indexOf('[process exited]')];
      assert(one >= 0 && two > one && note > two, `TAIL-1, TAIL-2, then the exit note — got positions ${one}, ${two}, ${note}`);
      // Leave nothing behind for the next group (the Node server keeps an
      // exited session listed).
      await request(s, 'DELETE', `/sessions/${c.hello().id}`);
      c.close();
    },
  },
];

// --- on a server whose config names no shell ------------------------------------

const ENV_SHELL_CHECKS = [
  {
    id: 'O07', title: 'no `shell` in the config: $SHELL is started, as a login shell',
    async run({ s }) {
      const c = await wsOpen(s, { session: 'new' });
      await c.waitFor((x) => x.hello());
      assertEq(await ask(c, 'echo \'S0\'"[$0]"', 'S0'), '/bin/sh', '$0 of the session shell');
      assertEq(await ask(c, 'echo \'LM\'"[$BT_LOGIN_MARKER]"', 'LM'), LOGIN_MARKER, 'what ~/.profile exported');
      c.close();
    },
  },
];

// --- on a server whose config names a shell that does not exist ------------------

const BAD_SHELL = '/nonexistent/bt-conformance-shell';
const BAD_SHELL_CHECKS = [
  {
    id: 'O08', title: 'a shell that cannot be started: no live session, and the server keeps serving (Rust: a coded error, then close)',
    async run({ s }) {
      const c = await wsOpen(s, { session: 'new' });
      if (s.kind === 'rust') {
        assert(await c.waitFor((x) => x.closed, 10000), 'the socket was not closed');
        assertEq(c.frames.map((f) => f.kind), ['text'], 'frames');
        const err = JSON.parse(c.frames[0].data);
        assertEq([err.type, err.code], ['error', 'session_create_failed'], 'the error');
        assert(typeof err.message === 'string' && err.message.includes(BAD_SHELL), `the message names the shell: ${err.message}`);
        assertEq(await sessions(s), [], 'no session was created');
      } else {
        // The reference keeps a session whose shell never ran (or ended at
        // once); what matters here is that none is alive.
        let list = [];
        const deadline = Date.now() + 10000;
        while (Date.now() < deadline) {
          list = await sessions(s);
          if (list.every((x) => !x.alive)) break;
          await sleep(250);
        }
        assert(list.every((x) => !x.alive), `a session is alive without a shell: ${JSON.stringify(list)}`);
      }
      c.close();
      const res = await request(s, 'GET', '/version');
      assertEq(res.status, 200, '/version after the failed start');
      assertEq((await res.json()).pid, s.child.pid, 'the same server process');
      return s.kind === 'rust' ? 'session_create_failed, socket closed' : 'no live session (reference behaviour)';
    },
  },
];

// Run every POSIX check against `kind`.
async function runPosix(kind, log = console.log) {
  const results = [];
  const groups = [
    { checks: MAIN_CHECKS, opts: {} },
    { checks: ENV_SHELL_CHECKS, opts: { shell: null, envShell: '/bin/sh' } },
    { checks: BAD_SHELL_CHECKS, opts: { shell: BAD_SHELL } },
  ];
  for (const { checks, opts } of groups) {
    const s = await startServer(kind, opts);
    try {
      results.push(...await runChecks(checks, { s }, log));
    } finally {
      await stopServer(s);
    }
  }
  return results;
}

module.exports = { runPosix, MAIN_CHECKS, ENV_SHELL_CHECKS, BAD_SHELL_CHECKS };

if (require.main === module) {
  const kind = process.argv[2] || 'rust';
  runPosix(kind).then((results) => {
    const bad = results.filter((r) => r.verdict !== r.expect);
    console.log(`${kind}: ${results.length - bad.length}/${results.length} as expected`);
    process.exit(bad.length ? 1 : 0);
  }).catch((e) => { console.error(e); process.exit(2); });
}

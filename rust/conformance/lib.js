// Shared plumbing for the conformance harness: start the server on a
// throwaway config directory and a free port, talk to it over HTTP and
// WebSocket, and record verdicts.
//
// Nothing here touches the user's real config directory or port 17337:
// every server gets its own temp dir and `--config`.
'use strict';

const fs = require('fs');
const http = require('http');
const os = require('os');
const path = require('path');
const { spawn, spawnSync } = require('child_process');
const WebSocket = require('ws');

const REPO = path.resolve(__dirname, '..', '..');
const RUST_EXE = path.join(REPO, 'rust', 'target', 'debug',
  process.platform === 'win32' ? 'browser-terminal.exe' : 'browser-terminal');
const UI_HTML = path.join(REPO, 'src', 'ui.html');
const TOKEN = 'conformance-token';
// The session shell differs by platform: PowerShell on Windows, bash on
// POSIX (set in the config, so a run does not depend on the user's shell).
// The checks are written once, in the PowerShell dialect; `sh()` gives the
// same command for the shell the run uses.
const POSIX = process.platform !== 'win32';
const POSIX_SHELL = '/bin/bash';
// What the POSIX shell's profile exports: a session that shows it was
// started as a login shell (`-l`).
const LOGIN_MARKER = 'profile-was-read';
// A prompt, at the start of a rendered row.
const PROMPT_RE = POSIX ? /^bt\$/ : /^PS .*>/;

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function freePort() {
  return new Promise((resolve) => {
    const s = http.createServer();
    s.listen(0, '127.0.0.1', () => { const p = s.address().port; s.close(() => resolve(p)); });
  });
}

// The text both Japanese checks print. jp.txt holds it as UTF-8 bytes.
const JP_TEXT = '日本語 テスト';

// A store in the sessions.json format without `past_sessions` (as the
// former Node implementation wrote it): one live session whose history
// ends mid-line (so the restore marker has to make its own
// line, Issue #59).
const RESTORE_HISTORY = 'PS> echo before-restart\r\nbefore-restart\r\nPS> half-typed';
function restoreFixture() {
  return JSON.stringify({
    version: 1,
    sessions: [{
      id: 'c0ffee01',
      name: 'shell-7',
      user_name: 'restored-tab',
      cwd: null,
      created_at: '2026-12-01T09:00:00.000+09:00',
      alive: true,
      scrollback: Buffer.from(RESTORE_HISTORY, 'utf8').toString('base64'),
    }],
  }, null, 2) + '\n';
}

// The home directory the session shells of a POSIX run get: a login shell
// reads its profile from there, never from the user's own home.
function writePosixHome(home) {
  fs.mkdirSync(home, { recursive: true });
  const profile = [
    `export BT_LOGIN_MARKER=${LOGIN_MARKER}`,
    "PS1='bt$ '",
    'unset PROMPT_COMMAND',
    'unset HISTFILE',
    '',
  ].join('\n');
  // bash reads .bash_profile; a plain sh (dash) reads .profile.
  fs.writeFileSync(path.join(home, '.bash_profile'), profile);
  fs.writeFileSync(path.join(home, '.profile'), profile);
}

// Start the server (the Rust binary, RUST_EXE) on a config directory of
// its own.
//
//   restore  seed a fresh directory with the restore fixture as its
//            sessions.json (the server reads its store at start)
//   api      api_enabled in the config of a fresh directory
//   dir/port start on this directory and port again (a restart): the
//            config and everything else in it are left as they are
//   shell    POSIX: the `shell` of a fresh config; `null` leaves the key
//            out, so the server falls back to $SHELL (`envShell`)
//   envShell POSIX: the SHELL the server is started with
//   config   extra lines for the config of a fresh directory (TOML)
//   rawConfig  the whole config text of a fresh directory, as it is
//   port     with a fresh directory: start on this port (one that is taken, say)
//   prepare  called with the fresh directory before the server starts
//   cwd      the server's working directory (default: the config directory)
//   wait     false: resolve as soon as the process is started, without
//            waiting for it to serve (for checks about the start itself)
//
// Resolves once the server serves its sessions: after the listening line,
// /sessions is polled until it answers 200. A server may answer 503 while
// it restores (BT-003 FR-10); what was seen on the way is kept in
// `startup` — the statuses in order, and the first 200's list — so a
// check can assert that no shorter list was ever served.
async function startServer({
  restore = false, api = false, dir = null, port = null, shell = POSIX_SHELL, envShell = POSIX_SHELL,
  config = [], rawConfig = null, prepare = null, cwd = null, wait = true, executable = RUST_EXE,
} = {}) {
  const fresh = dir === null;
  if (fresh) {
    // The real path: the cwd a server reads back from the OS has no
    // symlink in it (macOS: /var -> /private/var).
    dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'bt-conf-rust-')));
    if (port === null) port = await freePort();
  }
  // Where a new session starts: the user's home on Windows, a home of the
  // run's own on POSIX.
  const home = POSIX ? path.join(dir, 'home') : os.homedir();
  const cfgPath = path.join(dir, 'config.toml');
  if (fresh) {
    fs.writeFileSync(cfgPath, rawConfig !== null ? rawConfig : [
      `port = ${port}`,
      `token = "${TOKEN}"`,
      'bind = "127.0.0.1"',
      `api_enabled = ${api ? 'true' : 'false'}`,
      'tray_enabled = false',
      ...(POSIX && shell ? [`shell = "${shell}"`] : []),
      ...config,
      '',
    ].join('\n'));
    if (POSIX) writePosixHome(home);
    fs.writeFileSync(path.join(dir, 'jp.txt'), JP_TEXT + '\r\n', 'utf8');
    if (restore) fs.writeFileSync(path.join(dir, 'sessions.json'), restoreFixture());
    if (prepare) await prepare(dir);
  }

  // BT_CONF_DIR reaches the session shells through the server's
  // environment, so a check can `cd $env:BT_CONF_DIR` with an ASCII-only
  // command whatever the temp path looks like.
  const env = { ...process.env, BT_NO_TRAY: '1', BT_CONF_DIR: dir };
  if (POSIX) {
    const locale = process.platform === 'darwin' ? 'en_US.UTF-8' : 'C.UTF-8';
    Object.assign(env, {
      HOME: home,
      SHELL: envShell,
      // Japanese has to pass through the shell's line editor.
      LANG: locale,
      LC_ALL: locale,
      TERM: 'xterm-256color',
      BASH_SILENCE_DEPRECATION_WARNING: '1',
    });
    // Nothing of the caller's shell setup reaches the session shells.
    for (const name of ['ENV', 'BASH_ENV', 'PROMPT_COMMAND', 'PS1', 'TERM_PROGRAM', 'XDG_CONFIG_HOME']) delete env[name];
  }
  // windowsHide: with no inherited stdio the server gets a console of its
  // own (CREATE_NO_WINDOW) — the one interruptServer sends Ctrl+C to.
  // (Taken before the process exists: anything it starts is younger.)
  const spawnedAt = Date.now();
  const child = spawn(executable, ['--config', cfgPath], { env, cwd: cwd || dir, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true });
  let out = '';
  child.stdout.on('data', (d) => { out += d; });
  child.stderr.on('data', (d) => { out += d; });
  let exitInfo = null;
  const exited = new Promise((r) => child.on('exit', (code, signal) => { exitInfo = { code, signal }; r(exitInfo); }));
  child.on('error', (e) => { out += `\nspawn error: ${e.message}`; exitInfo = exitInfo || { code: -1 }; });
  const s = {
    dir, port, home, cwd: cwd || dir, token: TOKEN, child, spawnedAt, exited, output: () => out, base: `http://127.0.0.1:${port}`,
    startup: { statuses: [], firstList: null },
    exitInfo: () => exitInfo,
  };
  if (!wait) return s;
  const deadline = Date.now() + 30000;
  while (!out.includes('listening') && !exitInfo && Date.now() < deadline) await sleep(50);
  while (out.includes('listening') && !exitInfo && Date.now() < deadline) {
    // The deadline covers the answer's body too; an answer that stalls or
    // is not a list is a failed attempt, not a hang or a stray exception.
    try {
      const res = await request(s, 'GET', '/sessions', { signal: AbortSignal.timeout(Math.max(1, deadline - Date.now())) });
      s.startup.statuses.push(res.status);
      if (res.status === 200) {
        const list = await res.json();
        if (Array.isArray(list)) { s.startup.firstList = list; break; }
      } else {
        await res.arrayBuffer();
      }
    } catch (_) { /* not accepting yet, or the answer broke off */ }
    await sleep(20);
  }
  if (!s.startup.firstList) {
    try { child.kill('SIGKILL'); } catch (_) { /* gone */ }
    throw new Error(`the server did not start serving sessions (statuses: ${s.startup.statuses.join(',') || 'none'}):\n${out}`);
  }
  return s;
}

// Stop the server the hard way (TerminateProcess on Windows, SIGKILL on
// POSIX: no shutdown code runs, so what is on disk is what the server
// saved while it ran). With `keep`, the config directory stays for a restart.
async function stopServer(s, { keep = false } = {}) {
  try { s.child.kill('SIGKILL'); } catch (_) { /* gone */ }
  await Promise.race([s.exited, sleep(5000)]);
  if (keep) return;
  // The shells die with the server; their handles on the dir go a moment later.
  for (let i = 0; i < 20; i++) {
    try { fs.rmSync(s.dir, { recursive: true, force: true }); return; } catch (_) { await sleep(250); }
  }
}

// Ask the server to stop the way a user does: Ctrl+C on its console
// (Windows), SIGINT elsewhere. Resolves with the exit info once the
// process has ended, or null when it has not ended within `timeoutMs`
// (it is left running: the caller decides). Throws when the Ctrl+C could
// not be delivered at all.
async function interruptServer(s, timeoutMs = 20000, event = 0) {
  if (process.platform === 'win32') {
    const r = spawnSync('powershell.exe',
      ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', path.join(__dirname, 'ctrl-c.ps1'), String(s.child.pid), String(event)],
      { windowsHide: true, encoding: 'utf8', timeout: 30000 });
    // Ctrl+Break (event 1) cannot be ignored: it ends the helper too (0xC000013A).
    if (r.status !== 0 && !(event === 1 && r.status === 0xC000013A)) {
      // The helper finds no console when the server is already on its
      // way out (a second Ctrl+C): that is not a failure to deliver.
      if (await Promise.race([s.exited, sleep(5000).then(() => null)])) return s.exitInfo();
      throw new Error(`Ctrl+C could not be sent to pid ${s.child.pid} (exit ${r.status}): ${r.stderr || r.stdout || r.error}`);
    }
  } else {
    s.child.kill('SIGINT');
  }
  return Promise.race([s.exited, sleep(timeoutMs).then(() => null)]);
}

// A Ctrl+C that is ready BEFORE the process it is meant for exists: the
// helper is started and waits (see ctrl-c.ps1), so `fire(pid)` raises the
// event within a few milliseconds instead of after a PowerShell start.
//
//   const arm = armInterrupt({ count: 2, gapMs: 15 });
//   assert(await arm.armed);
//   … start the server, wait for the moment …
//   const sent = await arm.fire(server.child.pid);
//   // { status, raised: [{ at: <ms since the epoch>, alive: true }, …], output }
//
// `raised` has one entry per event that was raised; `alive` says whether
// the target still existed just before that one. `cancel()` puts an unused
// helper away.
function armInterrupt({ count = 1, gapMs = 0, event = 0 } = {}) {
  if (process.platform !== 'win32') {
    return {
      armed: Promise.resolve(true),
      cancel() {},
      async fire(pid) {
        const raised = [];
        for (let i = 0; i < count; i++) {
          if (i > 0 && gapMs > 0) await sleep(gapMs);
          let alive = true;
          try { process.kill(pid, 0); } catch (_) { alive = false; }
          // Only a signal that was delivered counts as raised.
          try { process.kill(pid, 'SIGINT'); } catch (_) { continue; /* gone */ }
          raised.push({ at: Date.now(), alive });
        }
        return { status: 0, raised, output: '' };
      },
    };
  }
  const trigger = path.join(os.tmpdir(), `bt-conf-ctrlc-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`);
  const child = spawn('powershell.exe',
    ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', path.join(__dirname, 'ctrl-c.ps1'),
      '0', String(event), trigger, String(count), String(gapMs)],
    { windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] });
  let output = '';
  let onData = () => {};
  const take = (d) => { output += d; onData(); };
  child.stdout.on('data', take);
  child.stderr.on('data', take);
  const done = new Promise((resolve) => {
    child.on('error', (e) => { output += `\nspawn error: ${e.message}`; resolve({ status: -1, raised: [], output }); });
    // 'close', not 'exit': only then has all of the helper's output arrived.
    child.on('close', (status) => {
      try { fs.rmSync(trigger, { force: true }); } catch (_) { /* gone */ }
      const raised = [...output.matchAll(/^RAISED (\d+) alive=(True|False)\s*$/gm)].map((m) => ({ at: Number(m[1]), alive: m[2] === 'True' }));
      resolve({ status, raised, output });
    });
  });
  const armed = new Promise((resolve) => {
    onData = () => { if (output.includes('ARMED')) resolve(true); };
    done.then(() => resolve(false));
    setTimeout(() => resolve(output.includes('ARMED')), 60000).unref();
  });
  return {
    armed,
    cancel() { try { child.kill(); } catch (_) { /* gone */ } },
    fire(pid) {
      // Appears whole: written beside, then renamed.
      fs.writeFileSync(`${trigger}.tmp`, String(pid));
      fs.renameSync(`${trigger}.tmp`, trigger);
      return done;
    },
  };
}

// --- the config directory, as a check reads it ---------------------------------

// The sessions in the store, or null while it cannot be read (its files
// are replaced by rename: a reader can catch the moment between the two).
//
// The store is an index and one history file per session (BT-003 FR-43):
// what is returned has the shape of a `sessions.json` (format 1) with the
// same content — `store.sessions[i].scrollback` in base64, `past_sessions`
// where there are any — so that a check reads either the same way. With no
// index, `sessions.json` is what is read (a store nothing has started on
// yet). With a `name`, that file is read, as format 1.
function readStore(dir, name = null) {
  try {
    if (name === null && fs.existsSync(path.join(dir, 'sessions.index.json'))) return readSplitStore(dir);
    const text = fs.readFileSync(path.join(dir, name || 'sessions.json'), 'utf8');
    const store = JSON.parse(text);
    return { text, store, sessions: store.sessions.map((r) => ({ ...r, bytes: Buffer.from(r.scrollback, 'base64') })) };
  } catch (_) {
    return null;
  }
}

// A history file: 16 bytes of header (8 of magic, then the stream offset of
// the first byte that follows, little endian) and the bytes.
//
// What is read of an open tab's file is what the index says a start reads,
// `start..end` (BT-003 FR-43): the history as that save left it. The file
// is appended to before the index is rewritten (FR-44), and a server that
// is running does both while a check reads — what the file holds behind
// `end` is output of a save whose index is not the one that was read.
// (Read to the file's end, a store read between the two held more than the
// history: H01 found 262 169 bytes "saved" under a cap of 262 144.)
function readHistory(dir, ref) {
  const file = fs.readFileSync(path.join(dir, 'history', ref.file));
  if (file.length < 16 || file.subarray(0, 8).toString('latin1') !== 'BTHIST1\n') throw new Error(`${ref.file}: not a history file`);
  const origin = Number(file.readBigUInt64LE(8));
  const skip = 'start' in ref ? Math.min(Math.max(0, ref.start - origin), file.length - 16) : 0;
  const held = 'end' in ref ? Math.min(Math.max(0, ref.end - origin), file.length - 16) : file.length - 16;
  return file.subarray(16 + skip, 16 + Math.max(skip, held));
}

function readSplitStore(dir, indexName = 'sessions.index.json') {
  const text = fs.readFileSync(path.join(dir, indexName), 'utf8');
  const index = JSON.parse(text);
  const record = ({ history, ...rest }) => {
    const bytes = readHistory(dir, history);
    return { ...rest, scrollback: bytes.toString('base64'), bytes };
  };
  const sessions = index.sessions.map(record);
  const plain = ({ bytes, ...rest }) => rest;
  const store = { version: 1, sessions: sessions.map(plain) };
  if (index.past_sessions) store.past_sessions = index.past_sessions.map(record).map(plain);
  return { text, index, store, sessions };
}

// The audit log's lines as { time, session, via, text, raw }.
function readAudit(dir) {
  let text = '';
  try { text = fs.readFileSync(path.join(dir, 'audit.log'), 'utf8'); } catch (_) { /* none yet */ }
  return text.split('\n').filter((l) => l !== '').map((raw) => {
    const [time, session = '', via = '', ...rest] = raw.split('\t');
    return { time, session: session.replace(/^session=/, ''), via: via.replace(/^via=/, ''), text: rest.join('\t'), raw };
  });
}

// The backlog files in a server's config directory: where the server
// keeps what waits for a client that stopped reading (BT-006 FR-25). Each
// server has a directory of its own under backlog/; the paths are relative
// to backlog/.
function backlogFiles(dir) {
  const root = path.join(dir, 'backlog');
  const out = [];
  let names = [];
  try { names = fs.readdirSync(root); } catch (_) { return out; }
  for (const name of names) {
    let files = [];
    try { files = fs.readdirSync(path.join(root, name)); } catch (_) { continue; /* a file, or just gone */ }
    for (const f of files) if (f.endsWith('.backlog')) out.push(path.join(name, f));
  }
  return out;
}

// Their size in bytes, together.
function backlogBytes(dir) {
  let total = 0;
  for (const f of backlogFiles(dir)) {
    try { total += fs.statSync(path.join(dir, 'backlog', f)).size; } catch (_) { /* just gone */ }
  }
  return total;
}

async function pollFor(read, pred, timeoutMs = 15000) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const v = read();
    if (v && pred(v)) return { ok: true, value: v };
    if (Date.now() >= deadline) return { ok: false, value: v };
    await sleep(100);
  }
}

// fetch wrapper. `auth`: 'bearer' | 'bare' | 'query' | 'none' | a literal header value.
function request(s, method, p, { auth = 'bearer', body, headers = {}, signal } = {}) {
  let url = s.base + p;
  const h = { ...headers };
  if (auth === 'bearer') h.Authorization = `Bearer ${s.token}`;
  else if (auth === 'bare') h.Authorization = s.token;
  else if (auth === 'query') url += (p.includes('?') ? '&' : '?') + 'token=' + encodeURIComponent(s.token);
  else if (auth !== 'none') h.Authorization = auth;
  if (body !== undefined) h['Content-Type'] = 'application/json';
  return fetch(url, { method, headers: h, signal, body: body === undefined ? undefined : (typeof body === 'string' ? body : JSON.stringify(body)) });
}

const ESC = '\x1b';
// Strip escape sequences so a check can look for printed text.
function stripAnsi(text) {
  return text
    .replace(/\x1b\][^\x07\x1b]*(\x07|\x1b\\)/g, '')
    .replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, '')
    .replace(/\x1b[()#][0-9A-Za-z]/g, '')
    .replace(/\x1b[=>78cDEHM]/g, '');
}

// A WebSocket client that keeps every frame, in arrival order, with its
// kind — message order and boundaries are what the protocol checks assert.
function wsOpen(s, query, { token = s.token } = {}) {
  return new Promise((resolve) => {
    const q = new URLSearchParams(query || {});
    if (token !== null) q.set('token', token);
    const ws = new WebSocket(`ws://127.0.0.1:${s.port}/ws?${q}`);
    const c = {
      ws,
      frames: [], // { kind: 'text' | 'binary', data: string | Buffer, at: ms }
      opened: false,
      closed: false,
      rejected: null, // HTTP status when the handshake was refused
      lastFrameAt: Date.now(),
      text() { return this.frames.filter((f) => f.kind === 'text').map((f) => f.data); },
      json() { return this.text().map((t) => { try { return JSON.parse(t); } catch (_) { return null; } }); },
      bytes() { return Buffer.concat(this.frames.filter((f) => f.kind === 'binary').map((f) => f.data)); },
      output() { return this.bytes().toString('utf8'); },
      plain() { return stripAnsi(this.output()); },
      count(type) { return this.json().filter((m) => m && m.type === type).length; },
      hello() { return this.json().find((m) => m && m.type === 'session') || null; },
      input(data) { ws.send(JSON.stringify({ type: 'input', data })); },
      resize(cols, rows) { ws.send(JSON.stringify({ type: 'resize', rows, cols })); },
      close() { try { ws.close(); } catch (_) { /* gone */ } },
      // Resolve once `pred(this)` holds; null at the deadline.
      async waitFor(pred, timeoutMs = 20000) {
        const deadline = Date.now() + timeoutMs;
        while (Date.now() < deadline) {
          const v = pred(this);
          if (v) return v;
          await sleep(25);
        }
        return null;
      },
      // Wait until no frame has arrived for `quietMs`.
      async idle(quietMs = 1200, timeoutMs = 30000) {
        const deadline = Date.now() + timeoutMs;
        while (Date.now() < deadline) {
          if (Date.now() - this.lastFrameAt >= quietMs) return true;
          await sleep(50);
        }
        return false;
      },
    };
    ws.on('message', (data, isBinary) => {
      c.lastFrameAt = Date.now();
      c.frames.push(isBinary
        ? { kind: 'binary', data: Buffer.from(data), at: Date.now() }
        : { kind: 'text', data: data.toString('utf8'), at: Date.now() });
    });
    ws.on('open', () => { c.opened = true; resolve(c); });
    ws.on('unexpected-response', (_req, res) => { c.rejected = res.statusCode; c.closed = true; resolve(c); });
    ws.on('close', () => { c.closed = true; resolve(c); });
    ws.on('error', () => { resolve(c); });
  });
}

// --- verdict bookkeeping ------------------------------------------------------

class CheckError extends Error {}
// A failure that is a KNOWN, tracked defect (of the page or of bytes the
// server sends; heavy.js held two, for Issues #80 and #84, both fixed
// since: none is left at present), confirmed by the check
// itself (it saw the bug's own symptom under the bug's own
// precondition). Only this counts as an expected FAIL; a timeout or any
// other failure of the same check does not.
class KnownIssue extends Error {}
// The opposite: the precondition of a known bug held, yet the symptom did
// not show. Reported as an unexpected PASS so the expectation gets revisited.
class UnexpectedPass extends Error {}
function assert(cond, message) { if (!cond) throw new CheckError(message); }
function assertEq(actual, expected, what) {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) throw new CheckError(`${what}: expected ${e}, got ${a}`);
}

// Run `checks` ([{ id, title, run }]) in order against one context. A check
// that throws is a FAIL with the message as its detail. Every result
// carries `expect`: PASS, except where the check itself confirmed a known
// issue (KnownIssue -> FAIL expected) or found one missing (UnexpectedPass).
async function runChecks(checks, ctx, log) {
  const results = [];
  for (const check of checks) {
    let verdict = 'PASS';
    let expect = 'PASS';
    let detail = '';
    try {
      const note = await check.run(ctx);
      if (typeof note === 'string') detail = note;
    } catch (e) {
      if (e instanceof KnownIssue) {
        verdict = 'FAIL'; expect = 'FAIL'; detail = e.message;
      } else if (e instanceof UnexpectedPass) {
        verdict = 'PASS'; expect = 'FAIL'; detail = e.message;
      } else {
        verdict = 'FAIL';
        detail = e instanceof CheckError ? e.message : (e && e.stack ? e.stack : String(e));
      }
    }
    results.push({ id: check.id, title: check.title, verdict, expect, detail });
    const shown = verdict === expect ? (verdict === 'PASS' ? 'PASS' : 'FAIL (known)') : `${verdict} (unexpected)`;
    if (log) log(`  ${shown}  ${check.id} ${check.title}${detail ? ` — ${detail.split('\n')[0]}` : ''}`);
  }
  return results;
}

// Issue #73: UTF-8 bytes printed by a native program (`cmd /c type jp.txt`)
// are decoded with the console OUTPUT code page. The server sets that to
// UTF-8 itself and must always print the text: the session reports code
// page 65001, `type` exits 0 and prints exactly the expected line.
//
// `exec(command, tag, after)` runs, in the session, a begin marker, then
// `command`, then the end marker `<tag>:<$LASTEXITCODE>`, then `after`. It
// returns { printed, exit }: what the command printed — the non-empty
// lines strictly between the two markers, so never the echoed command line
// or a prompt; undefined when it printed nothing — and the exit code. It
// throws when the end marker never shows.
const TYPE_JP = 'cmd /d /c type jp.txt';

// --- one command, two shells ----------------------------------------------------

// Split `a + b + c` at the top-level `+` (not inside quotes or parentheses).
function splitTerms(expr) {
  const terms = [];
  let [depth, quoted, from] = [0, false, 0];
  for (let i = 0; i < expr.length; i++) {
    const ch = expr[i];
    if (ch === "'") quoted = !quoted;
    else if (quoted) continue;
    else if (ch === '(') depth++;
    else if (ch === ')') depth--;
    else if (ch === '+' && depth === 0) { terms.push(expr.slice(from, i).trim()); from = i + 1; }
  }
  terms.push(expr.slice(from).trim());
  return terms;
}

const POSIX_TERMS = {
  '[Console]::WindowWidth': '"$(stty size | cut -d\' \' -f2)"',
  '[Console]::WindowHeight': '"$(stty size | cut -d\' \' -f1)"',
  '$LASTEXITCODE': '$?',
  '$PID': '$$',
  // jp.txt ends in CRLF; the CR must not land inside the printed line.
  '(Get-Content -Encoding utf8 jp.txt)': '"$(tr -d \'\\r\' < jp.txt)"',
};
const POSIX_COMMANDS = {
  exit: 'exit',
  'Get-Content -Encoding utf8 jp.txt': 'cat jp.txt',
  [TYPE_JP]: 'cat jp.txt',
};

// `command` (one simple command of the PowerShell dialect the checks are
// written in) for the shell of this run: itself on Windows, the bash
// equivalent on POSIX. Only the forms the checks use are known; anything
// else throws rather than being typed into the wrong shell.
function sh(command, posix = POSIX) {
  if (!posix) return command;
  if (Object.prototype.hasOwnProperty.call(POSIX_COMMANDS, command)) return POSIX_COMMANDS[command];
  if (/^echo [A-Za-z0-9]+$/.test(command)) return command;
  let m = /^cd \$env:([A-Z_]+)$/.exec(command);
  if (m) return `cd "$${m[1]}"`;
  m = /^echo \((.*)\)$/.exec(command);
  if (m) {
    return 'echo ' + splitTerms(m[1]).map((t) => {
      if (/^'[^']*'$/.test(t)) return t;
      if (/^\(\d+[+*]\d+\)$/.test(t)) return `$(${t})`;
      if (Object.prototype.hasOwnProperty.call(POSIX_TERMS, t)) return POSIX_TERMS[t];
      throw new Error(`no POSIX form for the term ${JSON.stringify(t)} of: ${command}`);
    }).join('');
  }
  throw new Error(`no POSIX form for the command: ${command}`);
}

function markerCommand(command, tag, after, posix = POSIX) {
  // The tags are split so the echoed command line never contains a marker.
  const [a, b] = [tag[0], tag.slice(1)];
  return [
    sh(`echo ('${a}'+'${b}<')`, posix),
    sh(command, posix),
    sh(`echo ('${a}'+'${b}:'+$LASTEXITCODE)`, posix),
    ...(after ? [sh(after, posix)] : []),
  ].join('; ');
}

// The lines of what a session sent (escape sequences taken out already),
// as a terminal would show them: a carriage return alone goes back to the
// start of the row, and what follows is what the row says. A console
// writes one where the typed command filled its row to the last column —
// it is on the next row by itself then, and sends no line feed: the marker
// that follows was read as the end of the command's own line, and the
// check failed with "got undefined" (CI's Windows, now and then).
function streamLines(plain) {
  return String(plain).split('\n').map((l) => l.replace(/\r+$/, '').split('\r').pop().trim());
}

// From the lines of the session (each tag is used once): what was printed
// between the begin marker `<tag><` and the end marker `<tag>:<exit>`, and
// the exit code. null while the end marker is missing.
function readMarked(lines, tag) {
  const re = new RegExp(`^${tag}:(-?\\d*)$`);
  const end = lines.findIndex((l) => re.test(l));
  if (end < 0) return null;
  const begin = lines.lastIndexOf(`${tag}<`, end);
  const exit = re.exec(lines[end])[1];
  const between = begin < 0 ? [] : lines.slice(begin + 1, end).filter((l) => l !== '');
  return { printed: between.length ? between.join('\n') : undefined, exit: exit === '' ? null : Number(exit) };
}

async function checkIssue73(exec, expected, posix = POSIX) {
  // POSIX has no console code page: the bytes reach the terminal as they
  // are. The check is that `cat jp.txt` exits 0 and
  // prints the text.
  if (posix) {
    const { printed, exit } = await exec(TYPE_JP, 'E73');
    assertEq(exit, 0, 'exit code of `cat`');
    assertEq(printed, expected, 'the printed line');
    return `printed: ${printed} (POSIX: no console code page)`;
  }
  const cpLine = (await exec("echo ('CP='+[Console]::OutputEncoding.CodePage)", 'A73')).printed;
  const m = /^CP=(\d+)$/.exec(cpLine || '');
  assert(m, `the session did not report its console output code page (got ${JSON.stringify(cpLine)})`);
  const codePage = Number(m[1]);

  const { printed, exit, stream } = await exec(TYPE_JP, 'E73');
  assertEq(codePage, 65001, 'console output code page of the session');
  assertEq(exit, 0, 'exit code of `type`');
  // (With nothing read between the markers, the failure says what the
  // session sent: this check failed on CI's Windows now and then with
  // "got undefined", and what the stream looked like was not kept.)
  assertEq(printed, expected, stream ? `the printed line (the session sent ${stream})` : 'the printed line');
  return `printed: ${printed} (code page ${codePage})`;
}

module.exports = {
  REPO, RUST_EXE, UI_HTML, TOKEN, ESC, JP_TEXT, POSIX, POSIX_SHELL, LOGIN_MARKER, PROMPT_RE, sh, RESTORE_HISTORY, restoreFixture,
  sleep, startServer, stopServer, interruptServer, armInterrupt, request, wsOpen, stripAnsi, readStore, readSplitStore, readAudit, pollFor, backlogFiles, backlogBytes,
  assert, assertEq, runChecks, CheckError, KnownIssue, UnexpectedPass, checkIssue73, markerCommand, readMarked, streamLines,
};

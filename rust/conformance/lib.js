// Shared plumbing for the conformance harness: start either server on a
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
const { spawn } = require('child_process');
const WebSocket = require('ws');

const REPO = path.resolve(__dirname, '..', '..');
const RUST_EXE = path.join(REPO, 'rust', 'target', 'debug',
  process.platform === 'win32' ? 'browser-terminal.exe' : 'browser-terminal');
const NODE_ENTRY = path.join(REPO, 'src', 'server.js');
const UI_HTML = path.join(REPO, 'src', 'ui.html');
const TOKEN = 'conformance-token';
// The session shell differs by platform: PowerShell on Windows, bash on
// POSIX (set in the config, so a run does not depend on the user's shell).
// The checks are written once, in the PowerShell dialect; `sh()` gives the
// same command for the shell the run uses.
const POSIX = process.platform !== 'win32';
const POSIX_SHELL = '/bin/bash';
// What the POSIX shell's profile exports: a session that shows it was
// started as a login shell (the Node server's `-l`).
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

// A store in the Node server's sessions.json format: one live session
// whose history ends mid-line (so the restore marker has to make its own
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

// Start `kind` ('node' | 'rust') on a config directory of its own.
//
//   restore  seed a fresh directory with the restore fixture as its
//            sessions.json (both servers read their store at start)
//   api      api_enabled in the config of a fresh directory
//   dir/port start on this directory and port again (a restart): the
//            config and everything else in it are left as they are
//   shell    POSIX: the `shell` of a fresh config; `null` leaves the key
//            out, so the server falls back to $SHELL (`envShell`)
//   envShell POSIX: the SHELL the server is started with
//
// Resolves once the server serves its sessions: after the listening line,
// /sessions is polled until it answers 200. A server may answer 503 while
// it restores (BT-003 FR-10); what was seen on the way is kept in
// `startup` — the statuses in order, and the first 200's list — so a
// check can assert that no shorter list was ever served.
async function startServer(kind, {
  restore = false, api = false, dir = null, port = null, shell = POSIX_SHELL, envShell = POSIX_SHELL,
} = {}) {
  const fresh = dir === null;
  if (fresh) {
    // The real path: the cwd a server reads back from the OS has no
    // symlink in it (macOS: /var -> /private/var).
    dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), `bt-conf-${kind}-`)));
    port = await freePort();
  }
  // Where a new session starts: the user's home on Windows, a home of the
  // run's own on POSIX.
  const home = POSIX ? path.join(dir, 'home') : os.homedir();
  const cfgPath = path.join(dir, 'config.toml');
  if (fresh) {
    fs.writeFileSync(cfgPath, [
      `port = ${port}`,
      `token = "${TOKEN}"`,
      'bind = "127.0.0.1"',
      `api_enabled = ${api ? 'true' : 'false'}`,
      'tray_enabled = false',
      ...(POSIX && shell ? [`shell = "${shell}"`] : []),
      '',
    ].join('\n'));
    if (POSIX) writePosixHome(home);
    fs.writeFileSync(path.join(dir, 'jp.txt'), JP_TEXT + '\r\n', 'utf8');
    if (restore) fs.writeFileSync(path.join(dir, 'sessions.json'), restoreFixture());
  }

  const [cmd, args] = kind === 'node'
    ? [process.execPath, [NODE_ENTRY, '--config', cfgPath]]
    : [RUST_EXE, ['--config', cfgPath]];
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
  const child = spawn(cmd, args, { env, cwd: dir, stdio: ['ignore', 'pipe', 'pipe'] });
  let out = '';
  child.stdout.on('data', (d) => { out += d; });
  child.stderr.on('data', (d) => { out += d; });
  let exitInfo = null;
  const exited = new Promise((r) => child.on('exit', (code, signal) => { exitInfo = { code, signal }; r(exitInfo); }));
  child.on('error', (e) => { out += `\nspawn error: ${e.message}`; exitInfo = exitInfo || { code: -1 }; });
  const s = {
    kind, dir, port, home, token: TOKEN, child, exited, output: () => out, base: `http://127.0.0.1:${port}`,
    startup: { statuses: [], firstList: null },
  };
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
    throw new Error(`${kind} server did not start serving sessions (statuses: ${s.startup.statuses.join(',') || 'none'}):\n${out}`);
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

// --- the config directory, as a check reads it ---------------------------------

// The sessions in the store file, or null while it cannot be read (it is
// replaced by rename: a reader can catch the moment between the two).
function readStore(dir, name = 'sessions.json') {
  try {
    const text = fs.readFileSync(path.join(dir, name), 'utf8');
    const store = JSON.parse(text);
    return { text, store, sessions: store.sessions.map((r) => ({ ...r, bytes: Buffer.from(r.scrollback, 'base64') })) };
  } catch (_) {
    return null;
  }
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

// Poll `read()` until `pred(value)` holds; the last value read at the deadline.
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
// A failure that is a KNOWN bug of the reference server, confirmed by the
// check itself (it saw the bug's own symptom under the bug's own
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
// are decoded with the console OUTPUT code page. The Rust server sets that
// to UTF-8 itself and must always print the text. The Node server does
// not: it prints correctly only if something else (a PowerShell profile, a
// UTF-8 system) made the code page 65001, and garbles otherwise.
//
// `exec(command, tag, after)` runs, in the session, a begin marker, then
// `command`, then the end marker `<tag>:<$LASTEXITCODE>`, then `after`. It
// returns { printed, exit }: what the command printed — the non-empty
// lines strictly between the two markers, so never the echoed command line
// or a prompt; undefined when it printed nothing — and the exit code. It
// throws when the end marker never shows (a plain FAIL).
//
// The garbled line counts as the KNOWN issue only when everything else is
// ruled out by the check itself:
//   - the session reported a code page other than 65001 (the precondition),
//   - `type` exited 0 (the file was read; an error message is not mojibake),
//   - the command printed exactly one line, which is not the expected
//     text and is not plain ASCII,
//   - the control: the very same command in the very same session, with
//     only the console output encoding switched to UTF-8, exits 0 and
//     prints the expected text. The code page is then the sole cause.
// Anything else is a plain FAIL.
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

async function checkIssue73(kind, exec, expected, posix = POSIX) {
  // POSIX has no console code page: the bytes reach the terminal as they
  // are, on both servers. The check is that `cat jp.txt` exits 0 and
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

  const { printed, exit } = await exec(TYPE_JP, 'E73');
  if (kind !== 'node') {
    assertEq(codePage, 65001, 'console output code page of the session');
    assertEq(exit, 0, 'exit code of `type`');
    assertEq(printed, expected, 'the printed line');
    return `printed: ${printed} (code page ${codePage})`;
  }
  assertEq(exit, 0, 'exit code of `type` (the file must have been read)');
  if (codePage === 65001) {
    assertEq(printed, expected, 'the printed line (session already at code page 65001)');
    return `printed: ${printed} (code page 65001 without the server's help — #73 not reproducible here)`;
  }
  if (printed === expected) {
    throw new UnexpectedPass(`printed correctly at code page ${codePage}: #73 no longer reproduces`);
  }
  assert(printed !== undefined, '`type` printed nothing');
  assert(!printed.includes('\n') && /[^\x00-\x7f]/.test(printed),
    `not one garbled line: ${JSON.stringify(printed)}`);
  // The control. The encoding is put back afterwards.
  const control = await exec(
    `$e73=[Console]::OutputEncoding; [Console]::OutputEncoding=[System.Text.UTF8Encoding]::new(); ${TYPE_JP}`,
    'C73', '[Console]::OutputEncoding=$e73');
  assertEq(control.exit, 0, 'control: exit code of `type` with UTF-8 console output');
  assertEq(control.printed, expected, 'control: the line printed with UTF-8 console output');
  throw new KnownIssue(`#73 at code page ${codePage}: expected "${expected}", got "${printed}" ` +
    '(exit 0; the same command prints the text once the console output encoding is UTF-8)');
}

module.exports = {
  REPO, RUST_EXE, NODE_ENTRY, UI_HTML, TOKEN, ESC, JP_TEXT, POSIX, POSIX_SHELL, LOGIN_MARKER, PROMPT_RE, sh, RESTORE_HISTORY, restoreFixture,
  sleep, startServer, stopServer, request, wsOpen, stripAnsi, readStore, readAudit, pollFor,
  assert, assertEq, runChecks, CheckError, KnownIssue, UnexpectedPass, checkIssue73, markerCommand, readMarked,
};

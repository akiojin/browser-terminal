// browser-terminal: a tiny local web terminal.
// A local HTTP/WebSocket server spawns real shells on PTYs and serves a
// single-page UI so the shell can be operated from a browser tab.
// Binds to 127.0.0.1 only; every endpoint requires a token.
//
// Node.js implementation (the Rust implementation is preserved on the
// `rust-impl` branch). Behavior mirrors the original server: same routes,
// same config format, same audit log format.

'use strict';

const http = require('http');
const fs = require('fs');
const os = require('os');
const path = require('path');
const crypto = require('crypto');
const { execFileSync, execFile, spawn } = require('child_process');
const { WebSocketServer } = require('ws');
const pty = require('node-pty');
const { parse: parseToml } = require('smol-toml');
const { repairNodePtySpawnHelpers, probePtySpawn } = require('./spawn-helper');
const { createOsc7Tracker, readProcCwd, parseLsofCwd } = require('./cwd');
const { idleTimeoutMs, isIdle, sweepIntervalMs } = require('./idle');
const { trimScrollback } = require('./scrollback');
const {
  sanitizeUserName,
  capPersistScrollback,
  saveStore,
  loadStoreRecovered,
  storePath,
  restoreSuffix,
} = require('./session-store');
const { shellArgs, resolveWindowsShellPath } = require('./shell');

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

const DEFAULT_PORT = 17337;
const DEFAULT_BIND = '127.0.0.1';
const DEFAULT_SCROLLBACK = 256 * 1024;

function defaultConfigPath() {
  let base;
  if (process.platform === 'win32') {
    base = process.env.APPDATA || path.join(os.homedir(), 'AppData', 'Roaming');
  } else if (process.platform === 'darwin') {
    base = path.join(os.homedir(), 'Library', 'Application Support');
  } else {
    base = process.env.XDG_CONFIG_HOME || path.join(os.homedir(), '.config');
  }
  return path.join(base, 'browser-terminal', 'config.toml');
}

function configPathFromArgs() {
  const args = process.argv.slice(2);
  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--config' && i + 1 < args.length) return args[i + 1];
  }
  return null;
}

function generateToken() {
  // Two UUIDs without dashes, as in the original implementation.
  return crypto.randomUUID().replace(/-/g, '') + crypto.randomUUID().replace(/-/g, '');
}

function loadOrCreateConfig(cfgPath) {
  if (fs.existsSync(cfgPath)) {
    const text = fs.readFileSync(cfgPath, 'utf8');
    let raw;
    try {
      raw = parseToml(text);
    } catch (e) {
      throw new Error(`invalid TOML: ${e.message}`);
    }
    const cfg = {
      port: raw.port !== undefined ? raw.port : DEFAULT_PORT,
      token: raw.token !== undefined ? String(raw.token) : '',
      bind: raw.bind !== undefined ? String(raw.bind) : DEFAULT_BIND,
      api_enabled: raw.api_enabled === true,
      tray_enabled: raw.tray_enabled !== undefined ? raw.tray_enabled === true : true,
      persist_sessions: raw.persist_sessions !== undefined ? raw.persist_sessions === true : true,
      machine_label: raw.machine_label !== undefined ? String(raw.machine_label) : undefined,
      shell: raw.shell !== undefined ? String(raw.shell) : undefined,
      scrollback_bytes:
        raw.scrollback_bytes !== undefined ? Number(raw.scrollback_bytes) : DEFAULT_SCROLLBACK,
      audit_log: raw.audit_log !== undefined ? String(raw.audit_log) : undefined,
      idle_timeout_minutes:
        raw.idle_timeout_minutes !== undefined ? Number(raw.idle_timeout_minutes) : 0,
    };
    if (!cfg.token) throw new Error('config has an empty token');
    return { cfg, dir: path.dirname(cfgPath) };
  }

  fs.mkdirSync(path.dirname(cfgPath), { recursive: true });
  const cfg = {
    port: DEFAULT_PORT,
    token: generateToken(),
    bind: DEFAULT_BIND,
    api_enabled: false,
    tray_enabled: true,
    persist_sessions: true,
    machine_label: undefined,
    shell: undefined,
    scrollback_bytes: DEFAULT_SCROLLBACK,
    audit_log: undefined,
    idle_timeout_minutes: 0,
  };
  const lines = [
    `port = ${cfg.port}`,
    `token = "${cfg.token}"`,
    `bind = "${cfg.bind}"`,
    `api_enabled = ${cfg.api_enabled}`,
    `tray_enabled = ${cfg.tray_enabled}`,
    `persist_sessions = ${cfg.persist_sessions}`,
    `scrollback_bytes = ${cfg.scrollback_bytes}`,
    `idle_timeout_minutes = ${cfg.idle_timeout_minutes}`,
    '',
  ];
  fs.writeFileSync(cfgPath, lines.join('\n'), { mode: 0o600 });
  try {
    fs.chmodSync(cfgPath, 0o600);
  } catch (_) {
    /* best effort on non-POSIX platforms */
  }
  console.error(`created config at ${cfgPath}`);
  return { cfg, dir: path.dirname(cfgPath) };
}

// The name this machine goes by in tab titles and the UI header
// (Issue #57): the config's machine_label when set to something
// non-blank, else the OS hostname. With browser-terminal open on
// several machines at once, "shell-2" alone does not say whose
// shell a tab is showing.
function resolveMachineLabel(cfg) {
  const raw = cfg && typeof cfg.machine_label === 'string' ? cfg.machine_label.trim() : '';
  return raw || os.hostname();
}

function machineLabel() {
  return resolveMachineLabel(CONFIG);
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

// Local-time RFC 3339 timestamp, like chrono's Local::now().to_rfc3339().
function nowRfc3339() {
  const d = new Date();
  const pad = (n, w) => String(n).padStart(w === undefined ? 2 : w, '0');
  const offMin = -d.getTimezoneOffset();
  const sign = offMin >= 0 ? '+' : '-';
  const abs = Math.abs(offMin);
  return (
    `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}` +
    `T${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}` +
    `.${pad(d.getMilliseconds(), 3)}${sign}${pad(Math.floor(abs / 60))}:${pad(abs % 60)}`
  );
}

// Strip ANSI escape sequences for the plain-text transcript.
function stripAnsi(input) {
  let out = '';
  const chars = Array.from(input);
  let i = 0;
  while (i < chars.length) {
    const c = chars[i];
    if (c === '\x1b') {
      const next = chars[i + 1];
      if (next === '[') {
        // CSI: consume until a final byte in 0x40..=0x7e
        i += 2;
        while (i < chars.length) {
          const code = chars[i].codePointAt(0);
          i++;
          if (code >= 0x40 && code <= 0x7e) break;
        }
        continue;
      }
      if (next === ']') {
        // OSC: consume until BEL or ESC \
        i += 2;
        let prev = '\0';
        while (i < chars.length) {
          const c2 = chars[i];
          i++;
          if (c2 === '\x07' || (prev === '\x1b' && c2 === '\\')) break;
          prev = c2;
        }
        continue;
      }
      if (next === '(' || next === ')') {
        i += 3; // ESC, the paren, and the charset byte
        continue;
      }
      if (next !== undefined) {
        i += 2;
        continue;
      }
      i += 1;
      continue;
    }
    if (c === '\n' || c === '\r' || c === '\t' || !/\p{Cc}/u.test(c)) {
      out += c;
    }
    i++;
  }
  return out;
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

let CONFIG;
let CONFIG_DIR;
let sweeperTimer = null;
const sessions = new Map();
let sessionCounter = 0;
let auditChain = Promise.resolve();

function audit(sessionName, via, line) {
  const clean = String(line).replace(/[\r\n]/g, ' ');
  const entry = `${nowRfc3339()}\tsession=${sessionName}\tvia=${via}\t${clean}\n`;
  let logPath;
  if (CONFIG.audit_log) {
    logPath = path.isAbsolute(CONFIG.audit_log)
      ? CONFIG.audit_log
      : path.join(CONFIG_DIR, CONFIG.audit_log);
  } else {
    logPath = path.join(CONFIG_DIR, 'audit.log');
  }
  // Serialize appends so concurrent writers cannot interleave lines.
  auditChain = auditChain.then(
    () =>
      new Promise((resolve) => {
        fs.appendFile(logPath, entry, () => resolve());
      })
  );
  return auditChain;
}

// ---------------------------------------------------------------------------
// Session persistence (Issue #44)
// ---------------------------------------------------------------------------
// When persist_sessions is on (the default), the session list — ids,
// labels, user names, cwds and scrollback tails — is mirrored to
// sessions.json in the config dir so a restart restores the workspace.
// Saves happen immediately on structural changes (create, rename,
// kill, exit), debounced on output and cwd drift. During shutdown the
// final snapshot is taken BEFORE the sessions are destroyed, and the
// destroys themselves must not overwrite it with an empty list.

let persistTimer = null;
let shuttingDown = false;
let restoring = false;

function persistenceEnabled() {
  return !!(CONFIG && CONFIG_DIR && CONFIG.persist_sessions !== false);
}

function sessionRecords() {
  return Array.from(sessions.values()).map((s) => ({
    id: s.id,
    name: s.name,
    userName: s.userName || null,
    cwd: currentCwd(s),
    created_at: s.created_at,
    alive: s.alive,
    scrollback: s.scrollback,
  }));
}

function persistNow() {
  if (!persistenceEnabled() || restoring) return;
  try {
    saveStore(storePath(CONFIG_DIR), sessionRecords());
  } catch (e) {
    console.error(`session persistence: save failed: ${e.message}`);
  }
}

function schedulePersist() {
  if (!persistenceEnabled() || restoring) return;
  if (persistTimer) return;
  persistTimer = setTimeout(() => {
    persistTimer = null;
    persistNow();
  }, 1000);
  if (persistTimer.unref) persistTimer.unref();
}

// ---------------------------------------------------------------------------
// Shell selection
// ---------------------------------------------------------------------------

function wherePath(prog) {
  try {
    const out = execFileSync('where', [prog], { encoding: 'utf8' });
    const first = out
      .split(/\r?\n/)
      .map((s) => s.trim())
      .find((s) => s.length > 0);
    return first && fs.existsSync(first) ? first : null;
  } catch (_) {
    return null;
  }
}

function shellCommand() {
  if (process.platform === 'win32') {
    // node-pty cannot spawn a bare "powershell" name on Windows; resolve
    // to an absolute path (see src/shell.js).
    const shell = resolveWindowsShellPath({
      configShell: CONFIG.shell,
      where: wherePath,
      exists: (p) => fs.existsSync(p),
      systemRoot: process.env.SystemRoot,
    });
    return { file: shell, args: shellArgs(process.platform) };
  }
  const shell =
    CONFIG.shell ||
    (process.env.SHELL && process.env.SHELL.length > 0 ? process.env.SHELL : null) ||
    (fs.existsSync('/bin/zsh') ? '/bin/zsh' : '/bin/bash');
  // Login + interactive, so the session picks up login-shell startup
  // files (~/.zprofile, path_helper, Homebrew shellenv) like a desktop
  // terminal does. See src/shell.js.
  return { file: shell, args: shellArgs(process.platform) };
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

function createSession(name, opts) {
  const o = opts || {};
  const restored = o.restored || null; // { scrollback: Buffer, wasAlive: bool }
  sessionCounter += 1;
  const sessionName = name || `shell-${sessionCounter}`;
  // A restored label like shell-7 must not be reissued to a later
  // session, or two tabs would share a label.
  const labelMatch = /^shell-(\d+)$/.exec(sessionName);
  if (labelMatch) sessionCounter = Math.max(sessionCounter, Number(labelMatch[1]));
  const id = o.id || crypto.randomUUID().replace(/-/g, '').slice(0, 8);
  const startCwd = o.cwd || os.homedir();
  const { file, args } = shellCommand();

  let proc = null;
  let alive = false;
  if (!restored || restored.wasAlive) {
    try {
      proc = pty.spawn(file, args, {
        name: 'xterm-256color',
        cols: 80,
        rows: 24,
        cwd: startCwd,
        env: Object.assign({}, process.env, { TERM: 'xterm-256color' }),
      });
      alive = true;
    } catch (e) {
      if (!restored) throw new Error(`spawn shell failed: ${e.message}`);
      // A restored session whose cwd vanished gets one retry in the
      // home dir; if that fails too it restores as an exited entry
      // rather than sinking the whole restore.
      if (startCwd !== os.homedir()) {
        try {
          proc = pty.spawn(file, args, {
            name: 'xterm-256color',
            cols: 80,
            rows: 24,
            cwd: os.homedir(),
            env: Object.assign({}, process.env, { TERM: 'xterm-256color' }),
          });
          alive = true;
        } catch (_) {
          proc = null;
        }
      }
    }
  }

  const session = {
    id,
    name: sessionName,
    userName: o.userName !== undefined ? sanitizeUserName(o.userName) : null,
    created_at: o.created_at || nowRfc3339(),
    alive,
    proc,
    cwd: startCwd,
    cwdCheckedAt: 0,
    lastActivityAt: Date.now(),
    osc7: createOsc7Tracker(),
    scrollback: Buffer.alloc(0),
    transcript: [], // [{seq, text}]
    transcriptBytes: 0,
    seq: 0,
    clients: new Set(), // WebSocket binary senders attached to this session
    controlClients: new Set(), // WebSocket JSON control senders (cwd updates)
    sockets: new Set(), // attached WebSocket objects (closed on destroy)
    restoredPendingSeal: false, // restored with a marker; first attach seals it
    restoredReplay: false, // created from a persisted record: the replay carries a marker
  };

  if (restored && restored.scrollback && restored.scrollback.length > 0) {
    // Replay the persisted history, then mark where the old shell
    // ended: what follows the marker is the fresh shell's output.
    // restoreSuffix completes a half-typed final line first when
    // the persisted stream ends mid-line (Issue #59).
    session.scrollback = capPersistScrollback(
      Buffer.concat([restored.scrollback, restoreSuffix(restored.scrollback)])
    );
    // A live restored session's marker sits at the end of the
    // replay, on the client's grid — where the fresh shell's
    // ConPTY resize repaint (Windows) overwrites it before the
    // user ever sees it (Issue #53). The first attach is told to
    // seal the replay into its scrollback (see handleWs). Exited
    // sessions have no live console and nothing repaints them, so
    // they keep the plain screen view.
    if (session.alive) session.restoredPendingSeal = true;
    // Every attach of this session replays the marker (and, behind
    // an earlier marker, the previous shell's startup clear), so the
    // hello tells the client to guard the replay feed (Issue #53).
    session.restoredReplay = true;
    const plain = stripAnsi(session.scrollback.toString('utf8'));
    if (plain.length > 0) {
      session.seq = 1;
      session.transcript.push({ seq: 1, text: plain });
      session.transcriptBytes = Buffer.byteLength(plain, 'utf8');
    }
  }

  const cap = CONFIG.scrollback_bytes;
  if (proc) {
    proc.onData((data) => {
      session.lastActivityAt = Date.now();
      const oscCwd = session.osc7.feed(data);
      if (oscCwd) setSessionCwd(session, oscCwd);
      const chunk = Buffer.from(data, 'utf8');
      let sb = Buffer.concat([session.scrollback, chunk]);
      if (sb.length > cap) sb = trimScrollback(sb, cap);
      session.scrollback = sb;

      const plain = stripAnsi(data);
      if (plain.length > 0) {
        session.seq += 1;
        session.transcript.push({ seq: session.seq, text: plain });
        session.transcriptBytes += Buffer.byteLength(plain, 'utf8');
        // Keep at most ~4x scrollback of plain text.
        while (session.transcriptBytes > cap * 4 && session.transcript.length > 1) {
          const old = session.transcript.shift();
          session.transcriptBytes -= Buffer.byteLength(old.text, 'utf8');
        }
      }

      for (const send of Array.from(session.clients)) {
        try {
          send(chunk);
        } catch (_) {
          session.clients.delete(send);
        }
      }
      schedulePersist();
    });

    proc.onExit(() => {
      session.alive = false;
      const note = Buffer.from('\r\n\x1b[33m[process exited]\x1b[0m\r\n', 'utf8');
      session.scrollback = Buffer.concat([session.scrollback, note]);
      for (const send of Array.from(session.clients)) {
        try {
          send(note);
        } catch (_) {
          /* ignore */
        }
      }
      persistNow();
    });
  }

  sessions.set(id, session);
  if (!restored) persistNow();
  return session;
}

// Record a new cwd for a session and tell attached UI clients.
function setSessionCwd(session, cwd) {
  if (!cwd || cwd === session.cwd) return;
  session.cwd = cwd;
  schedulePersist();
  const msg = JSON.stringify({ type: 'cwd', cwd });
  for (const send of Array.from(session.controlClients)) {
    try {
      send(msg);
    } catch (_) {
      session.controlClients.delete(send);
    }
  }
}

// The session's current cwd, refreshed from the OS where that is cheap
// (Linux /proc on demand; macOS lsof at most every 2s, async). OSC 7
// updates land in session.cwd directly from the output handler.
function currentCwd(session) {
  if (!session.alive || !session.proc || !session.proc.pid) return session.cwd;
  if (process.platform === 'linux') {
    const cwd = readProcCwd(session.proc.pid);
    if (cwd) setSessionCwd(session, cwd);
  } else if (process.platform === 'darwin') {
    const now = Date.now();
    if (now - session.cwdCheckedAt > 2000) {
      session.cwdCheckedAt = now;
      execFile(
        'lsof',
        ['-a', '-p', String(session.proc.pid), '-d', 'cwd', '-Fn'],
        { timeout: 2000 },
        (err, stdout) => {
          if (err) return;
          const cwd = parseLsofCwd(stdout);
          if (cwd) setSessionCwd(session, cwd);
        }
      );
    }
  }
  return session.cwd;
}

// Remove a session and kill its shell. With a reason, attached clients
// see an explanatory note in the terminal before the exit note.
function destroySession(session, reason) {
  sessions.delete(session.id);
  session.alive = false;
  // A killed session must not come back at the next start. During
  // shutdown the final snapshot is already saved (see close()), and
  // these destroys must not overwrite it.
  if (!shuttingDown) persistNow();
  if (reason) {
    const note = Buffer.from(`\r\n\x1b[33m[session closed: ${reason}]\x1b[0m\r\n`, 'utf8');
    session.scrollback = Buffer.concat([session.scrollback, note]);
    for (const send of Array.from(session.clients)) {
      try {
        send(note);
      } catch (_) {
        /* ignore */
      }
    }
    audit(session.name, 'server', `session closed: ${reason}`);
  }
  // Close attached sockets: a tab left open on a destroyed session would
  // otherwise sit silent forever (its input dropped by feedInput's guard).
  // Closing lets the client's reconnect/recovery path take over.
  for (const sock of Array.from(session.sockets)) {
    try {
      sock.close();
    } catch (_) {
      /* already gone */
    }
  }
  session.sockets.clear();
  try {
    session.proc.kill();
  } catch (_) {
    /* already gone */
  }
}

function sessionInfo(s) {
  return {
    id: s.id,
    name: s.name,
    user_name: s.userName || null,
    created_at: s.created_at,
    alive: s.alive,
    cwd: currentCwd(s),
  };
}

// Set (or clear, with an empty value) a session's user name and tell
// attached UI clients so their tab titles follow immediately.
function renameSession(session, value) {
  session.userName = sanitizeUserName(value);
  const msg = JSON.stringify({ type: 'renamed', user_name: session.userName });
  for (const send of Array.from(session.controlClients)) {
    try {
      send(msg);
    } catch (_) {
      session.controlClients.delete(send);
    }
  }
  persistNow();
  return session;
}

// Recreate the sessions a previous run persisted (Issue #44). Each
// record keeps its id, label, user name and cwd; its scrollback is
// replayed with the restore marker appended, and a fresh shell is
// spawned — the old shell and its programs ended with the old server.
//
// The outcome is ALWAYS recorded in the audit log (Issue #61): the
// console disappears with a detached start (Start-Process / VBS on
// Windows), so the persistent log is the only place a failed or
// partial restore can be diagnosed from after the fact. A store that
// exists but cannot be loaded is quarantined by loadStoreRecovered
// before any save can overwrite it, and the previous generation
// (sessions.json.bak) is restored in its place.
function restoreSessions() {
  if (!persistenceEnabled()) return;
  const file = storePath(CONFIG_DIR);
  const outcome = loadStoreRecovered(file);
  const logOutcome = (line) => {
    console.log(line);
    audit('server', 'server', line);
  };
  if (outcome.failure && outcome.failure.kind !== 'missing') {
    const reason = `session persistence: could not load sessions.json (${outcome.failure.kind}: ${outcome.failure.message})`;
    if (outcome.quarantinedTo) {
      const line = `${reason}; original preserved at ${path.basename(outcome.quarantinedTo)}`;
      console.error(line);
      audit('server', 'server', line);
    } else {
      const line = `${reason}; WARNING: the original file could not be preserved`;
      console.error(line);
      audit('server', 'server', line);
    }
  }
  const records = outcome.records;
  if (!records || records.length === 0) {
    if (outcome.failure && outcome.failure.kind === 'missing') {
      logOutcome('session persistence: no saved sessions to restore');
    } else if (outcome.source === 'backup') {
      logOutcome('session persistence: restored 0 session(s) from sessions.json.bak');
    } else {
      logOutcome('session persistence: restored 0 session(s)');
    }
    return;
  }
  restoring = true;
  let restoredCount = 0;
  for (const r of records) {
    if (sessions.has(r.id)) continue;
    try {
      createSession(r.name, {
        id: r.id,
        userName: r.userName,
        cwd: r.cwd || undefined,
        created_at: r.created_at || undefined,
        restored: { scrollback: r.scrollback, wasAlive: r.alive },
      });
      restoredCount++;
    } catch (e) {
      const line = `session persistence: could not restore ${r.name} (${r.id}): ${e.message}`;
      console.error(line);
      audit('server', 'server', line);
    }
  }
  restoring = false;
  logOutcome(
    `session persistence: restored ${restoredCount} session(s)` +
      (outcome.source === 'backup' ? ' from sessions.json.bak' : ` from ${file}`)
  );
}

function listSessions() {
  return Array.from(sessions.values())
    .map(sessionInfo)
    .sort((a, b) => (a.created_at < b.created_at ? -1 : a.created_at > b.created_at ? 1 : 0));
}

// ---------------------------------------------------------------------------
// Auth
// ---------------------------------------------------------------------------

function authorized(headers, queryToken) {
  const h = headers['authorization'];
  if (typeof h === 'string') {
    if (h === `Bearer ${CONFIG.token}` || h === CONFIG.token) return true;
  }
  if (queryToken !== undefined && queryToken !== null && queryToken === CONFIG.token) {
    return true;
  }
  return false;
}

// The gate form submits via GET to "/", so only fields present in the
// form survive the submit. A request for /?perf=1 must keep perf=1
// across that hop (as a hidden field), or the terminal page loads
// without it and perf measurement never starts. Other query
// parameters are not carried over.
function tokenForm(searchParams) {
  const perfField = searchParams && searchParams.get('perf') === '1'
    ? '<input type="hidden" name="perf" value="1">\n'
    : '';
  return `<!DOCTYPE html>
<html><head><meta charset="utf-8"><title>browser-terminal</title></head>
<body style="font-family:monospace;background:#111;color:#ddd;padding:2em">
<h1>browser-terminal</h1>
<p>Access token required.</p>
<form method="GET" action="/">
${perfField}<label>Token: <input type="password" name="token" size="48"></label>
<button type="submit">Open terminal</button>
</form>
</body></html>`;
}

let UI_HTML = '';
let VERSION = '';

// ---------------------------------------------------------------------------
// HTTP handlers
// ---------------------------------------------------------------------------

function sendJson(res, code, obj) {
  const body = JSON.stringify(obj);
  res.writeHead(code, { 'Content-Type': 'application/json' });
  res.end(body);
}

function sendEmpty(res, code) {
  res.writeHead(code);
  res.end();
}

function readJsonBody(req) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      const text = Buffer.concat(chunks).toString('utf8');
      if (!text) return resolve({});
      try {
        resolve(JSON.parse(text));
      } catch (e) {
        reject(e);
      }
    });
    req.on('error', reject);
  });
}

function apiGuard(req, queryToken, bodyToken) {
  if (!CONFIG.api_enabled) return 404;
  if (!authorized(req.headers, queryToken !== undefined ? queryToken : bodyToken)) return 401;
  return 0;
}

async function handleHttp(req, res) {
  const url = new URL(req.url, 'http://localhost');
  const pathname = url.pathname;
  const queryToken = url.searchParams.has('token') ? url.searchParams.get('token') : undefined;

  // GET / — the UI page (or the token form, with 401, when unauthorized)
  if (req.method === 'GET' && pathname === '/') {
    if (!authorized(req.headers, queryToken)) {
      res.writeHead(401, { 'Content-Type': 'text/html; charset=utf-8' });
      res.end(tokenForm(url.searchParams));
      return;
    }
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
    res.end(UI_HTML);
    return;
  }

  // GET /sessions — list sessions (UI-facing)
  if (req.method === 'GET' && pathname === '/sessions') {
    if (!authorized(req.headers, queryToken)) return sendEmpty(res, 401);
    return sendJson(res, 200, listSessions());
  }

  // GET /version — the running build's version (UI-facing). The tray's
  // update flow compares this against the code on disk to confirm an
  // applied update actually took over. The pid says WHICH process
  // answered (Issue #68): a restart counts as confirmed only when
  // the same pid answers two checks ~10s apart, and the update log
  // records the answering pid at each check.
  if (req.method === 'GET' && pathname === '/version') {
    if (!authorized(req.headers, queryToken)) return sendEmpty(res, 401);
    return sendJson(res, 200, { name: 'browser-terminal', version: VERSION, pid: process.pid });
  }

  // DELETE /sessions/:id — kill a session (UI-facing)
  const killMatch = pathname.match(/^\/sessions\/([^/]+)$/);
  if (req.method === 'DELETE' && killMatch) {
    if (!authorized(req.headers, queryToken)) return sendEmpty(res, 401);
    const id = decodeURIComponent(killMatch[1]);
    const session = sessions.get(id);
    if (!session) return sendEmpty(res, 404);
    destroySession(session);
    return sendJson(res, 200, { ok: true });
  }

  // PATCH /sessions/:id — rename a session (UI-facing). The body is
  // { name: string | null }; the name is sanitized server-side (trim,
  // control chars stripped, 64-char cap) and an empty name clears it.
  const patchMatch = pathname.match(/^\/sessions\/([^/]+)$/);
  if (req.method === 'PATCH' && patchMatch) {
    if (!authorized(req.headers, queryToken)) return sendEmpty(res, 401);
    const id = decodeURIComponent(patchMatch[1]);
    const session = sessions.get(id);
    if (!session) return sendEmpty(res, 404);
    let body;
    try {
      body = await readJsonBody(req);
    } catch (_) {
      return sendEmpty(res, 400);
    }
    if (!body || typeof body !== 'object' || Array.isArray(body)) return sendEmpty(res, 400);
    if (body.name !== undefined && body.name !== null && typeof body.name !== 'string') {
      return sendEmpty(res, 400);
    }
    renameSession(session, body.name === undefined ? null : body.name);
    return sendJson(res, 200, sessionInfo(session));
  }

  // POST /perf — client perf snapshots (the UI sends these only with
  // ?perf=1). Each snapshot is appended as one JSON line to perf.log in
  // the server's working directory, stamped with the server's clock.
  if (req.method === 'POST' && pathname === '/perf') {
    if (!authorized(req.headers, queryToken)) return sendEmpty(res, 401);
    const declared = Number(req.headers['content-length'] || 0);
    if (declared > 64 * 1024) return sendEmpty(res, 413);
    let body;
    try {
      body = await readJsonBody(req);
    } catch (_) {
      return sendEmpty(res, 400);
    }
    if (!body || typeof body !== 'object' || Array.isArray(body)) return sendEmpty(res, 400);
    const line = JSON.stringify(Object.assign({ server_ts: nowRfc3339() }, body)) + '\n';
    try {
      fs.appendFileSync(path.join(process.cwd(), 'perf.log'), line);
    } catch (_) {
      return sendEmpty(res, 500);
    }
    return sendJson(res, 200, { ok: true });
  }

  // ---- Agent API (only when api_enabled = true) ----

  if (req.method === 'GET' && pathname === '/api/sessions') {
    const err = apiGuard(req, queryToken, undefined);
    if (err) return sendEmpty(res, err);
    return sendJson(res, 200, listSessions());
  }

  if (req.method === 'POST' && pathname === '/api/sessions') {
    let body;
    try {
      body = await readJsonBody(req);
    } catch (_) {
      return sendEmpty(res, 400);
    }
    const err = apiGuard(req, undefined, body.token);
    if (err) return sendEmpty(res, err);
    try {
      const s = createSession(body.name || undefined);
      return sendJson(res, 200, {
        id: s.id,
        name: s.name,
        user_name: s.userName || null,
        created_at: s.created_at,
        alive: true,
        cwd: s.cwd,
      });
    } catch (e) {
      return sendJson(res, 500, { error: e.message });
    }
  }

  if (req.method === 'POST' && pathname === '/api/exec') {
    let body;
    try {
      body = await readJsonBody(req);
    } catch (_) {
      return sendEmpty(res, 400);
    }
    const err = apiGuard(req, undefined, body.token);
    if (err) return sendEmpty(res, err);
    const session = sessions.get(body.session);
    if (!session) return sendEmpty(res, 404);
    if (!session.alive) return sendJson(res, 410, { error: 'session has exited' });
    session.lastActivityAt = Date.now();
    audit(session.name, 'api', body.command || '');
    try {
      session.proc.write(String(body.command || '') + '\r');
    } catch (e) {
      return sendJson(res, 500, { error: e.message });
    }
    return sendJson(res, 200, { ok: true, session: session.id, seq: session.seq });
  }

  if (req.method === 'GET' && pathname === '/api/transcript') {
    const err = apiGuard(req, queryToken, undefined);
    if (err) return sendEmpty(res, err);
    const sessionId = url.searchParams.get('session');
    const session = sessionId ? sessions.get(sessionId) : undefined;
    if (!session) return sendEmpty(res, 404);
    const sinceRaw = url.searchParams.get('since');
    const since = sinceRaw !== null && sinceRaw !== '' ? Number(sinceRaw) || 0 : 0;
    const text = session.transcript
      .filter((entry) => entry.seq > since)
      .map((entry) => entry.text)
      .join('');
    return sendJson(res, 200, {
      session: session.id,
      name: session.name,
      seq: session.seq,
      alive: session.alive,
      text,
    });
  }

  return sendEmpty(res, 404);
}

// ---------------------------------------------------------------------------
// WebSocket
// ---------------------------------------------------------------------------

// Write input to the PTY and audit-log completed lines.
function feedInput(session, lineState, data) {
  session.lastActivityAt = Date.now();
  try {
    session.proc.write(data);
  } catch (_) {
    /* session may have exited */
  }
  for (const ch of data) {
    if (ch === '\r' || ch === '\n') {
      if (lineState.buf.length > 0) {
        audit(session.name, 'ws', lineState.buf);
        lineState.buf = '';
      }
    } else if (ch === '\x7f') {
      lineState.buf = Array.from(lineState.buf).slice(0, -1).join('');
    } else if (!/\p{Cc}/u.test(ch)) {
      lineState.buf += ch;
    }
  }
}

function handleWs(ws, req) {
  const url = new URL(req.url, 'http://localhost');
  const sessionParam = url.searchParams.get('session');
  const nameParam = url.searchParams.get('name');

  let session;
  if (sessionParam === null || sessionParam === '' || sessionParam === 'new') {
    try {
      session = createSession(nameParam || undefined);
    } catch (e) {
      ws.send(JSON.stringify({ type: 'error', code: 'session_create_failed', message: e.message }));
      ws.close();
      return;
    }
  } else {
    session = sessions.get(sessionParam);
    if (!session) {
      // The machine-readable code lets the client drop the dead id and
      // fall back to a live session (or a fresh one) instead of retrying
      // the same id forever.
      ws.send(JSON.stringify({ type: 'error', code: 'no_such_session', message: 'no such session' }));
      ws.close();
      return;
    }
  }

  ws.send(
    JSON.stringify({
      type: 'session',
      id: session.id,
      name: session.name,
      user_name: session.userName || null,
      machine: machineLabel(),
      alive: session.alive,
      restored: session.restoredReplay === true,
      cwd: currentCwd(session),
    })
  );

  // Replay scrollback so a reattached tab restores its screen.
  if (session.scrollback.length > 0) {
    ws.send(session.scrollback, { binary: true });
    if (session.restoredPendingSeal) {
      // First attach since the restore: the replay is complete.
      // The client seals it into its scrollback before any live
      // output lands — on Windows the fresh shell's ConPTY answers
      // the attach resize with a full-viewport repaint that would
      // otherwise erase the history tail and the restore marker
      // from the grid (Issue #53).
      session.restoredPendingSeal = false;
      ws.send(JSON.stringify({ type: 'replay_end', restored: true }));
    }
  }

  const send = (chunk) => {
    if (ws.readyState === ws.OPEN) ws.send(chunk, { binary: true });
  };
  session.clients.add(send);
  const sendControl = (msg) => {
    if (ws.readyState === ws.OPEN) ws.send(msg);
  };
  session.controlClients.add(sendControl);
  session.sockets.add(ws);

  const lineState = { buf: '' };
  ws.on('message', (data, isBinary) => {
    if (isBinary) {
      session.lastActivityAt = Date.now();
      try {
        session.proc.write(data.toString('utf8'));
      } catch (_) {
        /* ignore */
      }
      return;
    }
    const text = data.toString('utf8');
    if (text.startsWith('{')) {
      let ctrl = null;
      try {
        ctrl = JSON.parse(text);
      } catch (_) {
        ctrl = null;
      }
      if (ctrl && typeof ctrl === 'object' && typeof ctrl.type === 'string') {
        if (ctrl.type === 'input') {
          if (typeof ctrl.data === 'string') feedInput(session, lineState, ctrl.data);
        } else if (ctrl.type === 'resize') {
          const rows = Number(ctrl.rows);
          const cols = Number(ctrl.cols);
          if (Number.isFinite(rows) && Number.isFinite(cols) && rows > 0 && cols > 0) {
            try {
              session.proc.resize(cols, rows);
            } catch (_) {
              /* ignore */
            }
          }
        }
        return;
      }
    }
    // Plain text frame: treat as raw input.
    feedInput(session, lineState, text);
  });

  ws.on('close', () => {
    session.clients.delete(send);
    session.controlClients.delete(sendControl);
    session.sockets.delete(ws);
  });
  ws.on('error', () => {
    session.clients.delete(send);
    session.controlClients.delete(sendControl);
    session.sockets.delete(ws);
  });
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

async function startServerCore(cfgPath) {
  let loaded;
  try {
    loaded = loadOrCreateConfig(cfgPath);
  } catch (e) {
    throw new Error(`failed to load config ${cfgPath}: ${e.message}`);
  }
  CONFIG = loaded.cfg;
  CONFIG_DIR = loaded.dir;
  // A previous core in this process may have closed (tray stop/start);
  // its shutdown flag must not leak into this run.
  shuttingDown = false;

  // node-pty's prebuilt spawn-helper can land without execute bits
  // (npm install artifact); every session spawn then fails with
  // "posix_spawnp failed.". Repair the bits before the first spawn and
  // run a one-shot spawn self-check so a broken install is loud in the
  // startup log instead of silent in the UI. See src/spawn-helper.js.
  repairNodePtySpawnHelpers((line) => console.log(line));
  const probe = probePtySpawn();
  if (!probe.skipped) {
    if (probe.ok) {
      console.log('pty spawn self-check: ok');
    } else {
      console.error(
        `pty spawn self-check FAILED: ${probe.error} — sessions will fail to start; ` +
          'check the spawn-helper permissions under node_modules/node-pty/prebuilds'
      );
    }
  }

  UI_HTML = fs.readFileSync(path.join(__dirname, 'ui.html'), 'utf8');
  try {
    VERSION = JSON.parse(fs.readFileSync(path.join(__dirname, '..', 'package.json'), 'utf8')).version || '';
  } catch (_) {
    VERSION = '';
  }

  // Bring back the workspace the previous run persisted (Issue #44)
  // before the first client can attach.
  restoreSessions();

  const server = http.createServer((req, res) => {
    handleHttp(req, res).catch(() => {
      try {
        sendEmpty(res, 500);
      } catch (_) {
        /* ignore */
      }
    });
  });

  const wss = new WebSocketServer({ noServer: true });
  server.on('upgrade', (req, socket, head) => {
    const url = new URL(req.url, 'http://localhost');
    if (url.pathname !== '/ws') {
      socket.destroy();
      return;
    }
    const queryToken = url.searchParams.has('token') ? url.searchParams.get('token') : undefined;
    if (!authorized(req.headers, queryToken)) {
      socket.write('HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n');
      socket.destroy();
      return;
    }
    wss.handleUpgrade(req, socket, head, (ws) => {
      handleWs(ws, req);
    });
  });

  // Idle-timeout sweeper: close sessions with no input or output for
  // idle_timeout_minutes (0 = disabled, the default).
  const idleMs = idleTimeoutMs(CONFIG.idle_timeout_minutes);
  if (idleMs > 0) {
    console.log(`session idle timeout: ${CONFIG.idle_timeout_minutes} minute(s)`);
    sweeperTimer = setInterval(() => {
      const now = Date.now();
      for (const s of Array.from(sessions.values())) {
        if (s.alive && isIdle(s.lastActivityAt, now, idleMs)) {
          console.log(`closing idle session ${s.name} (${s.id})`);
          destroySession(s, 'idle timeout');
        }
      }
    }, sweepIntervalMs(idleMs));
    sweeperTimer.unref();
  }

  let listening = false;
  await new Promise((resolve, reject) => {
    server.once('error', (e) => {
      reject(new Error(`failed to bind ${CONFIG.bind}:${CONFIG.port}: ${e.message}`));
    });
    server.listen(CONFIG.port, CONFIG.bind, () => {
      listening = true;
      console.log(
        `browser-terminal v${VERSION} listening on http://${CONFIG.bind}:${CONFIG.port}/?token=<redacted>`
      );
      console.log(`config: ${cfgPath}`);
      if (CONFIG.api_enabled) console.log('agent API: enabled');
      resolve();
    });
  });

  let closed = false;
  return {
    configPath: cfgPath,
    cfg: CONFIG,
    port: CONFIG.port,
    version: VERSION,
    state: () => (listening && !closed ? 'running' : 'stopped'),
    // Sessions with a live process: work the user would lose if the
    // app stopped now. The update guard reads this.
    activeSessions: () => {
      let n = 0;
      for (const s of sessions.values()) if (s.alive) n++;
      return n;
    },
    async close() {
      if (closed) return;
      closed = true;
      listening = false;
      // Final persistence snapshot BEFORE the sessions are destroyed,
      // so a restart restores them; the destroys below are flagged so
      // they do not overwrite it with an empty list.
      shuttingDown = true;
      persistNow();
      if (persistTimer) { clearTimeout(persistTimer); persistTimer = null; }
      if (sweeperTimer) { clearInterval(sweeperTimer); sweeperTimer = null; }
      for (const s of Array.from(sessions.values())) destroySession(s, 'server stopped');
      sessions.clear();
      for (const client of wss.clients) { try { client.terminate(); } catch (_) { /* gone */ } }
      await new Promise((resolve) => {
        try { wss.close(() => resolve()); } catch (_) { resolve(); }
      });
      // Force-close any lingering keep-alive sockets: close()
      // alone waits for them, and a stop that hangs is a stop that
      // did not happen (Quit must end the app).
      try { if (server.closeAllConnections) server.closeAllConnections(); } catch (_) { /* older Node */ }
      await new Promise((resolve) => {
        try { server.close(() => resolve()); } catch (_) { resolve(); }
      });
    },
  };
}

// A start/stop control over one in-process server core, for the app
// host (src/tray.js). start() is idempotent while running; stop()
// closes the core so the host can start it again later.
function createServerControl(configPath) {
  let handle = null;
  return {
    configPath,
    state: () => (handle ? handle.state() : 'stopped'),
    activeSessions: () => (handle ? handle.activeSessions() : 0),
    port: () => (handle ? handle.port : null),
    cfg: () => (handle ? handle.cfg : null),
    async start() {
      if (handle && handle.state() === 'running') return handle;
      handle = await startServerCore(configPath);
      return handle;
    },
    async stop() {
      if (!handle) return;
      const h = handle;
      handle = null;
      await h.close();
    },
  };
}

// ---------------------------------------------------------------------------
// main: the application. The tray is not a companion process any
// more — this process IS the server, and (unless disabled) the tray
// GUI is attached in-process by src/tray.js. Running tray.js
// directly is the same application; server.js remains as the entry
// existing autostart units point at.
// ---------------------------------------------------------------------------

async function main() {
  const cfgPath = configPathFromArgs() || defaultConfigPath();
  const control = createServerControl(cfgPath);
  let handle;
  try {
    handle = await control.start();
  } catch (e) {
    console.error(e.message);
    process.exit(1);
  }

  let trayGui = null;
  if (handle.cfg.tray_enabled) {
    try {
      const tray = require('./tray');
      const ctx = tray.context(cfgPath);
      const lock = tray.acquireTrayLock(ctx);
      if (lock) {
        trayGui = await tray.attachTrayGui({ ctx, control, lock });
        if (!trayGui || !trayGui.attached) {
          lock.release();
          trayGui = null;
        }
      }
    } catch (e) {
      console.error(`tray: failed to start (${e.message}); the server is unaffected`);
    }
  } else {
    console.log('tray: not started (tray_enabled = false in config)');
  }

  let exiting = false;
  const shutdown = async (code) => {
    if (exiting) return;
    exiting = true;
    try { if (trayGui) await trayGui.quit(); } catch (_) { /* helper already gone */ }
    try { await control.stop(); } catch (_) { /* already stopped */ }
    process.exit(code);
  };
  process.on('SIGINT', () => shutdown(0));
  process.on('SIGTERM', () => shutdown(0));
}

if (require.main === module) {
  main().catch((e) => {
    console.error(e && e.stack ? e.stack : e);
    process.exit(1);
  });
}

module.exports = { startServerCore, createServerControl, loadOrCreateConfig, resolveMachineLabel };

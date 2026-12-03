// Tray / headless-controller core logic for browser-terminal.
//
// Everything in this module is pure or takes its effects as injected
// dependencies, so it can be unit-tested without a GUI, a real server,
// or the host OS service manager. src/tray.js (the systray frontend)
// and the headless subcommands are thin wrappers over these functions.
//
// The token is read from the config file only to build the open-URL
// and to copy it to the clipboard on explicit user action. It is never
// logged, printed, or included in any plan this module returns.

'use strict';

const fs = require('fs');
const http = require('http');
const path = require('path');
const { parse: parseToml } = require('smol-toml');
const { LAUNCHD_LABEL, servicePlan } = require('./service-helper');

const DEFAULT_PORT = 17337;
const DEFAULT_BIND = '127.0.0.1';
const WINDOWS_TASK_NAME = 'browser-terminal';
const WINDOWS_VBS_NAME = 'start-browser-terminal.vbs';

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

// Mirror of server.js defaultConfigPath(), as a pure function so tests
// can drive every platform branch from any host.
function defaultConfigPath(platform, env, homeDir) {
  // Joined with the TARGET platform's separators, not the host's:
  // this is a pure function precisely so any host can compute any
  // platform's path (the tests drive every branch from one machine).
  let base;
  if (platform === 'win32') {
    base = env.APPDATA || path.win32.join(homeDir, 'AppData', 'Roaming');
    return path.win32.join(base, 'browser-terminal', 'config.toml');
  } else if (platform === 'darwin') {
    base = path.posix.join(homeDir, 'Library', 'Application Support');
  } else {
    base = env.XDG_CONFIG_HOME || path.posix.join(homeDir, '.config');
  }
  return path.posix.join(base, 'browser-terminal', 'config.toml');
}

// Read { port, token, bind } from an existing config file. Returns null
// when the file does not exist (server has never run, nothing to
// control yet). Throws on unparseable TOML or an empty token, like the
// server does. Read-only: never creates a config.
function readConfig(configPath, fsImpl) {
  const f = fsImpl || fs;
  if (!f.existsSync(configPath)) return null;
  let raw;
  try {
    raw = parseToml(f.readFileSync(configPath, 'utf8'));
  } catch (e) {
    throw new Error(`invalid TOML in ${configPath}: ${e.message}`);
  }
  const cfg = {
    port: raw.port !== undefined ? Number(raw.port) : DEFAULT_PORT,
    token: raw.token !== undefined ? String(raw.token) : '',
    bind: raw.bind !== undefined ? String(raw.bind) : DEFAULT_BIND,
  };
  if (!cfg.token) throw new Error(`config has an empty token: ${configPath}`);
  return cfg;
}

// The URL the tray's "Open in browser" hands to the OS opener. The bind
// address is what the server listens on; for display purposes a
// wildcard bind still means "this machine", so map it to 127.0.0.1.
function buildOpenUrl(cfg) {
  const host = cfg.bind && cfg.bind !== '0.0.0.0' && cfg.bind !== '::' ? cfg.bind : '127.0.0.1';
  return `http://${host}:${cfg.port}/?token=${encodeURIComponent(cfg.token)}`;
}

// ---------------------------------------------------------------------------
// Server probe
// ---------------------------------------------------------------------------

// Probe the server over HTTP. Any HTTP response means the server is up
// (the UI route answers 401 without a token, 200 with one); a refused
// connection means it is down; anything else is 'unknown'.
// Resolves to 'running' | 'stopped' | 'unknown'; never rejects.
function probeServer(opts) {
  const host = opts.host && opts.host !== '0.0.0.0' ? opts.host : '127.0.0.1';
  const timeoutMs = opts.timeoutMs || 1500;
  const request = (opts.httpImpl || http).request;
  return new Promise((resolve) => {
    let done = false;
    const finish = (v) => {
      if (!done) {
        done = true;
        resolve(v);
      }
    };
    let req;
    try {
      req = request({ host, port: opts.port, path: '/', method: 'GET', timeout: timeoutMs }, (res) => {
        res.resume();
        finish('running');
      });
    } catch (_) {
      finish('unknown');
      return;
    }
    req.on('timeout', () => {
      req.destroy();
      finish('unknown');
    });
    req.on('error', (e) => {
      finish(e && e.code === 'ECONNREFUSED' ? 'stopped' : 'unknown');
    });
    req.end();
  });
}

// ---------------------------------------------------------------------------
// OS integration plans (pure data; callers execute them)
// ---------------------------------------------------------------------------

// Command that opens a URL in the default browser, as an argv array
// (no shell, so the token in the URL is never shell-parsed).
function openUrlCommand(platform, url) {
  if (platform === 'darwin') return ['open', url];
  if (platform === 'win32') return ['rundll32', 'url.dll,FileProtocolHandler', url];
  return ['xdg-open', url];
}

// Command that reads clipboard text from stdin, as an argv array.
function clipboardCommand(platform) {
  if (platform === 'darwin') return ['pbcopy'];
  if (platform === 'win32') return ['clip'];
  return ['xclip', '-selection', 'clipboard'];
}

// --- Windows Task Scheduler autostart --------------------------------------

// Hidden-start wrapper used by the scheduled task: Task Scheduler
// cannot hide a console window by itself, so the task runs wscript.exe
// on this VBS, which starts node with window style 0 (hidden). This
// matches how browser-terminal is already run on Windows in practice.
function windowsVbsContents(opts) {
  const q = (p) => `"${String(p).replace(/"/g, '""')}"`;
  const cmd = `${q(q(opts.nodePath))} ${q(q(opts.serverPath))}`;
  return [
    'Set sh = CreateObject("WScript.Shell")',
    `sh.Run ${cmd}, 0, False`,
    '',
  ].join('\r\n');
}

// Where the VBS wrapper lives on Windows: the per-user config dir,
// next to config.toml (always writable by the user).
function windowsVbsPath(configPath) {
  return path.win32.join(path.win32.dirname(configPath), WINDOWS_VBS_NAME);
}

// Task Scheduler plan for Windows autostart.
// enable: write the VBS file, then (re)create the logon task (/F makes
// re-enabling idempotent, so toggling never stacks tasks).
// disable: delete the task and remove the VBS file.
function windowsAutostartPlan(opts) {
  const vbsPath = windowsVbsPath(opts.configPath);
  return {
    taskName: WINDOWS_TASK_NAME,
    vbsPath,
    vbsContents: windowsVbsContents(opts),
    enableCommands: [
      { argv: ['schtasks', '/create', '/tn', WINDOWS_TASK_NAME, '/tr', `wscript.exe "${vbsPath}"`, '/sc', 'onlogon', '/f'], allowFail: false },
    ],
    disableCommands: [
      { argv: ['schtasks', '/delete', '/tn', WINDOWS_TASK_NAME, '/f'], allowFail: true },
    ],
    queryCommand: { argv: ['schtasks', '/query', '/tn', WINDOWS_TASK_NAME], allowFail: true },
  };
}

// --- Autostart state --------------------------------------------------------

// Is login autostart currently registered? macOS/Linux follow the
// existing service helper's semantics (the unit file is present);
// Windows asks Task Scheduler via the query command's exit code.
// deps: { existsSync(path), runQuery(argv) -> exitCode }
//
// opts.programPath overrides which script the unit runs. The legacy
// service registration runs src/server.js; the tray registers
// src/tray.js (the tray then starts the server), so the toggle can
// convert an existing server registration instead of stacking a
// second one on the same unit file / task name.
function autostartPlan(platform, opts) {
  const o = opts.programPath ? { ...opts, serverPath: opts.programPath } : opts;
  if (platform === 'win32') return { kind: 'schtasks', ...windowsAutostartPlan(o) };
  const plan = servicePlan(platform, o);
  if (!plan.supported) return { kind: 'unsupported', guidance: plan.guidance };
  return { kind: 'unit-file', filePath: plan.filePath, contents: plan.contents,
           loadCommands: plan.loadCommands, unloadCommands: plan.unloadCommands };
}

function autostartEnabled(platform, opts, deps) {
  const plan = autostartPlan(platform, opts);
  if (plan.kind === 'unit-file') return deps.existsSync(plan.filePath);
  if (plan.kind === 'schtasks') return deps.runQuery(plan.queryCommand.argv) === 0;
  return false;
}

// Which autostart registration is in place?
//   'off'    — nothing registered
//   'server' — the legacy registration that runs src/server.js directly
//   'tray'   — the registration runs src/tray.js (which starts the
//              server and shows the tray icon)
// deps: { existsSync(path), readFileSync(path) -> string,
//         runQuery(argv) -> exitCode }
function autostartMode(platform, opts, deps) {
  const plan = autostartPlan(platform, opts);
  if (plan.kind === 'unit-file') {
    if (!deps.existsSync(plan.filePath)) return 'off';
    let contents = '';
    try { contents = deps.readFileSync(plan.filePath); } catch (_) { /* unreadable: treat as server */ }
    return contents.includes('tray.js') ? 'tray' : 'server';
  }
  if (plan.kind === 'schtasks') {
    if (deps.runQuery(plan.queryCommand.argv) !== 0) return 'off';
    let vbs = '';
    try { vbs = deps.readFileSync(plan.vbsPath); } catch (_) { /* no wrapper: legacy/manual task */ }
    return vbs.includes('tray.js') ? 'tray' : 'server';
  }
  return 'off';
}

// Commands + file writes/removals that turn autostart on or off.
// `mode` is the current autostartMode(). Enabling converts a legacy
// 'server' registration to the tray one (same unit file / task name,
// so nothing is ever registered twice); enabling when already in
// 'tray' mode, or disabling when 'off', is a no-op plan.
// Returns { writeFile: {path, contents} | null, removeFile: path |
// null, commands: [{argv, allowFail}] }.
function autostartSetCommands(platform, opts, enable, mode) {
  const noop = { writeFile: null, removeFile: null, commands: [] };
  const plan = autostartPlan(platform, opts);
  if (plan.kind === 'unit-file') {
    if (enable) {
      if (mode === 'tray') return noop;
      return { writeFile: { path: plan.filePath, contents: plan.contents }, removeFile: null,
               commands: plan.loadCommands.map((argv) => ({ argv, allowFail: false })) };
    }
    if (mode === 'off') return noop;
    return { writeFile: null, removeFile: plan.filePath,
             commands: plan.unloadCommands.map((argv) => ({ argv, allowFail: true })) };
  }
  if (plan.kind === 'schtasks') {
    if (enable) {
      if (mode === 'tray') return noop;
      return { writeFile: { path: plan.vbsPath, contents: plan.vbsContents }, removeFile: null,
               commands: plan.enableCommands };
    }
    if (mode === 'off') return noop;
    return { writeFile: null, removeFile: plan.vbsPath, commands: plan.disableCommands };
  }
  return noop;
}

// --- Server start / stop ----------------------------------------------------

// How to start and stop the server without ever double-starting:
// - If the OS service / scheduled task is registered, delegate to it
//   (launchctl / schtasks): the service manager owns the process.
// - Otherwise start = spawn the server detached; stop = the documented
//   process kill for the platform.
// Returns { commands: [{argv, allowFail}], spawn: null | {command,
// args, logPath} }.
// The Issue #8 server registration on macOS uses its own LaunchAgent
// label (the server runs directly; the tray is its companion). It is
// a separate plist from the tray-era LAUNCHD_LABEL registration, so
// service detection has to look for it explicitly — otherwise the
// control plans fall back to pkill, which cannot stop a launchd job
// it cannot even match (Issue #11: pgrep -fl 'src/server.js' returns
// nothing for the launchd-hosted server on the owner's Mac).
const SERVER_LAUNCHD_LABEL = 'com.akiojin.browser-terminal';

function serverLaunchAgentPath(homeDir) {
  return path.posix.join(homeDir, 'Library', 'LaunchAgents', `${SERVER_LAUNCHD_LABEL}.plist`);
}

// { label, uid } when the Issue #8 server LaunchAgent is installed,
// else null. deps: { existsSync(path) }.
function detectServerLaunchAgent(platform, opts, deps) {
  if (platform !== 'darwin' || !opts.homeDir || !deps || !deps.existsSync) return null;
  const plistPath = serverLaunchAgentPath(opts.homeDir);
  if (!deps.existsSync(plistPath)) return null;
  return { label: SERVER_LAUNCHD_LABEL, uid: opts.uid, plistPath };
}

function serverControlPlan(platform, action, opts) {
  const none = { commands: [], spawn: null };
  if (action === 'start') {
    if (platform === 'darwin' && opts.serverAgent) {
      // bootout (the stop plan) unloads the agent, so starting is
      // bootstrap-then-kickstart; bootstrap is allowFail because the
      // agent may still be loaded when start is called on its own.
      return { commands: [
        { argv: ['launchctl', 'bootstrap', `gui/${opts.serverAgent.uid}`, opts.serverAgent.plistPath], allowFail: true },
        { argv: ['launchctl', 'kickstart', '-k', `gui/${opts.serverAgent.uid}/${opts.serverAgent.label}`], allowFail: false },
      ], spawn: null };
    }
    if (platform === 'darwin' && opts.serviceInstalled) {
      return { commands: [
        { argv: ['launchctl', 'load', opts.plistPath], allowFail: true },
        { argv: ['launchctl', 'start', LAUNCHD_LABEL], allowFail: false },
      ], spawn: null };
    }
    if (platform === 'linux' && opts.serviceInstalled) {
      return { commands: [
        { argv: ['systemctl', '--user', 'start', 'browser-terminal.service'], allowFail: false },
      ], spawn: null };
    }
    if (platform === 'win32' && opts.serviceInstalled) {
      return { commands: [
        { argv: ['schtasks', '/run', '/tn', WINDOWS_TASK_NAME], allowFail: false },
      ], spawn: null };
    }
    // Spawn the app with the caller's config path: a bare spawn
    // silently fell back to the default config (Issue #24).
    const spawnArgs = [opts.trayPath || opts.serverPath];
    if (opts.configPath) spawnArgs.push('--config', opts.configPath);
    return { commands: [], spawn: {
      command: opts.nodePath,
      args: spawnArgs,
      logPath: path.posix.join(path.posix.dirname(opts.configPath), 'server.log'),
    } };
  }
  if (action === 'stop') {
    if (platform === 'darwin' && opts.serverAgent) {
      return { commands: [
        { argv: ['launchctl', 'bootout', `gui/${opts.serverAgent.uid}/${opts.serverAgent.label}`], allowFail: true },
      ], spawn: null };
    }
    if (platform === 'darwin' && opts.serviceInstalled) {
      return { commands: [
        { argv: ['launchctl', 'stop', LAUNCHD_LABEL], allowFail: false },
      ], spawn: null };
    }
    if (platform === 'linux' && opts.serviceInstalled) {
      return { commands: [
        { argv: ['systemctl', '--user', 'stop', 'browser-terminal.service'], allowFail: false },
      ], spawn: null };
    }
    if (platform === 'win32' && opts.serviceInstalled) {
      return { commands: [
        { argv: ['schtasks', '/end', '/tn', WINDOWS_TASK_NAME], allowFail: true },
      ], spawn: null };
    }
    if (platform === 'win32') {
      const ps =
        `Get-NetTCPConnection -LocalPort ${opts.port} -State Listen -ErrorAction SilentlyContinue | ` +
        'Select-Object -ExpandProperty OwningProcess -Unique | ' +
        'ForEach-Object { Stop-Process -Id $_ -Force -ErrorAction SilentlyContinue }';
      return { commands: [{ argv: ['powershell', '-NoProfile', '-Command', ps], allowFail: true }], spawn: null };
    }
    // Match the absolute app path: a bare relative pattern silently
    // matched nothing on the owner's Mac (Issue #11). The app
    // process is tray.js — it hosts the server in-process. The
    // pattern is anchored to the end of the command line (allowing
    // only a trailing --config) so the pattern can never match the
    // tray.js CLI process running this very stop (its command line
    // continues with 'stop ...'), nor the update worker ('update
    // apply --update-worker ...') stopping the app mid-apply.
    // The serving process may be the app (tray.js) or a headless
    // server.js; both are stopped. Alternation in one ERE pattern.
    const esc = (s) => String(s).replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const targets = [opts.trayPath, opts.serverPath].filter(Boolean).map(esc);
    const pattern = targets.length > 1
      ? `(${targets.join('|')})( --config .*)?$`
      : `${targets[0]}( --config .*)?$`;
    return { commands: [{ argv: ['pkill', '-f', pattern], allowFail: true }], spawn: null };
  }
  return none;
}

// ---------------------------------------------------------------------------
// In-process tray startup (Issue #8, unified app process)
// ---------------------------------------------------------------------------

// Modules the tray GUI needs at runtime, per platform. macOS renders
// through the native Swift helper, so it needs none of the npm GUI
// dependencies; Windows/Linux render through systray2, which is only
// require()d when the GUI actually starts — a checkout updated with
// `git pull` alone (no `npm install`) does not have it yet, and the
// tray then dies with a require failure. The app checks this list
// before attaching the tray so the failure becomes one diagnosable
// log line naming the remedy instead.
function trayRuntimeModules(platform) {
  return platform === 'darwin' ? [] : ['systray2'];
}

// Decide whether the application attaches its tray GUI in-process.
// The tray is not a separate process: the app process hosts the
// server core and, unless opted out, the tray icon in the same
// process (Quit then ends everything, as users expect).
//
// opts: { platform, trayEnabled, env, modulePresent(name) -> bool }
// Returns { action: 'start' } or { action: 'skip', reason }.
function trayStartupPlan(opts) {
  if (opts.trayEnabled === false) {
    return { action: 'skip', reason: 'tray_enabled = false in config' };
  }
  const env = opts.env || {};
  if (env.BT_NO_TRAY && env.BT_NO_TRAY !== '0') {
    return { action: 'skip', reason: 'BT_NO_TRAY is set' };
  }
  const missing = trayRuntimeModules(opts.platform).filter((m) => !opts.modulePresent(m));
  if (missing.length > 0) {
    return {
      action: 'skip',
      reason: `${missing.join(', ')} is not installed; run \`npm install\` to install the tray dependencies`,
    };
  }
  return { action: 'start' };
}

// Single-instance guard for the tray GUI. Whoever starts the tray
// (the server, login autostart, or a manual `npm run tray`), only
// the first instance shows the icon; later instances exit quietly.
// lockPid is the PID parsed from the lock file (null when there is
// no usable lock), isAlive(pid) probes a PID. A lock left behind by
// a crashed tray has a dead PID and is taken over.
function trayLockDecision(lockPid, ownPid, isAlive) {
  if (lockPid && lockPid !== ownPid && isAlive(lockPid)) return 'busy';
  return 'acquire';
}

// ---------------------------------------------------------------------------
// Menu model
// ---------------------------------------------------------------------------

// The tray menu as data. The frontend renders these items and maps a
// click back by `id`. state: { serverState: 'running'|'stopped'|
// 'unknown', port, autostart: boolean, hasConfig: boolean,
// update?: { version: string, applying?: boolean } | null }.
//
// There is deliberately no status line: the server state is carried
// by Start/Stop enablement — exactly one of them is enabled at any
// time (Start unless running, Stop only when running), so the
// inapplicable action is greyed out instead of being a no-op the
// user can pick (owner's call, 2026-12-01). Backends must honour
// `enabled`; see BtTray.swift for the macOS auto-enable pitfall.
//
// The update item exists only when the update check has found a
// newer release (state.update). Clicking it applies the update —
// detection alone never downloads or restarts anything (Issue #4).
function menuModel(state) {
  const running = state.serverState === 'running';
  const items = [
    { id: 'open', title: 'Open in browser', enabled: running && state.hasConfig, checked: false },
    { id: 'copy-token', title: 'Copy token', enabled: state.hasConfig, checked: false },
  ];
  if (state.update && state.update.version) {
    // Session guard: applying stops the app, which destroys every
    // session. While sessions with live processes exist, the item
    // is shown but disabled, saying what must happen first.
    const blocked = state.update.blockedBySessions || 0;
    items.push({
      id: 'update',
      title: state.update.applying
        ? 'Updating…'
        : blocked > 0
          ? `Update available: v${state.update.version} (end ${blocked} session${blocked === 1 ? '' : 's'} first)`
          : `Update available: v${state.update.version}`,
      enabled: !state.update.applying && blocked === 0,
      checked: false,
    });
  }
  items.push(
    { id: 'start', title: 'Start server', enabled: !running, checked: false },
    { id: 'stop', title: 'Stop server', enabled: running, checked: false },
    { id: 'autostart', title: 'Start at login', enabled: true, checked: !!state.autostart },
    { id: 'channel', title: 'Developer mode', enabled: true, checked: state.channel === 'rc' },
    { id: 'quit', title: 'Quit', enabled: true, checked: false },
  );
  return items;
}

module.exports = {
  DEFAULT_PORT,
  WINDOWS_TASK_NAME,
  defaultConfigPath,
  readConfig,
  buildOpenUrl,
  probeServer,
  openUrlCommand,
  clipboardCommand,
  windowsVbsContents,
  windowsVbsPath,
  windowsAutostartPlan,
  autostartPlan,
  autostartEnabled,
  autostartMode,
  autostartSetCommands,
  serverControlPlan,
  SERVER_LAUNCHD_LABEL,
  serverLaunchAgentPath,
  detectServerLaunchAgent,
  trayRuntimeModules,
  trayStartupPlan,
  trayLockDecision,
  menuModel,
};

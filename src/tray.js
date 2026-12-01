#!/usr/bin/env node
// browser-terminal tray app + headless controller.
//
//   node src/tray.js              tray icon (macOS menu bar / Windows
//                                 system tray)
//   node src/tray.js status       print state (never prints the token)
//   node src/tray.js open         open the UI in the default browser
//   node src/tray.js copy-token   copy the token to the clipboard
//   node src/tray.js start|stop   start / stop the server
//   node src/tray.js autostart [on|off]  show or set login autostart
//   (every command also accepts --config <path>)
//
// Since Issue #8 the server starts this tray itself (src/server.js
// spawns it with --owned): the tray then lives and dies with the
// server and never starts a server of its own. Running it by hand
// still works as before. Either way the GUI is single-instance: a
// lock file next to the config (tray.lock) makes later instances
// exit quietly, so the server starting while a login-autostart tray
// is already up (or vice versa) never shows two icons.
//
// All logic lives in src/tray-core.js (unit-tested). This file only
// executes the plans the core returns. The GUI rendering sits behind
// a swappable backend chosen by src/tray-protocol.js: on macOS a
// native Swift menu bar helper (src/tray-darwin.js — systray2's
// bundled darwin helper is x86_64-only and cannot run on arm64
// without Rosetta), elsewhere systray2 (src/tray-systray.js).
// The token is used to build the open-URL and the clipboard contents
// on explicit user action only; it is never printed or logged.
//
// Autostart model: enabling autostart from here registers the OS unit
// (LaunchAgent / systemd / Task Scheduler) to run THIS tray app at
// login; the tray then starts the server. A legacy registration that
// runs src/server.js directly is detected and converted, never
// duplicated (same unit file / task name).

'use strict';

const fs = require('fs');
const os = require('os');
const path = require('path');
const { execFile, spawn, spawnSync } = require('child_process');
const core = require('./tray-core');
const protocol = require('./tray-protocol');
const { LAUNCHD_LABEL, servicePlan } = require('./service-helper');
// Re-exported for tests/tray-gui-startup.test.js; the implementations
// live with the systray2 backend they belong to.
const { waitForReady, ensureHelperExecutable } = require('./tray-systray');

const REPO_DIR = path.join(__dirname, '..');
const SERVER_PATH = path.join(__dirname, 'server.js');
const TRAY_PATH = path.join(__dirname, 'tray.js');

// Flags may appear anywhere (the server spawns the GUI as
// `tray.js --owned --config <path>`, with no command word at all), so
// collect the bare words separately: the first is the command, and
// for autostart the second is its on/off value.
function parseArgs(argv) {
  const out = { command: 'gui', configPath: null, owned: false, value: null };
  const bare = [];
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === '--config' && i + 1 < argv.length) out.configPath = argv[++i];
    else if (argv[i] === '--owned') out.owned = true;
    else bare.push(argv[i]);
  }
  if (bare.length > 0) out.command = bare[0];
  if (out.command === 'autostart') out.value = bare[1] === 'on' ? true : bare[1] === 'off' ? false : null;
  return out;
}

function context(configPath) {
  const cfgPath = configPath || core.defaultConfigPath(process.platform, process.env, os.homedir());
  let cfg = null;
  let cfgError = null;
  try {
    cfg = core.readConfig(cfgPath);
  } catch (e) {
    cfgError = e.message;
  }
  const planOpts = {
    homeDir: os.homedir(),
    nodePath: process.execPath,
    serverPath: SERVER_PATH,
    workingDir: REPO_DIR,
    configPath: cfgPath,
    programPath: TRAY_PATH,
  };
  return { configPath: cfgPath, cfg, cfgError, planOpts };
}

const modeDeps = {
  existsSync: (p) => fs.existsSync(p),
  readFileSync: (p) => fs.readFileSync(p, 'utf8'),
  runQuery: (argv) => {
    const r = spawnSync(argv[0], argv.slice(1), { stdio: 'ignore' });
    return r.status === null ? 1 : r.status;
  },
};

function currentMode(ctx) {
  return core.autostartMode(process.platform, ctx.planOpts, modeDeps);
}

async function currentState(ctx) {
  const port = ctx.cfg ? ctx.cfg.port : core.DEFAULT_PORT;
  const serverState = ctx.cfgError
    ? 'unknown'
    : await core.probeServer({ host: ctx.cfg ? ctx.cfg.bind : undefined, port });
  return {
    serverState,
    port,
    autostart: currentMode(ctx) !== 'off',
    hasConfig: !!ctx.cfg,
  };
}

function runCommands(commands) {
  return commands.reduce(
    (p, c) =>
      p.then(
        () =>
          new Promise((resolve, reject) => {
            execFile(c.argv[0], c.argv.slice(1), (err) => {
              if (err && !c.allowFail) reject(new Error(`${c.argv.join(' ')} failed: ${err.message}`));
              else resolve();
            });
          }),
      ),
    Promise.resolve(),
  );
}

async function applyPlan(plan) {
  if (plan.writeFile) {
    fs.mkdirSync(path.dirname(plan.writeFile.path), { recursive: true });
    fs.writeFileSync(plan.writeFile.path, plan.writeFile.contents);
  }
  await runCommands(plan.commands);
  if (plan.removeFile) {
    try { fs.rmSync(plan.removeFile); } catch (_) { /* already gone */ }
  }
}

async function setAutostart(ctx, enable) {
  const plan = core.autostartSetCommands(process.platform, ctx.planOpts, enable, currentMode(ctx));
  await applyPlan(plan);
}

async function startServer(ctx) {
  const state = await currentState(ctx);
  if (state.serverState === 'running') return 'already running';
  const plan = core.serverControlPlan(process.platform, 'start', {
    ...ctx.planOpts,
    serviceInstalled: currentMode(ctx) === 'server',
    plistPath: servicePlan(process.platform, ctx.planOpts).filePath,
    port: state.port,
  });
  await runCommands(plan.commands);
  if (plan.spawn) {
    fs.mkdirSync(path.dirname(plan.spawn.logPath), { recursive: true });
    const fd = fs.openSync(plan.spawn.logPath, 'a');
    const child = spawn(plan.spawn.command, plan.spawn.args, {
      detached: true,
      stdio: ['ignore', fd, fd],
      cwd: REPO_DIR,
    });
    child.unref();
    fs.closeSync(fd);
  }
  return 'started';
}

async function stopServer(ctx) {
  const state = await currentState(ctx);
  if (state.serverState === 'stopped') return 'already stopped';
  const plan = core.serverControlPlan(process.platform, 'stop', {
    ...ctx.planOpts,
    serviceInstalled: currentMode(ctx) === 'server',
    plistPath: servicePlan(process.platform, ctx.planOpts).filePath,
    port: state.port,
  });
  await runCommands(plan.commands);
  return 'stopped';
}

function openInBrowser(ctx) {
  if (!ctx.cfg) throw new Error('no config yet: start the server once first');
  const url = core.buildOpenUrl(ctx.cfg);
  const argv = core.openUrlCommand(process.platform, url);
  const r = spawnSync(argv[0], argv.slice(1), { stdio: 'ignore' });
  if (r.error || r.status !== 0) throw new Error(`failed to open the browser (${argv[0]})`);
}

function copyToken(ctx) {
  if (!ctx.cfg) throw new Error('no config yet: start the server once first');
  const argv = core.clipboardCommand(process.platform);
  const r = spawnSync(argv[0], argv.slice(1), { input: ctx.cfg.token });
  if (r.error || r.status !== 0) throw new Error(`failed to copy (${argv[0]} not available?)`);
}

// --- Headless subcommands ---------------------------------------------------

async function runHeadless(args) {
  const ctx = context(args.configPath);
  if (ctx.cfgError) console.error(`warning: ${ctx.cfgError}`);
  switch (args.command) {
    case 'status': {
      const s = await currentState(ctx);
      console.log(`config: ${ctx.configPath} (${ctx.cfg ? 'present' : 'not created yet'})`);
      console.log(`server: ${s.serverState} (port ${s.port})`);
      console.log(`autostart: ${currentMode(ctx)}`);
      return;
    }
    case 'open':
      openInBrowser(ctx);
      console.log('opened in the default browser');
      return;
    case 'copy-token':
      copyToken(ctx);
      console.log('token copied to the clipboard');
      return;
    case 'start':
      console.log(`server ${await startServer(ctx)}`);
      return;
    case 'stop':
      console.log(`server ${await stopServer(ctx)}`);
      return;
    case 'autostart': {
      if (args.value === null) {
        console.log(`autostart: ${currentMode(ctx)}`);
        return;
      }
      await setAutostart(ctx, args.value);
      console.log(`autostart: ${currentMode(ctx)}`);
      return;
    }
    default:
      console.error(`unknown command: ${args.command} (want status | open | copy-token | start | stop | autostart | no argument for the tray)`);
      process.exit(1);
  }
}

// --- Single-instance lock -----------------------------------------------------

// The lock file lives next to config.toml (tray.lock) and holds the
// PID of the tray that owns the icon. The decision itself is pure
// (core.trayLockDecision); this executes it. The lock is
// best-effort: if the file cannot be written the tray still runs —
// a duplicate icon is a cosmetic problem, a tray that refuses to
// start is a functional one.
function acquireTrayLock(ctx) {
  const lockPath = path.join(path.dirname(ctx.configPath), 'tray.lock');
  let lockPid = null;
  try {
    const parsed = parseInt(fs.readFileSync(lockPath, 'utf8').trim(), 10);
    if (Number.isFinite(parsed) && parsed > 0) lockPid = parsed;
  } catch (_) { /* no lock file: nobody owns the tray */ }
  const decision = core.trayLockDecision(lockPid, process.pid, (pid) => {
    try { process.kill(pid, 0); return true; } catch (_) { return false; }
  });
  if (decision === 'busy') return null;
  try {
    fs.mkdirSync(path.dirname(lockPath), { recursive: true });
    fs.writeFileSync(lockPath, `${process.pid}\n`);
  } catch (_) { /* best effort, see above */ }
  const release = () => {
    try {
      if (fs.readFileSync(lockPath, 'utf8').trim() === String(process.pid)) fs.rmSync(lockPath);
    } catch (_) { /* already gone */ }
  };
  process.on('exit', release);
  return { path: lockPath, release };
}

// --- Tray GUI -----------------------------------------------------------------

// The GUI is a thin controller over a swappable backend (see
// src/tray-protocol.js): it owns the state polling, the action
// dispatch and the start-server-at-login behaviour; the backend owns
// the platform's tray rendering and reports clicks back by item id.
//
//   backend.start(entries)   show the tray; resolves once it is up
//   backend.setMenu(entries) re-render after a state change
//   backend.onClick(fn(id))  a menu item was chosen
//   backend.onExit(fn)       the tray helper went away
//   backend.quit()           shut the helper down (Quit item)

function createBackend() {
  if (protocol.backendForPlatform(process.platform) === 'darwin-swift') {
    return require('./tray-darwin').createDarwinBackend({ repoDir: REPO_DIR });
  }
  return require('./tray-systray').createSystrayBackend({ repoDir: REPO_DIR });
}

async function runGui(args) {
  const ctx = context(args.configPath);

  // One icon per machine, whoever started the tray first (server,
  // login autostart, or a manual run). Later instances exit quietly.
  const lock = acquireTrayLock(ctx);
  if (!lock) {
    console.log('another browser-terminal tray is already running; this instance exits');
    return;
  }

  // Owned by the server (Issue #8): if the server is already gone,
  // there is nothing to show an icon for.
  if (args.owned) {
    const s = await currentState(ctx);
    if (core.ownedTrayShouldExit(true, s.serverState)) {
      lock.release();
      return;
    }
  }

  const backend = createBackend();

  const initialModel = core.menuModel({ serverState: 'unknown', port: core.DEFAULT_PORT, autostart: false, hasConfig: !!ctx.cfg });
  let lastModelJson = JSON.stringify(initialModel);
  let timer = null;
  let quitting = false;

  const quit = async () => {
    if (quitting) return;
    quitting = true;
    if (timer) clearInterval(timer);
    try { await backend.quit(); } catch (_) { /* helper already gone */ }
    process.exit(0);
  };

  const refresh = async () => {
    const state = await currentState(ctx);
    // Owned by the server: the tray ends when the server does, even
    // when the server was force-killed and could not end us itself.
    if (args.owned && core.ownedTrayShouldExit(true, state.serverState)) {
      await quit();
      return;
    }
    const model = core.menuModel(state);
    const json = JSON.stringify(model);
    if (json === lastModelJson) return;
    lastModelJson = json;
    await backend.setMenu(protocol.menuEntries(model));
  };

  backend.onClick(async (id) => {
    try {
      switch (id) {
        case 'open': openInBrowser(ctx); break;
        case 'copy-token': copyToken(ctx); break;
        case 'start': await startServer(ctx); break;
        case 'stop': await stopServer(ctx); break;
        case 'autostart': await setAutostart(ctx, currentMode(ctx) === 'off'); break;
        case 'quit':
          await quit();
          break;
        default: break;
      }
    } catch (e) {
      console.error(`tray action ${id} failed: ${e.message}`);
    }
    lastModelJson = '';
    await refresh().catch((e) => console.error(`tray refresh failed: ${e.message}`));
  });
  backend.onExit(() => { if (!quitting) process.exit(0); });

  await backend.start(protocol.menuEntries(initialModel));

  timer = setInterval(() => { refresh().catch(() => {}); }, 5000);
  refresh().catch(() => {});

  // Started at login by the OS unit: bring the server up with the tray.
  // An owned tray skips this — its server is the process that
  // spawned it, and it is already running (or we exited above).
  if (!args.owned) {
    (async () => {
      const s = await currentState(ctx);
      if (s.serverState === 'stopped') {
        try { await startServer(ctx); } catch (e) { console.error(`auto-start failed: ${e.message}`); }
        lastModelJson = '';
        await refresh();
      }
    })();
  }
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  if (args.command === 'gui') await runGui(args);
  else await runHeadless(args);
}

if (require.main === module) {
  main().catch((e) => {
    // Print the stack, not just the message: a bare
    // "Cannot read properties of null" line cost a full round-trip
    // to diagnose when the tray died at startup.
    console.error(e && e.stack ? e.stack : e);
    process.exit(1);
  });
}

module.exports = { parseArgs, context, waitForReady, ensureHelperExecutable };

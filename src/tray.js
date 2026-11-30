#!/usr/bin/env node
// browser-terminal tray app + headless controller.
//
//   node src/tray.js              tray icon (macOS menu bar / Windows
//                                 system tray) via systray2
//   node src/tray.js status       print state (never prints the token)
//   node src/tray.js open         open the UI in the default browser
//   node src/tray.js copy-token   copy the token to the clipboard
//   node src/tray.js start|stop   start / stop the server
//   node src/tray.js autostart [on|off]  show or set login autostart
//   (every command also accepts --config <path>)
//
// All logic lives in src/tray-core.js (unit-tested). This file only
// executes the plans the core returns. The token is used to build the
// open-URL and the clipboard contents on explicit user action only;
// it is never printed or logged.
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
const { LAUNCHD_LABEL, servicePlan } = require('./service-helper');

const REPO_DIR = path.join(__dirname, '..');
const SERVER_PATH = path.join(__dirname, 'server.js');
const TRAY_PATH = path.join(__dirname, 'tray.js');

function parseArgs(argv) {
  const out = { command: argv[0] || 'gui', configPath: null };
  for (let i = 1; i < argv.length; i++) {
    if (argv[i] === '--config' && i + 1 < argv.length) out.configPath = argv[++i];
  }
  if (out.command === 'autostart') out.value = argv[1] === 'on' ? true : argv[1] === 'off' ? false : null;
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

// --- Tray GUI (systray2) ------------------------------------------------------

// systray2 spawns its helper binary asynchronously: the SysTray
// constructor returns with its process handle still null, and the
// handle only appears once init() has resolved the binary path
// (copying it to ~/.cache/node-systray when copyDir is on), chmod'ed
// it and spawned it. Calling onExit()/onError() before that point
// dereferences null — "Cannot read properties of null (reading
// 'on')" — which is exactly how `npm run tray` used to die instantly
// on every platform. sendAction() has the same problem via the
// helper's stdin. So nothing may be registered or sent until
// ready() resolves; this helper gates on that and, just as
// importantly, turns a helper that fails to start (not executable,
// wrong architecture, no GUI/display) into a diagnosable error
// instead of a hang or an unhandled rejection: systray2 rejects
// ready() on a spawn error but never settles it when the helper
// simply exits first, so watch for the exit as well.
function waitForReady(systray, timeoutMs) {
  const limit = timeoutMs || 15000;
  return new Promise((resolve, reject) => {
    let settled = false;
    const bin = () => systray.binPath || 'unknown path';
    const timer = setTimeout(() => {
      done(reject, new Error(
        `tray helper did not become ready within ${limit}ms (helper: ${bin()}). ` +
        'It may have failed to start: no GUI/display available, not executable, or wrong architecture.'));
    }, limit);
    const poll = setInterval(() => {
      const proc = systray.process;
      if (proc && proc.exitCode !== null) {
        done(reject, new Error(
          `tray helper exited before becoming ready (exit code ${proc.exitCode}` +
          `${proc.signalCode ? `, signal ${proc.signalCode}` : ''}; helper: ${bin()})`));
      }
    }, 50);
    function done(fn, value) {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      clearInterval(poll);
      fn(value);
    }
    systray.ready().then(
      () => done(resolve),
      (e) => done(reject, new Error(
        `tray helper failed to start (helper: ${bin()}): ${e && e.message ? e.message : e}`)),
    );
  });
}

// systray2 tries to chmod its helper binary with fs.chmod(path,
// '+x'), which modern Node rejects (ERR_INVALID_ARG_VALUE) — and
// systray2 swallows that error, so a helper that lost its execute
// bit in the npm tarball (observed: mode 0660 in node_modules)
// fails to spawn with EACCES. Do the chmod ourselves, on both the
// package copy and the copyDir cache copy systray2 prefers, before
// constructing SysTray. Best effort: anything still wrong surfaces
// through waitForReady as a diagnosable error.
function ensureHelperExecutable() {
  if (process.platform === 'win32') return; // .exe needs no +x bit
  const binName = process.platform === 'darwin' ? 'tray_darwin_release' : 'tray_linux_release';
  let version = '';
  try { version = require('systray2/package.json').version; } catch (_) { return; }
  const candidates = [
    path.join(os.homedir(), '.cache', 'node-systray', version, binName),
    path.join(REPO_DIR, 'node_modules', 'systray2', 'traybin', binName),
  ];
  for (const p of candidates) {
    try {
      const st = fs.statSync(p);
      if (st.isFile() && (st.mode & 0o111) === 0) fs.chmodSync(p, 0o755);
    } catch (_) { /* missing is fine: waitForReady reports it */ }
  }
}

async function runGui() {
  let SysTray;
  try {
    SysTray = require('systray2').default;
  } catch (e) {
    throw new Error('systray2 is not installed; run `npm install` first. ' +
      'The headless commands (status / open / start / stop / autostart) work without it.');
  }
  ensureHelperExecutable();
  const ctx = context(null);
  const iconFile = process.platform === 'win32' ? 'tray-icon.ico' : 'tray-icon.png';
  const icon = fs.readFileSync(path.join(REPO_DIR, 'assets', iconFile)).toString('base64');

  let lastModelJson = '';
  let currentItems = [];
  const buildMenu = (model) => {
    currentItems = model.map((m) => ({
      title: m.title,
      tooltip: '',
      checked: m.checked,
      enabled: m.enabled,
      btId: m.id,
    }));
    return {
      icon,
      title: 'bt',
      tooltip: 'browser-terminal',
      items: [
        currentItems[0],
        SysTray.separator,
        currentItems[1],
        currentItems[2],
        SysTray.separator,
        currentItems[3],
        currentItems[4],
        currentItems[5],
        SysTray.separator,
        currentItems[6],
      ],
    };
  };

  const initialModel = core.menuModel({ serverState: 'unknown', port: core.DEFAULT_PORT, autostart: false, hasConfig: !!ctx.cfg });
  lastModelJson = JSON.stringify(initialModel);
  const systray = new SysTray({ menu: buildMenu(initialModel), debug: false, copyDir: true });

  // Wait for the helper process to exist and report ready before
  // registering handlers or sending menu updates (see waitForReady).
  await waitForReady(systray);

  const refresh = async () => {
    const model = core.menuModel(await currentState(ctx));
    const json = JSON.stringify(model);
    if (json === lastModelJson) return;
    lastModelJson = json;
    await systray.sendAction({ type: 'update-menu', menu: buildMenu(model) });
  };

  let timer = null;
  systray.onClick(async (action) => {
    const id = (action.item && (action.item.btId || action.item.$id)) || null;
    const item = currentItems.find((i) => i.btId === id) ||
      currentItems.find((i) => action.item && i.title === action.item.title);
    if (!item) return;
    try {
      switch (item.btId) {
        case 'open': openInBrowser(ctx); break;
        case 'copy-token': copyToken(ctx); break;
        case 'start': await startServer(ctx); break;
        case 'stop': await stopServer(ctx); break;
        case 'autostart': await setAutostart(ctx, currentMode(ctx) === 'off'); break;
        case 'quit':
          if (timer) clearInterval(timer);
          await systray.kill(false);
          process.exit(0);
          break;
        default: break;
      }
    } catch (e) {
      console.error(`tray action ${item.btId} failed: ${e.message}`);
    }
    lastModelJson = '';
    await refresh().catch((e) => console.error(`tray refresh failed: ${e.message}`));
  });

  systray.onExit(() => process.exit(0));
  systray.onError((e) => console.error(`tray helper error: ${e.message}`));
  timer = setInterval(() => { refresh().catch(() => {}); }, 5000);
  refresh().catch(() => {});

  // Started at login by the OS unit: bring the server up with the tray.
  (async () => {
    const s = await currentState(ctx);
    if (s.serverState === 'stopped') {
      try { await startServer(ctx); } catch (e) { console.error(`auto-start failed: ${e.message}`); }
      lastModelJson = '';
      await refresh();
    }
  })();
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  if (args.command === 'gui') await runGui();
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

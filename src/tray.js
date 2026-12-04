#!/usr/bin/env node
// browser-terminal: the application. The tray and the server are
// ONE process — this app hosts the terminal server core in-process
// (src/server.js exports it) and shows the tray icon as its face.
// Starting the app starts the server; Quit stops the server and
// ends the app. There is no separate server process to manage.
//
//   node src/tray.js              the app (server + tray icon)
//   node src/tray.js status       print state (never prints the token)
//   node src/tray.js open         open the UI in the default browser
//   node src/tray.js copy-token   copy the token to the clipboard
//   node src/tray.js start|stop   start / stop the app
//   node src/tray.js autostart [on|off]  show or set login autostart
//   node src/tray.js update       check GitHub Releases for a new version
//   node src/tray.js update apply download + install it, restart the
//                                 app, roll back if it does not come up
//   (every command also accepts --config <path>)
//
// `node src/server.js` runs the same server core headless-first and
// attaches the same tray in-process when enabled; it remains as the
// entry older autostart units point at. The app is single-instance:
// a lock file next to the config (tray.lock) makes later instances
// exit quietly, so a login autostart and a manual start never show
// two icons or fight over the port.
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
// Autostart model: enabling autostart from here registers the OS
// unit (LaunchAgent / systemd / Task Scheduler) to run THIS app at
// login. A legacy registration that runs src/server.js directly is
// detected and converted, never duplicated (same unit file / task
// name).

'use strict';

const fs = require('fs');
const os = require('os');
const path = require('path');
const { execFile, spawn, spawnSync } = require('child_process');
const core = require('./tray-core');
const protocol = require('./tray-protocol');
const upd = require('./update-core');
const { LAUNCHD_LABEL, servicePlan } = require('./service-helper');
const serverCore = require('./server');
// Re-exported for tests/tray-gui-startup.test.js; the implementations
// live with the systray2 backend they belong to.
const { waitForReady, ensureHelperExecutable } = require('./tray-systray');

const REPO_DIR = path.join(__dirname, '..');
const SERVER_PATH = path.join(__dirname, 'server.js');
const TRAY_PATH = path.join(__dirname, 'tray.js');
const CURRENT_VERSION = (() => {
  try {
    return JSON.parse(fs.readFileSync(path.join(REPO_DIR, 'package.json'), 'utf8')).version || '';
  } catch (_) {
    return '';
  }
})();

// Flags may appear anywhere (the server spawns the GUI as
// `tray.js --owned --config <path>`, with no command word at all), so
// collect the bare words separately: the first is the command, and
// for autostart the second is its on/off value.
function parseArgs(argv) {
  const out = { command: 'gui', configPath: null, owned: false, value: null, updateWorker: false };
  const bare = [];
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === '--config' && i + 1 < argv.length) out.configPath = argv[++i];
    else if (argv[i] === '--owned') out.owned = true;
    else if (argv[i] === '--update-worker') out.updateWorker = true;
    else bare.push(argv[i]);
  }
  if (bare.length > 0) out.command = bare[0];
  if (out.command === 'autostart') out.value = bare[1] === 'on' ? true : bare[1] === 'off' ? false : null;
  if (out.command === 'update') out.value = bare[1] === 'apply' ? 'apply' : null;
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
    trayPath: TRAY_PATH,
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
    channel: upd.loadUpdateSettings(ctx.configPath).channel,
  };
}

function execCommand(argv) {
  return new Promise((resolve, reject) => {
    execFile(argv[0], argv.slice(1), (err) => {
      if (err) reject(new Error(`${argv.join(' ')} failed: ${err.message}`));
      else resolve();
    });
  });
}

// Execute plan commands in order. A command that fails rejects
// unless its entry is allowFail — or carries fallbackCommands,
// which are executed instead and only surface the failure when
// they fail too (Windows autostart: schtasks /create is refused on
// some machines, so the plan falls back to the Run key, Issue #38).
function runCommands(commands) {
  return commands.reduce(
    (p, c) =>
      p.then(async () => {
        try {
          await execCommand(c.argv);
        } catch (e) {
          if (c.fallbackCommands && c.fallbackCommands.length > 0) {
            try {
              await runCommands(c.fallbackCommands);
              return;
            } catch (fbErr) {
              throw new Error(`${e.message}; fallback failed too: ${fbErr.message}`);
            }
          }
          if (!c.allowFail) throw e;
        }
      }),
    Promise.resolve(),
  );
}

// Write a plan's file with the bytes its declared encoding
// requires (planFileBytes: the VBS wrapper is UTF-16LE with a BOM,
// Issue #49; everything else is plain UTF-8).
function writePlanFile(writeFile) {
  fs.mkdirSync(path.dirname(writeFile.path), { recursive: true });
  fs.writeFileSync(writeFile.path, core.planFileBytes(writeFile));
}

async function applyPlan(plan) {
  if (plan.writeFile) {
    writePlanFile(plan.writeFile);
  }
  await runCommands(plan.commands);
  if (plan.removeFile) {
    try { upd.removeFileSync(plan.removeFile); } catch (_) { /* already gone */ }
  }
}

async function setAutostart(ctx, enable) {
  const plan = core.autostartSetCommands(process.platform, ctx.planOpts, enable, currentMode(ctx));
  await applyPlan(plan);
}

function serverAgent(ctx) {
  return core.detectServerLaunchAgent(process.platform,
    { ...ctx.planOpts, uid: process.getuid ? process.getuid() : null }, modeDeps);
}

// opts (all optional, Issue #68):
//   log(line)     record the start step — the plan about to run,
//                 the spawned PID, the result. The update worker
//                 passes its update.log writer: the win32 incident's
//                 restart spawn left no record at all (no plan, no
//                 PID, no exit), so what killed the restarted server
//                 could not be proven afterwards.
//   label         prefix for those lines (default 'start').
//   viaAutostart  delegate to the OS autostart unit whenever one is
//                 registered (whatever it runs), instead of only for
//                 the legacy server registration: the retry route
//                 for a restart that did not persist. Without a
//                 registered unit it falls back to the direct
//                 launcher, and says so.
async function startServer(ctx, opts) {
  const o = opts || {};
  const note = (m) => { if (o.log) o.log(`${o.label || 'start'}: ${m}`); };
  const state = await currentState(ctx);
  if (state.serverState === 'running') {
    note('a server is already answering on the port; not starting another');
    return 'already running';
  }
  let serviceInstalled = currentMode(ctx) === 'server';
  if (o.viaAutostart) {
    serviceInstalled = core.autostartLauncherRegistered(process.platform, ctx.planOpts, modeDeps);
    note(serviceInstalled
      ? 'route: the registered autostart unit'
      : 'no autostart unit is registered; route: the direct launcher');
  }
  const plan = core.serverControlPlan(process.platform, 'start', {
    ...ctx.planOpts,
    serverAgent: serverAgent(ctx),
    serviceInstalled,
    plistPath: servicePlan(process.platform, ctx.planOpts).filePath,
    port: state.port,
  });
  note(`plan: ${core.describeStartPlan(plan)}`);
  await runCommands(plan.commands);
  if (plan.spawn) {
    // A spawn plan can carry a file to (re)write first — the
    // Windows start writes its VBS launcher (Issue #37) so the
    // spawn never runs a stale wrapper.
    if (plan.spawn.writeFile) {
      writePlanFile(plan.spawn.writeFile);
    }
    fs.mkdirSync(path.dirname(plan.spawn.logPath), { recursive: true });
    const fd = fs.openSync(plan.spawn.logPath, 'a');
    const child = spawn(plan.spawn.command, plan.spawn.args, {
      detached: true,
      stdio: ['ignore', fd, fd],
      cwd: REPO_DIR,
    });
    if (o.log) {
      // On win32 this is the launcher's PID (wscript.exe), not the
      // app's: the app's own PID is what /version reports, logged
      // by the confirmation and the persistence checks. An exit
      // seen while the caller is still alive is recorded too — for
      // the launcher that is normal (code 0 right away), for a
      // directly spawned app it is the death the incident lacked.
      note(child.pid === undefined ? 'spawn did not yield a pid' : `spawned pid ${child.pid}`);
      child.on('error', (e) => note(`spawn error: ${e.message}`));
      child.on('exit', (code, signal) => note(`spawned pid ${child.pid} exited (code ${code}, signal ${signal})`));
    }
    child.unref();
    fs.closeSync(fd);
  } else {
    note('no process is spawned from here on this route; the service manager launches the app');
  }
  // The plan ran, but that only means the OS accepted the launch:
  // the started process can still die instantly (Issue #49's
  // garbled VBS did, while this printed "started"). Verify the
  // port answers before claiming the start, and say so when it
  // does not — the log next to the config has the details.
  const up = await core.waitForServer({ host: ctx.cfg ? ctx.cfg.bind : undefined, port: state.port });
  const result = up ? 'started' : 'started but not responding';
  note(`start result: ${result}`);
  return result;
}

async function stopServer(ctx) {
  const state = await currentState(ctx);
  if (state.serverState === 'stopped') return 'already stopped';
  const plan = core.serverControlPlan(process.platform, 'stop', {
    ...ctx.planOpts,
    serverAgent: serverAgent(ctx),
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

// --- Updates (Issue #4) -------------------------------------------------------
//
// Detection is automatic (on the configured interval) and only ever
// *offers*: the menu gains an "Update available" item. Applying is an
// explicit action — the menu item or `tray.js update apply` — and
// goes: download the release bundle → verify → stage → swap the code
// (old code kept in .update-backup) → restart the server → confirm
// the server reports the new version on /version. Any failure before
// the swap leaves the install untouched; a failure after it rolls
// the backup back in and restarts the old server. Once the new
// version is confirmed the apply is final; the restart is then
// settled (same PID answering twice ~10s apart, one retry) and
// recorded separately from the update outcome (Issue #68).

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// One check against GitHub Releases. Persists the outcome (check
// time + latest version) next to the config and resolves to
// { availability, info }. Rejects on network/HTTP errors; callers
// treat that as "no news", never as an update.
async function checkLatest(ctx) {
  // BT_RELEASES_URL overrides the releases endpoint (mirrors and
  // tests); fetchLatestRelease accepts url / listUrl options.
  // The channel comes from config: update_channel = "rc" opts this
  // install into release candidates; anything else is stable-only.
  const settings = upd.loadUpdateSettings(ctx.configPath);
  const override = process.env.BT_RELEASES_URL;
  const info = await upd.fetchLatestRelease({
    channel: settings.channel,
    ...(override ? { url: override, listUrl: override } : {}),
  });
  const availability = upd.updateAvailability(CURRENT_VERSION, info, settings.channel);
  upd.writeUpdateState(ctx.configPath, {
    lastCheckMs: Date.now(),
    latestVersion: availability === 'update' || availability === 'no-asset' ? info.version : null,
  });
  return { availability, info };
}

function restoreFromBackup(entries) {
  const backup = upd.backupDir(REPO_DIR);
  for (const e of entries) {
    try { upd.removeTreeSync(path.join(REPO_DIR, e)); } catch (_) { /* best effort */ }
    try {
      if (fs.existsSync(path.join(backup, e))) fs.renameSync(path.join(backup, e), path.join(REPO_DIR, e));
    } catch (_) { /* best effort: the error that got us here is reported by the caller */ }
  }
}

async function applyUpdate(ctx, log, recordPhase) {
  const say = log || (() => {});
  const phase = recordPhase || (() => {});
  const { availability, info } = await checkLatest(ctx);
  if (availability !== 'update') return { applied: false, availability, info };
  phase('downloading', info.version);
  say(`downloading ${info.codeAsset.name} (v${info.version})`);
  const staging = upd.stagingDir(REPO_DIR);
  const backup = upd.backupDir(REPO_DIR);
  const extractDir = path.join(staging, 'extract');
  upd.removeTreeSync(staging);
  fs.mkdirSync(extractDir, { recursive: true });
  const archive = path.join(staging, info.codeAsset.name);
  const dl = await upd.downloadToFile(info.codeAsset.url, archive);
  phase('verifying', info.version);
  if (info.codeAsset.size && dl.bytes !== info.codeAsset.size) {
    throw new Error(`download size mismatch for ${info.codeAsset.name}: got ${dl.bytes}, want ${info.codeAsset.size}`);
  }
  if (!upd.verifyDigest(dl.sha256, info.codeAsset.digest)) {
    throw new Error(`checksum mismatch for ${info.codeAsset.name}; refusing to install`);
  }
  const tar = spawnSync('tar', ['-xzf', archive, '-C', extractDir], {
    encoding: 'utf8',
    shell: process.platform === 'win32',
  });
  if (tar.error || tar.status !== 0) {
    throw new Error(`failed to extract ${info.codeAsset.name}: ${tar.error ? tar.error.message : (tar.stderr || '').trim()}`);
  }
  const bundleVer = upd.bundleVersion(fs.readFileSync(path.join(extractDir, 'package.json'), 'utf8'));
  if (bundleVer !== info.version) {
    throw new Error(`bundle version ${bundleVer || '(unreadable)'} does not match the release v${info.version}; refusing to install`);
  }
  if (!fs.existsSync(path.join(extractDir, 'src', 'server.js')) || !fs.existsSync(path.join(extractDir, 'src', 'tray.js'))) {
    throw new Error('bundle is missing src/server.js or src/tray.js; refusing to install');
  }
  // Dependencies: reinstall inside staging when the lockfile changed,
  // so a failed install aborts before the live tree is touched. When
  // the lockfile is unchanged the live node_modules already matches.
  const readOrNull = (p) => {
    try { return fs.readFileSync(p, 'utf8'); } catch (_) { return null; }
  };
  let includeNodeModules = false;
  if (readOrNull(path.join(extractDir, 'package-lock.json')) !== readOrNull(path.join(REPO_DIR, 'package-lock.json'))) {
    phase('installing-dependencies', info.version);
    say('dependencies changed; running npm install for the new version');
    const npm = spawnSync(process.platform === 'win32' ? 'npm.cmd' : 'npm',
      ['install', '--omit=dev', '--no-audit', '--no-fund'],
      { cwd: extractDir, encoding: 'utf8', shell: process.platform === 'win32' });
    if (npm.error || npm.status !== 0) {
      throw new Error('npm install for the new version failed; nothing was changed');
    }
    includeNodeModules = true;
  }
  const entries = upd.swapEntries(fs.readdirSync(extractDir), includeNodeModules);

  const wasRunning = (await currentState(ctx)).serverState === 'running';
  if (wasRunning) {
    phase('stopping-server', info.version);
    // Session guard (second line of defence after the tray menu):
    // stopping the app destroys every session, including work in
    // progress (an agent CLI, a long build). Ask the running server
    // how many sessions are live and refuse to proceed while any
    // exist — or when the count cannot be established at all.
    const active = await upd.fetchActiveSessionCount({
      host: ctx.cfg ? ctx.cfg.bind : undefined,
      port: ctx.cfg ? ctx.cfg.port : core.DEFAULT_PORT,
      token: ctx.cfg ? ctx.cfg.token : '',
    });
    if (active === null) {
      throw new Error('could not check for running sessions; update aborted, nothing was changed');
    }
    if (active > 0) {
      throw new Error(`update aborted: ${active} session${active === 1 ? ' is' : 's are'} still running; end them and retry — nothing was changed`);
    }
    await stopServer(ctx);
    // The stop plan can silently fail to stop the server (Issue #11:
    // a launchd-hosted server the pkill fallback cannot match). Never
    // swap files under a server that is still running — abort before
    // anything on disk has changed.
    let stopped = false;
    for (let i = 0; i < 20 && !stopped; i++) {
      if ((await currentState(ctx)).serverState === 'stopped') stopped = true;
      else await sleep(500);
    }
    if (!stopped) {
      throw new Error('the running server could not be stopped; update aborted, nothing was changed');
    }
  }
  phase('swapping', info.version);
  upd.removeTreeSync(backup);
  fs.mkdirSync(backup, { recursive: true });
  try {
    for (const e of entries) {
      const live = path.join(REPO_DIR, e);
      if (fs.existsSync(live)) {
        fs.mkdirSync(path.dirname(path.join(backup, e)), { recursive: true });
        fs.renameSync(live, path.join(backup, e));
      }
    }
    for (const e of entries) {
      const live = path.join(REPO_DIR, e);
      fs.mkdirSync(path.dirname(live), { recursive: true });
      fs.renameSync(path.join(extractDir, e), live);
    }
  } catch (e) {
    restoreFromBackup(entries);
    if (wasRunning) {
      await startServer(ctx, { log: say, label: 'rollback restart' })
        .catch((err) => say(`rollback restart: start failed: ${err.message}`));
    }
    throw new Error(`file swap failed (${e.message}); the previous version was restored`);
  }
  phase('restarting', info.version);
  say(`v${info.version} installed; restarting the server`);
  const identify = () => upd.fetchServerIdentity({
    host: ctx.cfg ? ctx.cfg.bind : undefined,
    port: ctx.cfg ? ctx.cfg.port : core.DEFAULT_PORT,
    token: ctx.cfg ? ctx.cfg.token : '',
  });
  let confirmed = !wasRunning;
  if (wasRunning) {
    // Issue #68: every part of the restart is logged — the plan and
    // the spawned PID (startServer), then who answered.
    await startServer(ctx, { log: say, label: 'restart' })
      .catch((e) => say(`restart: start failed: ${e.message}`));
    let answered = null;
    for (let i = 0; i < 20 && !confirmed; i++) {
      answered = await identify();
      if (answered && answered.version === info.version) confirmed = true;
      else await sleep(500);
    }
    say(confirmed
      ? `restart: confirmation: v${info.version} answered (pid ${answered.pid === null ? 'unknown' : answered.pid})`
      : `restart: confirmation FAILED: v${info.version} did not answer within 10s (last check: ${upd.describeIdentity(answered)})`);
  } else {
    say('restart: the server was not running before the update; nothing to restart');
  }
  if (!confirmed) {
    say(`restart: rolling back to v${CURRENT_VERSION}`);
    await stopServer(ctx).catch(() => {});
    restoreFromBackup(entries);
    if (wasRunning) {
      await startServer(ctx, { log: say, label: 'rollback restart' })
        .catch((e) => say(`rollback restart: start failed: ${e.message}`));
    }
    throw new Error(`the new server did not come up as v${info.version}; rolled back to v${CURRENT_VERSION}`);
  }
  upd.removeTreeSync(staging);
  upd.removeTreeSync(backup);
  upd.writeUpdateState(ctx.configPath, { lastCheckMs: Date.now(), latestVersion: null });
  // Issue #68: one answer proved the new version can start — not
  // that it stays up (on win32 it answered once and was gone
  // seconds later, with "updated" already recorded). Settle the
  // restart before the final record is written: the same PID must
  // answer two checks ~10s apart; if not, the start is retried once
  // through the autostart launcher route. The update is applied
  // either way — from here on nothing rolls back — and the restart
  // state is reported separately.
  let restart = { state: 'not-needed', pid: null, message: null };
  if (wasRunning) {
    phase('confirming-restart', info.version);
    restart = await upd.settleRestart(
      { version: info.version, delayMs: upd.restartPersistDelayMs(process.env) },
      {
        identify,
        sleep,
        log: say,
        retryStart: () => startServer(ctx, { log: say, label: 'restart retry', viaAutostart: true }),
      },
    );
  }
  return { applied: true, version: info.version, restart };
}

// Run the apply and persist its outcome (Issue #14): the caller's
// terminal may not survive the server restart, so the result must be
// readable afterwards via status.
//
// Issue #48: the outcome used to be written only at the very end,
// so a worker that vanished mid-apply (its download promise never
// settled and the process exited with the event loop drained)
// left NO record at all — status showed nothing and the log just
// stopped. The apply now writes an in-progress record BEFORE it
// starts and rewrites it at every phase boundary (synchronously,
// via writeUpdateResult): whatever happens to the worker, the
// file shows the phase it reached and when it last reported, and
// status flags a record whose heartbeat went stale as a stalled
// apply. The terminal record (updated / failed) replaces it.
async function applyUpdateRecorded(ctx, log) {
  const fromVersion = CURRENT_VERSION;
  const startedAt = new Date().toISOString();
  let targetVersion = null;
  const recordPhase = (phaseName, toVersion) => {
    if (toVersion) targetVersion = toVersion;
    try {
      upd.writeUpdateResult(ctx.configPath, {
        at: startedAt,
        fromVersion,
        toVersion: targetVersion,
        outcome: 'in-progress',
        phase: phaseName,
        heartbeatAt: new Date().toISOString(),
        message: null,
      });
    } catch (_) { /* progress records are best effort; the apply goes on */ }
  };
  recordPhase('starting');
  try {
    const r = await applyUpdate(ctx, log, recordPhase);
    if (r.applied) {
      // Issue #68: "the update succeeded" and "the server is back"
      // are recorded separately. An unconfirmed restart is still an
      // updated install; its message is what status surfaces.
      upd.writeUpdateResult(ctx.configPath, {
        at: new Date().toISOString(),
        fromVersion,
        toVersion: r.version,
        outcome: 'updated',
        restart: r.restart.state,
        message: r.restart.message,
      });
    }
    return r;
  } catch (e) {
    try {
      upd.writeUpdateResult(ctx.configPath, {
        at: new Date().toISOString(), fromVersion, toVersion: null, outcome: 'failed', message: e.message,
      });
    } catch (_) { /* the original error matters more */ }
    throw e;
  }
}

// Launch the apply as a detached worker and return its log path.
// Issue #14: an apply running inside a bt session (or in the
// server-owned tray) is killed when the server stops — the old
// process group gets SIGHUP with its PTY — leaving the server down
// with nobody left to restart it. A detached worker has no
// controlling terminal and survives the stop/start cycle.
function launchDetachedApply(ctx) {
  const dir = path.dirname(ctx.configPath);
  fs.mkdirSync(dir, { recursive: true });
  const logPath = upd.updateLogPath(ctx.configPath);
  const fd = fs.openSync(logPath, 'a');
  try {
    const child = spawn(process.execPath,
      [TRAY_PATH, 'update', 'apply', '--update-worker', '--config', ctx.configPath],
      { detached: true, stdio: ['ignore', fd, fd], cwd: REPO_DIR });
    child.unref();
  } finally {
    fs.closeSync(fd);
  }
  return logPath;
}

// --- Headless subcommands ---------------------------------------------------

async function runHeadless(args) {
  const ctx = context(args.configPath);
  if (ctx.cfgError) console.error(`warning: ${ctx.cfgError}`);
  switch (args.command) {
    case 'status': {
      const s = await currentState(ctx);
      console.log(`config: ${ctx.configPath} (${ctx.cfg ? 'present' : 'not created yet'})`);
      console.log(`version: v${CURRENT_VERSION}`);
      console.log(`server: ${s.serverState} (port ${s.port})`);
      console.log(`autostart: ${currentMode(ctx)}`);
      const ust = upd.readUpdateState(ctx.configPath);
      if (upd.isNewerVersion(ust.latestVersion, CURRENT_VERSION, upd.loadUpdateSettings(ctx.configPath).channel)) {
        console.log(`update: v${ust.latestVersion} available (node src/tray.js update apply)`);
      }
      const resultLine = upd.formatUpdateResult(upd.readUpdateResult(ctx.configPath), Date.now());
      if (resultLine) console.log(resultLine);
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
    case 'update': {
      if (args.value === 'apply') {
        if (!args.updateWorker) {
          // Detach (Issue #14): this terminal belongs to the server
          // being restarted, so the apply itself must not run here.
          const { availability, info } = await checkLatest(ctx);
          if (availability !== 'update') {
            if (availability === 'no-asset') {
              console.log(`v${info.version} exists but its release has no installable bundle (${upd.codeBundleAssetName(info.version)})`);
            } else if (availability === 'unknown' || !info) {
              console.log('no releases are published yet — nothing to apply');
            } else {
              console.log(`already up to date (v${CURRENT_VERSION})`);
            }
            return;
          }
          const logPath = launchDetachedApply(ctx);
          console.log(`updating to v${info.version} in the background (detached, so it survives the server restart)`);
          console.log(`progress log: ${logPath}`);
          console.log('the result is recorded — check with: node src/tray.js status');
          return;
        }
        // The worker's lines land in update.log; each carries its
        // time, so the restart record shows not just which process
        // answered but when (Issue #68).
        const r = await applyUpdateRecorded(ctx, (m) => console.log(`[${new Date().toISOString()}] ${m}`));
        if (r.applied) {
          if (r.restart.state === 'unconfirmed') {
            console.log(`updated to v${r.version}, but the ${r.restart.message}`);
          } else if (r.restart.state === 'not-needed') {
            console.log(`updated to v${r.version}; the server was not running, so nothing was restarted`);
          } else if (r.restart.state === 'recovered') {
            console.log(`updated to v${r.version}; the server was restarted on the new version (the first start did not persist; one retry did)`);
          } else {
            console.log(`updated to v${r.version}; the server was restarted on the new version`);
          }
          console.log('note: a tray icon already running still uses the old code — quit and relaunch it to pick up the new tray');
        } else if (r.availability === 'no-asset') {
          console.log(`v${r.info.version} exists but its release has no installable bundle (${upd.codeBundleAssetName(r.info.version)})`);
        } else if (r.availability === 'unknown' || !r.info) {
          console.log('no releases are published yet — nothing to apply');
        } else {
          console.log(`already up to date (v${CURRENT_VERSION})`);
        }
        return;
      }
      const { availability, info } = await checkLatest(ctx);
      console.log(`current: v${CURRENT_VERSION}`);
      if (info) console.log(`latest release: v${info.version} (${info.tagName})`);
      else console.log('latest release: (none published yet)');
      if (availability === 'update') console.log('update available — run: node src/tray.js update apply');
      else if (availability === 'no-asset') console.log('a newer release exists but has no installable bundle asset');
      else if (availability === 'current') console.log('up to date');
      const resultLine = upd.formatUpdateResult(upd.readUpdateResult(ctx.configPath), Date.now());
      if (resultLine) console.log(resultLine);
      return;
    }
    default:
      console.error(`unknown command: ${args.command} (want status | open | copy-token | start | stop | autostart | update | no argument for the tray)`);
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
      if (fs.readFileSync(lockPath, 'utf8').trim() === String(process.pid)) upd.removeFileSync(lockPath);
    } catch (_) { /* already gone */ }
  };
  process.on('exit', release);
  return { path: lockPath, release };
}

// --- Tray GUI -----------------------------------------------------------------

// The GUI is a thin controller over a swappable backend (see
// src/tray-protocol.js): it owns the state polling and the action
// dispatch; the backend owns the platform's tray rendering and
// reports clicks back by item id.
//
//   backend.start(entries)   show the tray; resolves once it is up
//   backend.setMenu(entries) re-render after a state change
//   backend.onClick(fn(id))  a menu item was chosen
//   backend.onExit(fn)       the tray helper went away
//   backend.quit()           shut the helper down (Quit item)

// Append a tray diagnostic to tray.log next to the config (and
// echo it to stderr, where these lines have always gone). The
// tray must never take the server down with it (Issue #50), so
// its failures need a durable record, not just a dying process's
// last words. Logging NEVER throws — not even when stderr is a
// broken handle in the windowless Windows launch, where a
// throwing console.error inside a click handler's catch would
// escape as an unhandled rejection and kill the app (the rc.14
// audit of the rc.13 click death).
function trayLogPath(ctx) {
  return path.join(path.dirname(ctx.configPath), 'tray.log');
}

function logTray(ctx, message) {
  const line = `[${new Date().toISOString()}] ${message}`;
  try { console.error(line); } catch (_) { /* the file line below still happens */ }
  try {
    fs.appendFileSync(trayLogPath(ctx), `${line}\n`);
  } catch (_) { /* the stderr line already happened */ }
}

// Who this process is, for the tray attach lines (Issue #68): an
// update replaces the app, and without the PID a tray.log line
// could not be attributed to the old or the new instance.
function trayProcessTag() {
  return core.processTag({ pid: process.pid, ppid: process.ppid, execPath: process.execPath, installDir: REPO_DIR });
}

function createBackend(ctx) {
  if (protocol.backendForPlatform(process.platform) === 'darwin-swift') {
    return require('./tray-darwin').createDarwinBackend({ repoDir: REPO_DIR });
  }
  return require('./tray-systray').createSystrayBackend({ repoDir: REPO_DIR, log: (m) => logTray(ctx, m) });
}

// The menu state when THIS process hosts the server core: the state
// is read from the in-process control, not probed over HTTP.
function guiState(ctx, control) {
  return {
    serverState: control.state(),
    port: control.port() || (ctx.cfg ? ctx.cfg.port : core.DEFAULT_PORT),
    autostart: currentMode(ctx) !== 'off',
    hasConfig: true,
    channel: upd.loadUpdateSettings(ctx.configPath).channel,
  };
}

// Attach the tray GUI to a server control running in THIS process.
// The tray and the server are one application: Quit stops the core
// and ends the process. The helper going away does NOT (Issue
// #50): it is logged to tray.log and the tray is restarted once;
// the server keeps serving either way.
// opts: { ctx, control, lock?, onQuit? } — onQuit runs after cleanup
// (default: exit the process). Returns { attached, quit }.
async function attachTrayGui(opts) {
  const { ctx, control } = opts;
  const onQuit = opts.onQuit || (() => process.exit(0));
  let backend = null;

  const plan = core.trayStartupPlan({
    platform: process.platform,
    trayEnabled: true,
    env: process.env,
    modulePresent: (name) => {
      try { require.resolve(name); return true; } catch (_) { return false; }
    },
  });
  if (plan.action === 'skip') {
    console.log(`tray: not started (${plan.reason})`);
    return { attached: false, quit: async () => {} };
  }

  // Update offers (Issue #4): seeded from the persisted last check so
  // a known update is offered immediately, then kept fresh by the
  // periodic check below. Detection never applies anything.
  const persisted = upd.readUpdateState(ctx.configPath);
  let updateAvailableVersion = upd.isNewerVersion(persisted.latestVersion, CURRENT_VERSION, upd.loadUpdateSettings(ctx.configPath).channel)
    ? persisted.latestVersion
    : null;
  let updateApplying = false;
  let applyStartedAtMs = 0;
  let checkBackoffUntil = 0;

  // The current menu model, from live state. The systray2 helper
  // applies item state (checked / enabled) when it CREATES the
  // items and can never add items afterwards (Issue #50), so the
  // initial model must be the real one — the placeholder model
  // this used to start from (autostart: false, no channel, no
  // update offer) was frozen into the menu for the whole session.
  const buildModel = () => core.menuModel({
    ...guiState(ctx, control),
    update: updateAvailableVersion
      ? {
          version: updateAvailableVersion,
          applying: updateApplying,
          blockedBySessions: control.activeSessions ? control.activeSessions() : 0,
        }
      : null,
  });
  const initialModel = buildModel();
  let lastModelJson = JSON.stringify(initialModel);
  // The tray icon carries a "!" badge while an update is offered,
  // so the user notices without opening the menu.
  let badgeShown = null;
  const syncBadge = async () => {
    const want = !!updateAvailableVersion;
    if (want === badgeShown) return;
    badgeShown = want;
    if (backend && backend.setUpdateBadge) {
      try { await backend.setUpdateBadge(want); } catch (_) { /* icon stays as-is */ }
    }
  };
  let timer = null;
  let checkTimer = null;
  let quitting = false;

  const quit = async () => {
    if (quitting) return;
    quitting = true;
    if (timer) clearInterval(timer);
    if (checkTimer) clearInterval(checkTimer);
    try { await control.stop(); } catch (_) { /* already stopped */ }
    if (backend) { try { await backend.quit(); } catch (_) { /* helper already gone */ } }
    if (opts.lock) { try { opts.lock.release(); } catch (_) { /* already released */ } }
    await onQuit();
  };

  const refresh = async () => {
    // Issue #32: a detached apply that fails BEFORE stopping this
    // process (e.g. npm install) leaves the menu on "Updating..."
    // forever, because nothing here learns the outcome. The worker
    // persists it in update-result.json — watch for a result at or
    // after the apply this process launched and clear the flag.
    if (updateApplying && applyStartedAtMs) {
      const result = upd.readUpdateResult(ctx.configPath);
      if (upd.applyOutcomeRecorded(result, applyStartedAtMs)) {
        updateApplying = false;
        applyStartedAtMs = 0;
        console.log(`update: apply finished: ${upd.formatUpdateResult(result)}`);
      }
    }
    const model = buildModel();
    const json = JSON.stringify(model);
    if (json !== lastModelJson) {
      lastModelJson = json;
      if (backend) await backend.setMenu(protocol.menuEntries(model));
    }
    await syncBadge();
  };

  const runScheduledCheck = async () => {
    if (Date.now() < checkBackoffUntil) return;
    const settings = upd.loadUpdateSettings(ctx.configPath);
    const st = upd.readUpdateState(ctx.configPath);
    if (!upd.shouldCheck(Date.now(), st.lastCheckMs, settings)) return;
    try {
      const { availability, info } = await checkLatest(ctx);
      updateAvailableVersion = availability === 'update' ? info.version : null;
      lastModelJson = '';
      await refresh();
    } catch (_) {
      // Offline / GitHub unreachable: stay quiet and retry in an hour
      // (in-memory only; the persisted cadence is untouched).
      checkBackoffUntil = Date.now() + 60 * 60 * 1000;
    }
  };

  const dispatchClick = async (id) => {
    // Bracket every action in tray.log (Issue #50, rc.14): the
    // backend already recorded the raw click; "start" with no
    // matching "done" localizes a death to inside the action —
    // and for Quit, start-with-no-done plus a gone process is
    // exactly what a genuine Quit looks like, which is what makes
    // a misroute distinguishable from one.
    logTray(ctx, `tray action start: ${id}`);
    try {
      switch (id) {
        case 'open': openInBrowser(ctx); break;
        case 'copy-token': copyToken(ctx); break;
        case 'start': await control.start(); break;
        case 'stop': await control.stop(); break;
        case 'autostart': await setAutostart(ctx, currentMode(ctx) === 'off'); break;
        case 'channel': {
          // Toggle stable <-> rc, persist just that config line,
          // then re-check immediately so the update offer (if any)
          // reflects the new channel without waiting for the timer.
          const now = upd.loadUpdateSettings(ctx.configPath).channel;
          const next = upd.setUpdateChannel(ctx.configPath, now === 'rc' ? 'stable' : 'rc');
          console.log(`developer mode ${next === 'rc' ? 'on' : 'off'} (update channel: ${next})`);
          // Flip the checkmark NOW, before the network re-check:
          // awaiting the check first made the click look like it
          // did nothing until the fetch finished (owner report,
          // 2026-12-03). The post-switch refresh below re-renders
          // again once the offer is known.
          lastModelJson = '';
          await refresh();
          try {
            const { availability, info } = await checkLatest(ctx);
            updateAvailableVersion = availability === 'update' ? info.version : null;
          } catch (e) {
            logTray(ctx, `update check after channel change failed: ${e.message}`);
          }
          break;
        }
        case 'update': {
          if (updateApplying) break;
          updateApplying = true;
          applyStartedAtMs = Date.now();
          lastModelJson = '';
          await refresh();
          try {
            // Detached (Issue #14): the worker stops this very
            // process to swap the files, so the apply must not run
            // inside it. The worker records the result; the
            // restarted app shows it via `tray.js status`.
            const logPath = launchDetachedApply(ctx);
            console.log(`update: applying in the background; progress log: ${logPath}`);
          } catch (e) {
            logTray(ctx, `update failed: ${e.message}`);
            updateApplying = false;
            applyStartedAtMs = 0;
          }
          break;
        }
        case 'quit':
          await quit();
          return;
        default: break;
      }
    } catch (e) {
      logTray(ctx, `tray action ${id} failed: ${e.message}`);
    }
    lastModelJson = '';
    await refresh().catch((e) => logTray(ctx, `tray refresh failed: ${e.message}`));
    logTray(ctx, `tray action done: ${id}`);
  };

  // (Re)create the backend and attach it to the current model.
  // The helper going away is NOT an app exit (Issue #50 — on
  // Windows it took the server with it, twice on the owner's
  // machine): it is logged to tray.log, and the tray is restarted
  // ONCE; if that fails the app simply continues without a tray.
  // A generation counter keeps a stale backend's exit from being
  // mistaken for the current one's.
  let backendGeneration = 0;
  let trayRestarted = false;
  const startBackend = async () => {
    const b = createBackend(ctx);
    backend = b;
    const generation = ++backendGeneration;
    b.onClick(dispatchClick);
    b.onExit(() => {
      if (quitting || generation !== backendGeneration) return;
      logTray(ctx, `tray: the helper exited (app pid=${process.pid}); the server keeps running without the tray for now`);
      if (trayRestarted) return;
      trayRestarted = true;
      setTimeout(() => {
        if (quitting) return;
        startBackend()
          .then(() => {
            logTray(ctx, `tray: gui re-attached after the helper exit (${trayProcessTag()})`);
            return refresh().catch(() => {});
          })
          .catch((e) => logTray(ctx, `tray: restart failed (${e.message}); continuing without the tray`));
      }, 2000);
    });
    await b.start(protocol.menuEntries(buildModel()));
  };

  try {
    await startBackend();
  } catch (e) {
    // Into tray.log, not only stderr (Issue #68): a new instance
    // whose helper never became ready used to leave no trace in the
    // file at all, which reads exactly like "no new instance".
    logTray(ctx, `tray: failed to start (${e.message}); the server is unaffected (${trayProcessTag()})`);
    return { attached: false, quit: async () => {} };
  }
  console.log('tray: started with the server (same process; Quit stops both)');
  // Prove the diagnostic log itself on every healthy start (Issue
  // #50, rc.14): rc.13 wrote tray.log only on failures, so when
  // the owner's Windows tray died on a click and NO tray.log
  // existed anywhere, "nothing was logged" and "logging is
  // broken" were indistinguishable. This line's presence in the
  // file — at a path this line names — settles which world the
  // next incident happens in before it happens.
  // The line also says WHICH process attached — pid, parent pid,
  // exe and install path (Issue #68).
  logTray(ctx, `tray: gui attached (${trayProcessTag()}; tray log: ${trayLogPath(ctx)})`);

  timer = setInterval(() => { refresh().catch((e) => logTray(ctx, `tray refresh failed: ${e.message}`)); }, 5000);
  checkTimer = setInterval(() => { runScheduledCheck().catch(() => {}); }, 60000);
  refresh().catch(() => {});
  runScheduledCheck().catch(() => {});

  return { attached: true, quit };
}

// The application entry: host the server core in this process and
// attach the tray GUI to it. One process, one lifecycle — starting
// the app starts the server, Quit ends both.
async function runGui(args) {
  const ctx = context(args.configPath);

  // One app instance per machine: a second launch (login autostart
  // racing a manual start) exits quietly instead of fighting over
  // the port and the icon.
  const lock = acquireTrayLock(ctx);
  if (!lock) {
    console.log('another browser-terminal tray is already running; this instance exits');
    return;
  }

  const control = serverCore.createServerControl(ctx.configPath);

  // Something already serving (a legacy standalone server, or an app
  // instance the lock did not cover): do not start a second core.
  const probe = ctx.cfgError
    ? 'unknown'
    : await core.probeServer({ host: ctx.cfg ? ctx.cfg.bind : undefined, port: ctx.cfg ? ctx.cfg.port : core.DEFAULT_PORT });
  if (probe === 'running') {
    console.log('a browser-terminal server is already running; this instance exits');
    lock.release();
    return;
  }

  try {
    await control.start();
  } catch (e) {
    console.error(e.message);
    lock.release();
    process.exitCode = 1;
    return;
  }

  let exiting = false;
  const shutdown = async () => {
    if (exiting) return;
    exiting = true;
    try { await control.stop(); } catch (_) { /* already stopped */ }
    lock.release();
    process.exit(0);
  };
  process.on('SIGINT', shutdown);
  process.on('SIGTERM', shutdown);

  await attachTrayGui({ ctx, control, lock });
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

module.exports = { parseArgs, context, runCommands, waitForReady, ensureHelperExecutable, attachTrayGui, acquireTrayLock };

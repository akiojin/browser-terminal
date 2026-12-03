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
//   node src/tray.js update       check GitHub Releases for a new version
//   node src/tray.js update apply download + install it, restart the
//                                 server, roll back if it does not come up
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
const upd = require('./update-core');
const { LAUNCHD_LABEL, servicePlan } = require('./service-helper');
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

function serverAgent(ctx) {
  return core.detectServerLaunchAgent(process.platform,
    { ...ctx.planOpts, uid: process.getuid ? process.getuid() : null }, modeDeps);
}

async function startServer(ctx) {
  const state = await currentState(ctx);
  if (state.serverState === 'running') return 'already running';
  const plan = core.serverControlPlan(process.platform, 'start', {
    ...ctx.planOpts,
    serverAgent: serverAgent(ctx),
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
// the backup back in and restarts the old server.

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
  const availability = upd.updateAvailability(CURRENT_VERSION, info);
  upd.writeUpdateState(ctx.configPath, {
    lastCheckMs: Date.now(),
    latestVersion: availability === 'update' || availability === 'no-asset' ? info.version : null,
  });
  return { availability, info };
}

function restoreFromBackup(entries) {
  const backup = upd.backupDir(REPO_DIR);
  for (const e of entries) {
    try { fs.rmSync(path.join(REPO_DIR, e), { recursive: true, force: true }); } catch (_) { /* best effort */ }
    try {
      if (fs.existsSync(path.join(backup, e))) fs.renameSync(path.join(backup, e), path.join(REPO_DIR, e));
    } catch (_) { /* best effort: the error that got us here is reported by the caller */ }
  }
}

async function applyUpdate(ctx, log) {
  const say = log || (() => {});
  const { availability, info } = await checkLatest(ctx);
  if (availability !== 'update') return { applied: false, availability, info };
  say(`downloading ${info.codeAsset.name} (v${info.version})`);
  const staging = upd.stagingDir(REPO_DIR);
  const backup = upd.backupDir(REPO_DIR);
  const extractDir = path.join(staging, 'extract');
  fs.rmSync(staging, { recursive: true, force: true });
  fs.mkdirSync(extractDir, { recursive: true });
  const archive = path.join(staging, info.codeAsset.name);
  const dl = await upd.downloadToFile(info.codeAsset.url, archive);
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
  fs.rmSync(backup, { recursive: true, force: true });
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
    if (wasRunning) await startServer(ctx).catch(() => {});
    throw new Error(`file swap failed (${e.message}); the previous version was restored`);
  }
  say(`v${info.version} installed; restarting the server`);
  let confirmed = !wasRunning;
  if (wasRunning) {
    await startServer(ctx).catch(() => {});
    for (let i = 0; i < 20 && !confirmed; i++) {
      const v = await upd.fetchServerVersion({
        host: ctx.cfg ? ctx.cfg.bind : undefined,
        port: ctx.cfg ? ctx.cfg.port : core.DEFAULT_PORT,
        token: ctx.cfg ? ctx.cfg.token : '',
      });
      if (v === info.version) confirmed = true;
      else await sleep(500);
    }
  }
  if (!confirmed) {
    await stopServer(ctx).catch(() => {});
    restoreFromBackup(entries);
    if (wasRunning) await startServer(ctx).catch(() => {});
    throw new Error(`the new server did not come up as v${info.version}; rolled back to v${CURRENT_VERSION}`);
  }
  fs.rmSync(staging, { recursive: true, force: true });
  fs.rmSync(backup, { recursive: true, force: true });
  upd.writeUpdateState(ctx.configPath, { lastCheckMs: Date.now(), latestVersion: null });
  return { applied: true, version: info.version };
}

// Run the apply and persist its outcome (Issue #14): the caller's
// terminal may not survive the server restart, so the result must be
// readable afterwards via status.
async function applyUpdateRecorded(ctx, log) {
  const fromVersion = CURRENT_VERSION;
  try {
    const r = await applyUpdate(ctx, log);
    if (r.applied) {
      upd.writeUpdateResult(ctx.configPath, {
        at: new Date().toISOString(), fromVersion, toVersion: r.version, outcome: 'updated', message: null,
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
      if (upd.isNewerVersion(ust.latestVersion, CURRENT_VERSION)) {
        console.log(`update: v${ust.latestVersion} available (node src/tray.js update apply)`);
      }
      const resultLine = upd.formatUpdateResult(upd.readUpdateResult(ctx.configPath));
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
        const r = await applyUpdateRecorded(ctx, (m) => console.log(m));
        if (r.applied) {
          console.log(`updated to v${r.version}; the server was restarted on the new version`);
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
      const resultLine = upd.formatUpdateResult(upd.readUpdateResult(ctx.configPath));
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

  // Update offers (Issue #4): seeded from the persisted last check so
  // a known update is offered immediately, then kept fresh by the
  // periodic check below. Detection never applies anything.
  const persisted = upd.readUpdateState(ctx.configPath);
  let updateAvailableVersion = upd.isNewerVersion(persisted.latestVersion, CURRENT_VERSION)
    ? persisted.latestVersion
    : null;
  let updateApplying = false;
  let checkBackoffUntil = 0;

  const initialModel = core.menuModel({ serverState: 'unknown', port: core.DEFAULT_PORT, autostart: false, hasConfig: !!ctx.cfg });
  let lastModelJson = JSON.stringify(initialModel);
  let timer = null;
  let checkTimer = null;
  let quitting = false;

  const quit = async () => {
    if (quitting) return;
    quitting = true;
    if (timer) clearInterval(timer);
    if (checkTimer) clearInterval(checkTimer);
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
    const model = core.menuModel({
      ...state,
      update: updateAvailableVersion ? { version: updateAvailableVersion, applying: updateApplying } : null,
    });
    const json = JSON.stringify(model);
    if (json === lastModelJson) return;
    lastModelJson = json;
    await backend.setMenu(protocol.menuEntries(model));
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

  backend.onClick(async (id) => {
    try {
      switch (id) {
        case 'open': openInBrowser(ctx); break;
        case 'copy-token': copyToken(ctx); break;
        case 'start': await startServer(ctx); break;
        case 'stop': await stopServer(ctx); break;
        case 'autostart': await setAutostart(ctx, currentMode(ctx) === 'off'); break;
        case 'channel': {
          // Toggle stable <-> rc, persist just that config line,
          // then re-check immediately so the update offer (if any)
          // reflects the new channel without waiting for the timer.
          const now = upd.loadUpdateSettings(ctx.configPath).channel;
          const next = upd.setUpdateChannel(ctx.configPath, now === 'rc' ? 'stable' : 'rc');
          console.log(`update channel: ${next}`);
          try {
            const { availability, info } = await checkLatest(ctx);
            updateAvailableVersion = availability === 'update' ? info.version : null;
          } catch (e) {
            console.error(`update check after channel change failed: ${e.message}`);
          }
          break;
        }
        case 'update': {
          if (updateApplying) break;
          updateApplying = true;
          lastModelJson = '';
          await refresh();
          try {
            // Detached (Issue #14): this tray is owned by the server
            // being restarted and may not survive it. The worker
            // applies the update and records the result; the
            // restarted server spawns a fresh tray on the new code.
            const logPath = launchDetachedApply(ctx);
            console.log(`update: applying in the background; progress log: ${logPath}`);
          } catch (e) {
            console.error(`update failed: ${e.message}`);
            updateApplying = false;
          }
          break;
        }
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
  checkTimer = setInterval(() => { runScheduledCheck().catch(() => {}); }, 60000);
  refresh().catch(() => {});
  runScheduledCheck().catch(() => {});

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

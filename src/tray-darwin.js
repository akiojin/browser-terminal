// macOS tray backend: drives the native Swift menu bar helper
// (native/macos/BtTray.swift) over a JSON-lines protocol on its
// stdin/stdout. See src/tray-protocol.js for the wire format and the
// helper resolution plan; this file executes the plan (filesystem,
// swiftc) and owns the helper process.
//
// Helper resolution, in order:
//   1. the bundled universal binary (CI-built, shipped in releases)
//   2. a cached build that is at least as new as the source
//   3. compile the source with swiftc into ~/.cache/browser-terminal
//   4. fail with an error naming what is missing
//
// Unlike systray2, the child handle exists the moment we spawn it,
// so there is no null-handle window; the ready gate below exists to
// turn a helper that cannot start (not executable, no GUI session)
// into a diagnosable error instead of a hang.

'use strict';

const fs = require('fs');
const os = require('os');
const path = require('path');
const readline = require('readline');
const { spawn, spawnSync } = require('child_process');
const protocol = require('./tray-protocol');

function statMtimeMs(p) {
  try {
    return fs.statSync(p).mtimeMs;
  } catch (_) {
    return null;
  }
}

function findSwiftc() {
  const r = spawnSync('swiftc', ['--version'], { stdio: 'ignore' });
  return !r.error && r.status === 0 ? 'swiftc' : null;
}

// Resolve (building if needed) the helper binary path. Throws an
// Error whose message says exactly what is missing.
function resolveDarwinHelperPath(repoDir, homeDir) {
  const bundledPath = protocol.darwinBundledHelperPath(repoDir);
  const sourcePath = protocol.darwinHelperSourcePath(repoDir);
  const cachePath = protocol.darwinCachedHelperPath(homeDir);
  const plan = protocol.darwinHelperPlan({
    bundledPath,
    cachePath,
    sourcePath,
    bundledExists: fs.existsSync(bundledPath),
    cacheMtimeMs: statMtimeMs(cachePath),
    sourceMtimeMs: statMtimeMs(sourcePath),
    swiftc: findSwiftc(),
  });
  if (plan.action === 'use') return plan.path;
  if (plan.action === 'error') throw new Error(plan.message);
  // plan.action === 'build'
  fs.mkdirSync(path.dirname(plan.outPath), { recursive: true });
  const r = spawnSync(plan.argv[0], plan.argv.slice(1), { encoding: 'utf8' });
  if (r.error || r.status !== 0) {
    const detail = (r.stderr || '').trim().split('\n').slice(0, 5).join('\n');
    throw new Error(
      `failed to compile the macOS tray helper (${plan.argv.join(' ')}): ` +
      `${r.error ? r.error.message : 'exit code ' + r.status}` + (detail ? `\n${detail}` : ''));
  }
  try { fs.chmodSync(plan.outPath, 0o755); } catch (_) { /* swiftc output is already +x */ }
  return plan.outPath;
}

class DarwinTrayBackend {
  constructor(opts) {
    this.helperPath = opts.helperPath;
    this.repoDir = opts.repoDir || null;
    this.iconPath = opts.iconPath;
    this.lastEntries = null;
    this.child = null;
    this.clickHandler = null;
    this.exitHandler = null;
    this.quitting = false;
    this.stderrTail = [];
  }

  onClick(fn) { this.clickHandler = fn; }
  onExit(fn) { this.exitHandler = fn; }

  start(entries) {
    const child = spawn(this.helperPath, [], { stdio: ['pipe', 'pipe', 'pipe'] });
    this.child = child;

    const rl = readline.createInterface({ input: child.stdout });
    let readySettled = false;
    let resolveReady;
    let rejectReady;
    const readyPromise = new Promise((resolve, reject) => { resolveReady = resolve; rejectReady = reject; });
    const timer = setTimeout(() => {
      if (readySettled) return;
      readySettled = true;
      rejectReady(new Error(
        `tray helper did not become ready within 15000ms (helper: ${this.helperPath}). ` +
        'It may have failed to start: no GUI session available or not executable.'));
    }, 15000);
    const settle = (fn, value) => {
      if (readySettled) return;
      readySettled = true;
      clearTimeout(timer);
      fn(value);
    };

    child.on('error', (e) => {
      settle(rejectReady, new Error(
        `tray helper failed to start (helper: ${this.helperPath}): ${e.message}`));
      if (this.exitHandler && !this.quitting) this.exitHandler({ error: e });
    });
    child.on('exit', (code, signal) => {
      settle(rejectReady, new Error(
        `tray helper exited before becoming ready (exit code ${code}` +
        `${signal ? `, signal ${signal}` : ''}; helper: ${this.helperPath})` +
        (this.stderrTail.length ? `\nhelper stderr: ${this.stderrTail.join('\n')}` : '')));
      if (this.exitHandler && !this.quitting) this.exitHandler({ code, signal });
    });
    const errRl = readline.createInterface({ input: child.stderr });
    errRl.on('line', (line) => {
      this.stderrTail.push(line);
      if (this.stderrTail.length > 20) this.stderrTail.shift();
    });

    rl.on('line', (line) => {
      const event = protocol.parseHelperLine(line);
      if (!event) return;
      if (event.type === 'ready') {
        settle(resolveReady);
        this.setMenu(entries);
      } else if (event.type === 'clicked' && this.clickHandler) {
        Promise.resolve(this.clickHandler(event.id)).catch(
          (e) => console.error(`tray action ${event.id} failed: ${e.message}`));
      }
    });

    return readyPromise;
  }

  setMenu(entries) {
    this.lastEntries = entries;
    if (!this.child || !this.child.stdin.writable) return;
    this.child.stdin.write(protocol.encodeLine(protocol.swiftMenuMessage(entries, this.iconPath)));
  }

  // Show (or clear) the update "!" badge on the tray icon: switch
  // the icon asset and re-send the current menu so the helper
  // re-renders the status item with the new image.
  setUpdateBadge(available) {
    if (!this.repoDir) return;
    const next = path.join(this.repoDir, 'assets', protocol.trayIconFile('darwin', !!available));
    if (next === this.iconPath) return;
    this.iconPath = next;
    if (this.lastEntries) this.setMenu(this.lastEntries);
  }

  async quit() {
    this.quitting = true;
    const child = this.child;
    if (!child) return;
    try {
      if (child.stdin.writable) child.stdin.write(protocol.encodeLine(protocol.swiftExitMessage()));
    } catch (_) { /* helper already gone */ }
    // The helper terminates itself on the exit message (and on stdin
    // EOF); do not wait around for it.
  }
}

function createDarwinBackend(opts) {
  const helperPath = resolveDarwinHelperPath(opts.repoDir, os.homedir());
  return new DarwinTrayBackend({
    helperPath,
    repoDir: opts.repoDir,
    iconPath: path.join(opts.repoDir, 'assets', protocol.trayIconFile('darwin', false)),
  });
}

module.exports = { createDarwinBackend, resolveDarwinHelperPath, DarwinTrayBackend };

// Windows / Linux tray backend: systray2, as before. This module is
// the systray2 half of the swappable GUI layer (see
// src/tray-protocol.js); macOS uses src/tray-darwin.js instead,
// because systray2's bundled darwin helper is x86_64-only.
//
// The backend interface shared with the darwin backend:
//   start(entries) -> Promise<void>  (resolves once the tray is up)
//   setMenu(entries)                 (re-render the menu)
//   onClick(fn(id)) / onExit(fn(info))
//   quit()
//
// entries are the canonical form from tray-protocol.menuEntries().

'use strict';

const fs = require('fs');
const os = require('os');
const path = require('path');
const protocol = require('./tray-protocol');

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
function ensureHelperExecutable(repoDir) {
  if (process.platform === 'win32') return; // .exe needs no +x bit
  const root = repoDir || path.join(__dirname, '..');
  const binName = process.platform === 'darwin' ? 'tray_darwin_release' : 'tray_linux_release';
  let version = '';
  try { version = require('systray2/package.json').version; } catch (_) { return; }
  const candidates = [
    path.join(os.homedir(), '.cache', 'node-systray', version, binName),
    path.join(root, 'node_modules', 'systray2', 'traybin', binName),
  ];
  for (const p of candidates) {
    try {
      const st = fs.statSync(p);
      if (st.isFile() && (st.mode & 0o111) === 0) fs.chmodSync(p, 0o755);
    } catch (_) { /* missing is fine: waitForReady reports it */ }
  }
}

class SystrayBackend {
  constructor(opts) {
    this.repoDir = opts.repoDir;
    this.systray = null;
    this.SysTray = null;
    this.currentItems = [];
    this.itemsById = new Map();
    this.clickHandler = null;
    this.exitHandler = null;
  }

  onClick(fn) { this.clickHandler = fn; }
  onExit(fn) { this.exitHandler = fn; }

  buildMenu(entries) {
    // systray2 assigns each menu item an internal __id exactly
    // once — at SysTray construction, by mutating the item objects
    // in the initial menu (addInternalId) — and its wire trimmer
    // keys update-menu items by that __id so the native helper can
    // match them to the menu items it already created and apply
    // state changes. Brand-new objects on every render arrive
    // without an __id, and a changed `checked` then silently never
    // applies (Issue #40: Developer mode toggled, the menu never
    // showed the checkmark). Keep ONE persistent object per item
    // id and mutate it in place, so the __id survives every
    // re-render.
    this.currentItems = entries
      .filter((e) => e.kind === 'item')
      .map((e) => {
        let item = this.itemsById.get(e.id);
        if (!item) {
          item = { title: e.title, tooltip: '', checked: e.checked, enabled: e.enabled, btId: e.id };
          this.itemsById.set(e.id, item);
        } else {
          item.title = e.title;
          item.checked = e.checked;
          item.enabled = e.enabled;
        }
        return item;
      });
    const byId = new Map(this.currentItems.map((i) => [i.btId, i]));
    const iconFile = protocol.trayIconFile(process.platform, !!this.updateBadge);
    const icon = fs.readFileSync(path.join(this.repoDir, 'assets', iconFile)).toString('base64');
    return {
      icon,
      title: 'bt',
      tooltip: 'browser-terminal',
      items: entries.map((e) => (e.kind === 'separator' ? this.SysTray.separator : byId.get(e.id))),
    };
  }

  async start(entries) {
    try {
      this.SysTray = require('systray2').default;
    } catch (e) {
      throw new Error('systray2 is not installed; run `npm install` first. ' +
        'The headless commands (status / open / start / stop / autostart) work without it.');
    }
    ensureHelperExecutable(this.repoDir);
    const systray = new this.SysTray({ menu: this.buildMenu(entries), debug: false, copyDir: true });
    this.systray = systray;

    // Wait for the helper process to exist and report ready before
    // registering handlers or sending menu updates (see waitForReady).
    await waitForReady(systray);

    systray.onClick(async (action) => {
      if (!this.clickHandler) return;
      const id = (action.item && (action.item.btId || action.item.$id)) || null;
      const item = this.currentItems.find((i) => i.btId === id) ||
        this.currentItems.find((i) => action.item && i.title === action.item.title);
      if (item) await this.clickHandler(item.btId);
    });
    systray.onExit(() => { if (this.exitHandler) this.exitHandler({}); });
    systray.onError((e) => console.error(`tray helper error: ${e.message}`));
  }

  async setMenu(entries) {
    this.lastEntries = entries;
    if (!this.systray) return;
    await this.systray.sendAction({ type: 'update-menu', menu: this.buildMenu(entries) });
  }

  // Show (or clear) the update "!" badge: the icon is part of the
  // menu payload, so re-send the current menu with the badge asset.
  async setUpdateBadge(available) {
    const next = !!available;
    if (next === !!this.updateBadge) return;
    this.updateBadge = next;
    if (this.lastEntries) await this.setMenu(this.lastEntries);
  }

  async quit() {
    if (this.systray) await this.systray.kill(false);
  }
}

function createSystrayBackend(opts) {
  return new SystrayBackend(opts);
}

module.exports = { createSystrayBackend, SystrayBackend, waitForReady, ensureHelperExecutable };

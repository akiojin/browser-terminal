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
//
// The helper's protocol, from its source (felixhao28/
// systray-portable — the ground truth for what the bundled binary
// does, Issue #50): menu items are created ONCE, from the
// create-menu payload, and are never added, removed or updated
// afterwards. Its update-menu handler applies only the menu
// title/icon/tooltip — items in that payload are ignored. Item
// state (title / checked / enabled / hidden) reaches the helper
// exclusively through update-item actions, which it resolves by
// the item's __id (systray2 defaults seq_id to -1, and the helper
// then looks the __id up in the map it built at creation). Two
// consequences drive this backend's design:
//   - The item set is FIXED at creation. The update offer, which
//     comes and goes with the hourly check, is created up front
//     and merely hidden while no update is offered; every state
//     change after that is diffed out as update-item actions.
//   - The create menu must carry the REAL state (the helper
//     applies checked/enabled at creation), so tray.js builds the
//     initial model from live state, not a placeholder.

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
    // Backend diagnostics (helper exit, dispatch failures, failed
    // menu sends) go through this sink; tray.js wires it to
    // tray.log next to the config. Defaults to stderr, where these
    // lines have always gone.
    this.log = opts.log || ((msg) => console.error(msg));
    this.systray = null;
    this.SysTray = null;
    this.currentItems = [];
    this.itemsById = new Map();
    this.sentState = new Map();
    this.sentIcon = null;
    this.alive = false;
    this.clickHandler = null;
    this.exitHandler = null;
  }

  onClick(fn) { this.clickHandler = fn; }
  onExit(fn) { this.exitHandler = fn; }

  // The entries with the item set completed for the helper's
  // fixed-at-creation protocol (see the header): while no update
  // is offered, a hidden placeholder stands in for the update
  // item, leading the menu (its group renders first) so the
  // layout — separators included — never changes shape.
  normalizedEntries(entries) {
    if (entries.some((e) => e.kind === 'item' && e.id === 'update')) return entries;
    const placeholder = { kind: 'item', id: 'update', title: 'Update available', checked: false, enabled: false, hidden: true };
    return [placeholder, { kind: 'separator' }, ...entries];
  }

  // The per-item state the helper should show, from entries:
  // Map btId -> { title, checked, enabled, hidden }.
  desiredState(entries) {
    const desired = new Map();
    for (const e of this.normalizedEntries(entries)) {
      if (e.kind !== 'item') continue;
      desired.set(e.id, {
        title: e.title,
        checked: !!e.checked,
        enabled: !!e.enabled,
        hidden: e.hidden === true,
      });
    }
    return desired;
  }

  buildMenu(entries) {
    // systray2 assigns each menu item an internal __id exactly
    // once — at SysTray construction, by mutating the item objects
    // in the initial menu (addInternalId) — and the helper keys
    // everything (clicks, update-item) by that __id. Keep ONE
    // persistent object per item id and mutate it in place, so
    // the __id survives every re-render (Issue #40).
    const normalized = this.normalizedEntries(entries);
    this.currentItems = normalized
      .filter((e) => e.kind === 'item')
      .map((e) => {
        let item = this.itemsById.get(e.id);
        if (!item) {
          item = { title: e.title, tooltip: '', checked: e.checked, enabled: e.enabled, hidden: e.hidden === true, btId: e.id };
          this.itemsById.set(e.id, item);
        } else {
          item.title = e.title;
          item.checked = e.checked;
          item.enabled = e.enabled;
          item.hidden = e.hidden === true;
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
      items: normalized.map((e) => (e.kind === 'separator' ? this.SysTray.separator : byId.get(e.id))),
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
    const menu = this.buildMenu(entries);
    const systray = new this.SysTray({ menu, debug: false, copyDir: true });
    this.systray = systray;
    // The create menu IS the helper's item state (it applies
    // checked / enabled / hidden as it creates each item): seed
    // the diff baseline from it, so the first setMenu sends only
    // real changes.
    this.sentState = this.desiredState(entries);
    this.sentIcon = menu.icon;

    // Wait for the helper process to exist and report ready before
    // registering handlers or sending menu updates (see waitForReady).
    await waitForReady(systray);
    this.alive = true;

    systray.onClick(async (action) => {
      // Evidence FIRST, synchronously, before any dispatch (Issue
      // #50, rc.14): on the owner's Windows machine the rc.13 build
      // still died on a toggle click leaving no tray.log at all,
      // and every rc.13 log point sat behind code the death may
      // never reach — systray2's own line handler (an unguarded
      // JSON.parse and an Object.assign over its id map) runs
      // BEFORE this listener and can kill the process outright.
      // This line brackets the death: click-received with no
      // dispatch after it means the process died inside systray2
      // or in the resolution below; the raw identifiers are logged
      // verbatim so a misroute is visible as-is. The sink
      // (logTray) appends synchronously and never throws.
      const rawItem = (action && action.item) || null;
      const rawId = (rawItem && (rawItem.btId || rawItem.$id)) || null;
      const rawSysId = action && action.__id !== undefined ? action.__id : '(none)';
      const rawTitle = rawItem && typeof rawItem.title === 'string' ? rawItem.title : '(none)';
      try {
        this.log(`tray click received: btId=${rawId || '(none)'} __id=${rawSysId} title=${rawTitle}`);
      } catch (_) { /* evidence is best effort; dispatch goes on */
      }
      // Guarded: systray2 invokes this listener without awaiting
      // it, so an exception escaping from here becomes an
      // unhandled rejection and kills the whole app, server
      // included (Issue #50). Route failures to the log instead.
      try {
        if (!this.clickHandler) return;
        // Resolution is STRICTLY by btId (Issue #50 audit): in the
        // real flow systray2 merges the helper's echo into the
        // item object it created from our menu — btId included —
        // so a genuine click always carries it. There is no title
        // fallback: titles repeat and drift with state, and a
        // title match could route a click to the wrong action —
        // the only process-ending one being Quit. An unresolvable
        // click is logged and ignored.
        const item = rawId ? this.currentItems.find((i) => i.btId === rawId) : undefined;
        if (!item) {
          try {
            this.log(`tray click unresolved: btId=${rawId || '(none)'} __id=${rawSysId} title=${rawTitle}; ignored`);
          } catch (_) { /* best effort */ }
          return;
        }
        await this.clickHandler(item.btId);
      } catch (e) {
        try {
          this.log(`tray click dispatch failed: ${e && e.message ? e.message : e}`);
        } catch (_) { /* the sink is non-throwing; this is belt and braces */ }
      }
    });
    systray.onExit(() => {
      this.alive = false;
      this.log('tray helper exited');
      if (this.exitHandler) this.exitHandler({});
    });
    systray.onError((e) => this.log(`tray helper error: ${e.message}`));
  }

  async setMenu(entries) {
    this.lastEntries = entries;
    if (!this.systray || !this.alive) return;
    const desired = this.desiredState(entries);
    const menu = this.buildMenu(entries);
    try {
      // The icon (the update badge) is the one thing the helper's
      // update-menu handler applies; the items in that payload
      // are ignored, so it goes out only when the icon changed.
      if (menu.icon !== this.sentIcon) {
        await this.systray.sendAction({ type: 'update-menu', menu });
        this.sentIcon = menu.icon;
      }
      // Item state travels as update-item actions, resolved by
      // the helper through the item's __id (Issue #50). Only real
      // changes are sent.
      for (const [id, d] of desired) {
        const s = this.sentState.get(id);
        if (s && s.title === d.title && s.checked === d.checked && s.enabled === d.enabled && s.hidden === d.hidden) continue;
        const item = this.itemsById.get(id);
        if (!item) continue;
        await this.systray.sendAction({ type: 'update-item', item });
        if (d.hidden) {
          // A hidden update-item only hides: the helper applies
          // the remaining fields when the item is shown again, so
          // keep them marked stale and let the show re-send them.
          this.sentState.set(id, { ...(s || { title: null, checked: null, enabled: null }), hidden: true });
        } else {
          this.sentState.set(id, { ...d });
        }
      }
    } catch (e) {
      // A failed send almost always means the helper is gone; its
      // exit event carries the news from here. Never propagate:
      // a menu refresh must not be able to kill the app.
      this.alive = false;
      this.log(`tray menu update failed: ${e && e.message ? e.message : e}`);
    }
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
    if (!this.systray || !this.alive) return;
    // systray2's kill resolves on the helper's exit event; when
    // the helper is already gone that event never comes again, so
    // asking would hang the app's quit — there is nothing to kill.
    // The argument must stay `false` (Issue #50 audit): kill's
    // exitNode parameter defaults to TRUE, and with it systray2
    // registers a process.exit(0) on the helper's exit — the
    // whole app would end the moment the helper goes away.
    try { await this.systray.kill(false); } catch (e) {
      this.log(`tray helper quit failed: ${e && e.message ? e.message : e}`);
    }
  }
}

function createSystrayBackend(opts) {
  return new SystrayBackend(opts);
}

module.exports = { createSystrayBackend, SystrayBackend, waitForReady, ensureHelperExecutable };

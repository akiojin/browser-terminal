"use strict";

const fs = require("node:fs");

// Test double for the systray2 package, used by the tray GUI tests.
// Behaviour is scripted through FAKE_TRAY_ACTIONS: a JSON array of
// { at, click: "<btId>" } and { at, exit: true } entries, timed in
// milliseconds from construction. Every sendAction (menu updates)
// is appended as JSON to the file named by FAKE_TRAY_LOG.
class FakeSysTray {
  constructor({ menu } = {}) {
    this.menu = menu;
    this.binPath = "/nonexistent/tray-helper";
    this.process = { exitCode: null, signalCode: null };
    this._click = null;
    this._exit = null;
    this._error = null;
    let actions = [];
    try { actions = JSON.parse(process.env.FAKE_TRAY_ACTIONS || "[]"); } catch (_) {}
    for (const a of actions) {
      setTimeout(() => {
        if (a.click && this._click) this._click({ item: { btId: a.click } });
        if (a.exit && this._exit) this._exit(0, null);
      }, a.at || 0);
    }
  }
  ready() { return Promise.resolve(); }
  onClick(fn) { this._click = fn; }
  onExit(fn) { this._exit = fn; }
  onError(fn) { this._error = fn; }
  sendAction(action) {
    if (process.env.FAKE_TRAY_LOG) {
      try { fs.appendFileSync(process.env.FAKE_TRAY_LOG, JSON.stringify(action) + "\n"); } catch (_) {}
    }
  }
  kill() {}
}

module.exports = FakeSysTray;
module.exports.default = FakeSysTray;

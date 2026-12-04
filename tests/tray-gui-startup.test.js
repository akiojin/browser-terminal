// Regression tests for the tray GUI startup crash fixed in src/tray.js:
//
//   $ npm run tray
//   Cannot read properties of null (reading 'on')        <- was the only output
//
// Root cause: systray2's SysTray constructor returns while its helper
// process handle is still null (it is assigned later, in an async
// init()), and SysTray#onExit dereferences that handle immediately.
// tray.js registered onExit synchronously after construction, so the
// GUI died deterministically at startup, on every platform — and
// main() printed only e.message, so no stack trace survived.
//
// These tests pin the contract tray.js now relies on:
//  - a fake SysTray that reproduces systray2's null-handle behaviour,
//    proving the pre-ready registration really is the crash, and
//  - waitForReady() resolving only once the helper exists, and
//    rejecting with a diagnosable error (helper path + reason) when
//    the helper fails to spawn, exits before ready, or never readies.
// Plus a child-process smoke test: on a machine without a GUI the
// real `node src/tray.js` app must keep serving with one diagnosable
// tray-failure log line, never with the bare null message.
const fs = require("fs");
const os = require("os");
const path = require("path");
const { spawnSync } = require("child_process");

const { waitForReady, ensureHelperExecutable } = require("../src/tray");

let failures = 0;
function eq(actual, expected, name) {
  if (actual === expected) console.log("PASS: " + name);
  else { failures++; console.log("FAIL: " + name + "\n  expected: " + JSON.stringify(expected) + "\n  actual:   " + JSON.stringify(actual)); }
}
function ok(cond, name) { eq(!!cond, true, name); }
function deepEq(actual, expected, name) { eq(JSON.stringify(actual), JSON.stringify(expected), name); }

// A stand-in with the same startup contract as systray2's SysTray:
// `process` is null until the async init finishes, and onExit throws
// the exact TypeError systray2 threw when called before that.
class FakeSysTray {
  constructor(scenario) {
    this._process = null;
    this.binPath = "/fake/tray_helper_release";
    this._readyPromise = new Promise((resolve, reject) => {
      setTimeout(() => {
        if (scenario === "spawn-error") { reject(new Error("spawn /fake/tray_helper_release EACCES")); return; }
        if (scenario === "hang") return; // process exists but never readies
        this._process = { exitCode: scenario === "exit-early" ? 127 : null, signalCode: null };
        if (scenario === "ok") resolve();
        // "exit-early": ready() never settles, like systray2 when the
        // helper dies before sending its ready line.
      }, 20);
    });
  }
  get process() { return this._process; }
  ready() { return this._readyPromise; }
  onExit(listener) { this._process.on("exit", listener); } // systray2: this._process.on(...)
}

async function rejectionOf(promise) {
  try { await promise; return null; } catch (e) { return e; }
}

(async () => {
  // The original crash, reproduced against the fake: registering an
  // exit handler before ready dereferences the null process handle.
  {
    const fake = new FakeSysTray("ok");
    let threw = null;
    try { fake.onExit(() => {}); } catch (e) { threw = e; }
    ok(threw instanceof TypeError && /reading 'on'/.test(threw.message),
       "fake systray2 contract: onExit before ready throws the reported TypeError");
  }

  // After waitForReady, the same registration is safe.
  {
    const fake = new FakeSysTray("ok");
    await waitForReady(fake, 2000);
    let threw = null;
    fake._process.on = () => {}; // the real handle is an EventEmitter
    try { fake.onExit(() => {}); } catch (e) { threw = e; }
    eq(threw, null, "waitForReady: resolves once the helper is ready; onExit then registers cleanly");
  }

  // Spawn failure (e.g. helper not executable): ready() rejects, and
  // waitForReady wraps it with the helper path instead of letting it
  // escape as an unhandled rejection.
  {
    const err = await rejectionOf(waitForReady(new FakeSysTray("spawn-error"), 2000));
    ok(err && /failed to start/.test(err.message) && /tray_helper_release/.test(err.message) && /EACCES/.test(err.message),
       "waitForReady: spawn error rejects with helper path and cause");
  }

  // Helper exits before ready: systray2 never settles ready(), so the
  // exit watchdog must reject, naming the exit code.
  {
    const err = await rejectionOf(waitForReady(new FakeSysTray("exit-early"), 5000));
    ok(err && /exited before becoming ready/.test(err.message) && /127/.test(err.message),
       "waitForReady: helper exiting before ready rejects with the exit code");
  }

  // Helper alive but never ready: the timeout rejects, diagnosably.
  {
    const err = await rejectionOf(waitForReady(new FakeSysTray("hang"), 300));
    ok(err && /did not become ready within 300ms/.test(err.message),
       "waitForReady: silent helper rejects on timeout");
  }

  // ensureHelperExecutable must never throw, whatever the host state
  // (on win32 it is a no-op; elsewhere it stats paths that may not
  // exist in the test environment).
  {
    let threw = null;
    try { ensureHelperExecutable(); } catch (e) { threw = e; }
    eq(threw, null, "ensureHelperExecutable: best-effort, never throws");
  }

  // Child-process smoke test of the real entry point. The app is
  // one process: on a machine without a GUI the tray attach fails
  // with a diagnosable log line, but the app keeps SERVING (the
  // server core is in-process) and exits 0 on SIGTERM.
  if (!process.env.DISPLAY && process.platform === "linux") {
    const http = require("http");
    const { spawn } = require("child_process");
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-tray-smoke-"));
    const cfgDir = path.join(tmp, ".config", "browser-terminal");
    fs.mkdirSync(cfgDir, { recursive: true });
    const port = 20000 + Math.floor(Math.random() * 20000);
    fs.writeFileSync(path.join(cfgDir, "config.toml"),
      `port = ${port}\ntoken = "smoke-token"\nbind = "127.0.0.1"\n`);
    const child = spawn(process.execPath, [path.join(__dirname, "..", "src", "tray.js")], {
      env: { ...process.env, HOME: tmp, XDG_CONFIG_HOME: path.join(tmp, ".config") },
      stdio: ["ignore", "pipe", "pipe"],
    });
    let out = "";
    child.stdout.on("data", (d) => { out += d; });
    child.stderr.on("data", (d) => { out += d; });
    const exited = new Promise((r) => child.on("exit", (code, signal) => r({ code, signal })));
    let status = null;
    const deadline = Date.now() + 20000;
    while (Date.now() < deadline) {
      status = await new Promise((resolve) => {
        const req = http.request({ host: "127.0.0.1", port, path: "/", timeout: 2000 }, (res) => {
          res.resume(); res.on("end", () => resolve(res.statusCode));
        });
        req.on("error", () => resolve(null));
        req.on("timeout", () => { req.destroy(); resolve(null); });
        req.end();
      });
      if (status !== null) break;
      await new Promise((r) => setTimeout(r, 200));
    }
    eq(status, 401, "smoke: headless `node src/tray.js` starts the app and serves (401 without token)");
    // The tray attach runs after the core is listening; wait for its
    // outcome line before asserting on it.
    const trayDeadline = Date.now() + 15000;
    while (!out.includes("tray:") && Date.now() < trayDeadline) {
      await new Promise((r) => setTimeout(r, 200));
    }
    ok(/tray: (started with the server|failed to start|not started)/.test(out),
       "smoke: the headless tray outcome is one diagnosable log line, not a crash");
    ok(!/Cannot read properties of null/.test(out),
       "smoke: the null-dereference crash does not come back");
    child.kill("SIGTERM");
    const res = await Promise.race([exited, new Promise((r) => setTimeout(() => r(null), 10000))]);
    ok(res !== null && res.code === 0, "smoke: the app exits 0 on SIGTERM (Quit semantics: everything stops)");
    fs.rmSync(tmp, { recursive: true, force: true });
  } else {
    console.log("SKIP: smoke test (Linux headless only)");
  }

  // The systray backend's event wiring, against a fake systray2
  // injected through the require cache: click routing strictly by
  // btId, exit/error forwarding, menu updates, quit.
  {
    class FakeSysTray2 {
      constructor(opts) {
        this.menu = opts.menu;
        this.process = { exitCode: null, signalCode: null };
        this.binPath = "/fake/tray_helper_release";
        this.sent = [];
        this.killed = false;
        FakeSysTray2.last = this;
      }
      ready() { return Promise.resolve(); }
      onClick(fn) { this.clickFn = fn; }
      onExit(fn) { this.exitFn = fn; }
      onError(fn) { this.errorFn = fn; }
      async sendAction(a) { this.sent.push(a); }
      async kill() { this.killed = true; }
    }
    FakeSysTray2.separator = { separator: true };
    const systray2Path = require.resolve("systray2");
    const realCache = require.cache[systray2Path];
    require.cache[systray2Path] = { exports: { default: FakeSysTray2 } };
    delete require.cache[require.resolve("../src/tray-systray")];
    const { createSystrayBackend } = require("../src/tray-systray");
    try {
      const backend = createSystrayBackend({ repoDir: path.join(__dirname, "..") });
      const entries = [
        { kind: "item", id: "open", title: "Open terminal", checked: false, enabled: true },
        { kind: "separator" },
        { kind: "item", id: "quit", title: "Quit", checked: false, enabled: true },
      ];
      // setMenu / quit before start are no-ops, not crashes.
      await backend.setMenu(entries);
      await backend.quit();
      const clicked = [];
      backend.onClick(async (id) => { clicked.push(id); });
      let exits = 0;
      backend.onExit(() => { exits++; });
      await backend.start(entries);
      const fake = FakeSysTray2.last;
      // The create menu also carries the hidden update placeholder
      // and its separator (Issue #50: items can never be added
      // later), so 3 entries become 5 menu rows.
      ok(fake && fake.menu.items.length === 5, "systray backend: menu built with separator mapped");
      await fake.clickFn({ item: { btId: "open" } });
      deepEq(clicked, ["open"], "systray backend: click routed by btId");
      // Issue #50 (rc.14 audit): there is deliberately NO title
      // fallback any more. systray2's own click dispatch merges
      // the helper's echo into the item object it created at menu
      // build time — the very object this backend gave it, btId
      // included — so a real click always carries its btId. A
      // click that arrives without one is unresolvable, and
      // resolving it by title could route it to the WRONG action
      // (the only process-ending one is Quit). It is logged and
      // ignored instead.
      await fake.clickFn({ item: { title: "Quit" } });
      deepEq(clicked, ["open"], "systray backend: a title-only click is NOT routed (no title fallback, Issue #50)");
      await fake.clickFn({ item: { title: "No such item" } });
      eq(clicked.length, 1, "systray backend: unknown click item ignored");
      // Issue #50: re-sending an unchanged menu sends nothing —
      // item state travels as update-item diffs (below), and the
      // helper's update-menu handler ignores items entirely.
      await backend.setMenu(entries);
      eq(fake.sent.length, 0, "systray backend: setMenu with no changes sends nothing (Issue #50)");
      // Update badge: the badge is the menu icon, the one thing
      // update-menu does apply — setUpdateBadge re-sends the menu
      // with the badged icon asset; clearing it restores the base.
      const baseIcon = backend.buildMenu(entries).icon;
      await backend.setUpdateBadge(true);
      eq(fake.sent.length, 1, "systray backend: badge change re-sends the menu");
      eq(fake.sent[0].type, "update-menu", "systray backend: badge re-send is an update-menu");
      const protocol = require("../src/tray-protocol");
      const badgeIcon = fs.readFileSync(path.join(__dirname, "..", "assets",
        protocol.trayIconFile(process.platform, true))).toString("base64");
      eq(fake.sent[0].menu.icon, badgeIcon, "systray backend: badge menu carries the update icon");
      ok(fake.sent[0].menu.icon !== baseIcon, "systray backend: badge icon differs from the base icon");
      await backend.setUpdateBadge(true);
      eq(fake.sent.length, 1, "systray backend: repeated badge set is a no-op");
      await backend.setUpdateBadge(false);
      eq(fake.sent.length, 2, "systray backend: badge clear re-sends the menu");
      eq(fake.sent[1].menu.icon, baseIcon, "systray backend: badge clear restores the base icon");
      await backend.quit();
      eq(fake.killed, true, "systray backend: quit kills the helper");
      // Exit / error forwarding, checked last: once the helper is
      // gone the backend is dead, so nothing after this may send.
      fake.exitFn();
      eq(exits, 1, "systray backend: helper exit forwarded");
      fake.errorFn(new Error("helper grumbled")); // must not throw

      // A click arriving before any handler is registered is dropped.
      const backend2 = createSystrayBackend({ repoDir: path.join(__dirname, "..") });
      await backend2.start(entries);
      await FakeSysTray2.last.clickFn({ item: { btId: "open" } });
      ok(true, "systray backend: click without a handler is dropped quietly");
    } finally {
      if (realCache) require.cache[systray2Path] = realCache;
      delete require.cache[require.resolve("../src/tray-systray")];
    }
  }

  // Issue #40: systray2 assigns each menu item an internal __id
  // once, at SysTray construction, by mutating the item objects in
  // the initial menu — and keys update-menu items by that __id so
  // the native helper can match them and apply state changes. The
  // backend must therefore keep ONE persistent object per item id
  // across renders (mutated in place); fresh objects per render
  // arrive without an __id and `checked` silently never applies.
  {
    class FakeSysTray2 {
      constructor(opts) {
        this.menu = opts.menu;
        this.process = { exitCode: null, signalCode: null };
        this.binPath = "/fake/tray_helper_release";
        this.sent = [];
        this.killed = false;
        FakeSysTray2.last = this;
      }
      ready() { return Promise.resolve(); }
      onClick(fn) { this.clickFn = fn; }
      onExit(fn) { this.exitFn = fn; }
      onError(fn) { this.errorFn = fn; }
      async sendAction(a) { this.sent.push(a); }
      async kill() { this.killed = true; }
    }
    FakeSysTray2.separator = { separator: true };
    const systray2Path = require.resolve("systray2");
    const realCache = require.cache[systray2Path];
    require.cache[systray2Path] = { exports: { default: FakeSysTray2 } };
    delete require.cache[require.resolve("../src/tray-systray")];
    const { createSystrayBackend } = require("../src/tray-systray");
    try {
      const backend = createSystrayBackend({ repoDir: path.join(__dirname, "..") });
      const entries1 = [
        { kind: "item", id: "open", title: "Open in browser", checked: false, enabled: true },
        { kind: "separator" },
        { kind: "item", id: "channel", title: "Developer mode", checked: false, enabled: true },
        { kind: "item", id: "quit", title: "Quit", checked: false, enabled: true },
      ];
      await backend.start(entries1);
      const fake = FakeSysTray2.last;
      const firstItems = fake.menu.items.filter((i) => i.btId);
      // The create menu additionally carries the hidden update
      // placeholder (Issue #50), ahead of the three given items.
      eq(firstItems.length, 4, "systray identity: initial menu carries the items plus the update placeholder");
      // What systray2's init does with the initial menu objects:
      firstItems.forEach((item, i) => { item.__id = i + 1; });
      const entries2 = [
        { kind: "item", id: "open", title: "Open in browser", checked: false, enabled: false },
        { kind: "separator" },
        { kind: "item", id: "channel", title: "Developer mode", checked: true, enabled: true },
        { kind: "item", id: "quit", title: "Quit", checked: false, enabled: true },
      ];
      const menu2 = backend.buildMenu(entries2);
      const secondItems = menu2.items.filter((i) => i.btId);
      ok(secondItems.every((item, i) => item === firstItems[i]),
         "systray identity: item objects are the same references across renders (Issue #40)");
      const channel2 = secondItems.find((i) => i.btId === "channel");
      eq(channel2.checked, true, "systray identity: re-render mutates checked in place");
      eq(channel2.__id, 3, "systray identity: the __id systray2 assigned survives the re-render");
      eq(secondItems.find((i) => i.btId === "open").enabled, false,
         "systray identity: re-render mutates enabled in place");
      await backend.setMenu(entries2);
      // Issue #50: the changes leave as update-item actions, not
      // an update-menu (whose items the helper ignores).
      const itemSends = fake.sent.filter((a) => a.type === "update-item");
      eq(itemSends.length, 2, "systray identity: setMenu sends the two changed items as update-item");
      const sentChannel = itemSends.find((a) => a.item.btId === "channel");
      ok(sentChannel && sentChannel.item === channel2 && sentChannel.item.__id === 3 && sentChannel.item.checked === true,
         "systray identity: update-item carries the same object, __id and checked state");
      await backend.quit();
    } finally {
      if (realCache) require.cache[systray2Path] = realCache;
      delete require.cache[require.resolve("../src/tray-systray")];
    }
  }

  // Issue #50: the systray2 helper (felixhao28/systray-portable,
  // whose source is the protocol's ground truth) creates menu
  // items ONCE from the create-menu payload; its update-menu
  // handler applies only the menu title/icon/tooltip and never
  // touches items. Item state (title / checked / enabled /
  // hidden) reaches the helper exclusively through update-item
  // actions, which it resolves by the item's __id — and items can
  // never be added after creation. On Windows the tray therefore
  // showed the create-menu state forever: no checkmarks (the
  // create menu was built from a placeholder model), no update
  // offer, no enablement changes. The backend now keeps the item
  // set fixed (the update offer starts present but hidden) and
  // diffs state out as update-item actions.
  {
    class FakeSysTray2 {
      constructor(opts) {
        this.menu = opts.menu;
        this.process = { exitCode: null, signalCode: null };
        this.binPath = "/fake/tray_helper_release";
        this.sent = [];
        this.killed = false;
        FakeSysTray2.last = this;
      }
      ready() { return Promise.resolve(); }
      onClick(fn) { this.clickFn = fn; }
      onExit(fn) { this.exitFn = fn; }
      onError(fn) { this.errorFn = fn; }
      async sendAction(a) { this.sent.push(a); }
      async kill() { this.killed = true; }
    }
    FakeSysTray2.separator = { separator: true };
    const systray2Path = require.resolve("systray2");
    const realCache = require.cache[systray2Path];
    require.cache[systray2Path] = { exports: { default: FakeSysTray2 } };
    delete require.cache[require.resolve("../src/tray-systray")];
    const { createSystrayBackend } = require("../src/tray-systray");
    try {
      const logs = [];
      const backend = createSystrayBackend({ repoDir: path.join(__dirname, ".."), log: (m) => logs.push(m) });
      const entries1 = [
        { kind: "item", id: "open", title: "Open in browser", checked: false, enabled: true },
        { kind: "item", id: "copy-token", title: "Copy token", checked: false, enabled: true },
        { kind: "separator" },
        { kind: "item", id: "start", title: "Start server", checked: false, enabled: false },
        { kind: "item", id: "stop", title: "Stop server", checked: false, enabled: true },
        { kind: "separator" },
        { kind: "item", id: "autostart", title: "Start at login", checked: true, enabled: true },
        { kind: "item", id: "channel", title: "Developer mode", checked: false, enabled: true },
        { kind: "separator" },
        { kind: "item", id: "quit", title: "Quit", checked: false, enabled: true },
      ];
      await backend.start(entries1);
      const fake = FakeSysTray2.last;
      // systray2's addInternalId walks the create menu in order,
      // separators included, numbering from 1.
      fake.menu.items.forEach((item, i) => { item.__id = i + 1; });
      const created = fake.menu.items.filter((i) => i.btId);
      eq(created.length, 8, "systray50: create menu carries every item incl. the update placeholder");
      const updItem = created.find((i) => i.btId === "update");
      ok(updItem && updItem.hidden === true, "systray50: the update item starts hidden (items can never be added later)");
      eq(fake.menu.items[0], updItem, "systray50: the update placeholder leads the menu (its group renders first)");
      eq(created.find((i) => i.btId === "autostart").checked, true,
         "systray50: create menu carries the real checked state (the helper applies it at creation)");

      const entries2 = [
        { kind: "item", id: "update", title: "Update to v9.9.9", checked: false, enabled: true },
        { kind: "separator" },
        ...entries1,
      ];
      await backend.setMenu(entries2);
      const itemSends = fake.sent.filter((a) => a.type === "update-item");
      const menuSends = fake.sent.filter((a) => a.type === "update-menu");
      eq(menuSends.length, 0, "systray50: item changes never ride update-menu (the helper ignores items there)");
      eq(itemSends.length, 1, "systray50: exactly the changed item (the update offer) is sent");
      const updSend = itemSends.find((a) => a.item.btId === "update");
      ok(updSend && updSend.item === updItem, "systray50: the appearing offer reuses the placeholder object");
      ok(updSend && updSend.item.hidden === false && updSend.item.title === "Update to v9.9.9",
         "systray50: the offer update-item unhides with its real title");
      eq(updSend.item.__id, 1, "systray50: the offer keeps the __id systray2 assigned at creation");
      // A checked flip on an existing item rides update-item too.
      const entries3 = entries2.map((e) => (e.id === "channel" ? { ...e, checked: true } : e));
      await backend.setMenu(entries3);
      const chSend = fake.sent.filter((a) => a.type === "update-item").find((a) => a.item.btId === "channel");
      ok(chSend && chSend.item.checked === true && chSend.item.__id === 10,
         "systray50: a checked flip is sent as update-item with the item's __id");
      // No changes -> nothing more is sent.
      const sentBefore = fake.sent.length;
      await backend.setMenu(entries3);
      eq(fake.sent.length, sentBefore, "systray50: an unchanged menu sends nothing");

      // Click dispatch: a throwing handler is caught and logged,
      // never propagated — an unhandled rejection in this chain
      // is what killed the whole app (server included) on Windows.
      backend.onClick(async () => { throw new Error("toggle exploded"); });
      await fake.clickFn({ item: { btId: "channel" } });
      ok(logs.some((l) => /toggle exploded/.test(l)), "systray50: a throwing click handler is logged, not propagated");
      await backend.quit();
    } finally {
      if (realCache) require.cache[systray2Path] = realCache;
      delete require.cache[require.resolve("../src/tray-systray")];
    }
  }

  // Issue #50: the helper going away must not take the server
  // down. attachTrayGui wires the backend's exit to a tray.log
  // line (next to the config) plus ONE restart attempt; the app's
  // quit path belongs to the Quit menu item only. Skipped on
  // darwin, where the tray uses the Swift helper instead of
  // systray2 (same convention as tray-cli's GUI suite).
  if (process.platform === "darwin") {
    console.log("SKIP: systray attach decoupling (systray2 stub does not apply to the darwin helper)");
  } else {
    class FakeSysTray2 {
      constructor(opts) {
        this.menu = opts.menu;
        this.process = { exitCode: null, signalCode: null };
        this.binPath = "/fake/tray_helper_release";
        this.sent = [];
        this.killed = false;
        FakeSysTray2.instances.push(this);
        FakeSysTray2.last = this;
      }
      ready() { return Promise.resolve(); }
      onClick(fn) { this.clickFn = fn; }
      onExit(fn) { this.exitFn = fn; }
      onError(fn) { this.errorFn = fn; }
      async sendAction(a) { this.sent.push(a); }
      async kill() { this.killed = true; }
    }
    FakeSysTray2.separator = { separator: true };
    FakeSysTray2.instances = [];
    const systray2Path = require.resolve("systray2");
    const realCache = require.cache[systray2Path];
    require.cache[systray2Path] = { exports: { default: FakeSysTray2 } };
    delete require.cache[require.resolve("../src/tray-systray")];
    delete require.cache[require.resolve("../src/tray")];
    const { attachTrayGui, context } = require("../src/tray");
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-tray-exit-"));
    try {
      const cfgDir = path.join(tmp, "cfg");
      fs.mkdirSync(cfgDir, { recursive: true });
      const port = 20000 + Math.floor(Math.random() * 20000);
      const cfgPath = path.join(cfgDir, "config.toml");
      fs.writeFileSync(cfgPath, `port = ${port}\ntoken = "exit-test-token"\nbind = "127.0.0.1"\n`);
      // The periodic update check must fail fast and locally, not
      // reach GitHub from a unit test.
      process.env.BT_RELEASES_URL = "http://127.0.0.1:1/releases";
      let stops = 0;
      let quits = 0;
      const control = {
        state: () => "running",
        port: () => port,
        activeSessions: () => 0,
        start: async () => {},
        stop: async () => { stops++; },
      };
      const { attached, quit } = await attachTrayGui({
        ctx: context(cfgPath), control, onQuit: () => { quits++; },
      });
      eq(attached, true, "systray50: gui attaches against the fake helper");
      // Issue #68: the attach line says WHICH process attached —
      // pid, parent pid and exe path — so a later tray.log line can
      // be attributed to the old or the new instance of an update.
      {
        const attachLog = fs.readFileSync(path.join(cfgDir, "tray.log"), "utf8");
        const attachLine = attachLog.split("\n").find((l) => l.includes("tray: gui attached")) || "";
        ok(attachLine.includes(`pid=${process.pid} `), "attach68: the attach line carries the pid");
        ok(attachLine.includes(`ppid=${process.ppid} `), "attach68: the attach line carries the parent pid");
        ok(attachLine.includes(`exe=${process.execPath}`), "attach68: the attach line carries the exe path");
        ok(attachLine.includes(`install=${path.join(__dirname, "..")}`), "attach68: the attach line carries the install path");
      }
      const fake1 = FakeSysTray2.last;
      fake1.exitFn(); // the helper dies, as it did on Windows
      await new Promise((r) => setTimeout(r, 150));
      eq(stops, 0, "systray50: helper exit does not stop the server");
      eq(quits, 0, "systray50: helper exit does not quit the app");
      const logText = fs.readFileSync(path.join(cfgDir, "tray.log"), "utf8");
      ok(/tray helper exited/.test(logText), "systray50: helper exit is recorded in tray.log next to the config");
      // One restart attempt: a fresh helper instance appears.
      let fake2 = null;
      for (let i = 0; i < 40 && !fake2; i++) {
        if (FakeSysTray2.instances.length >= 2) fake2 = FakeSysTray2.last;
        else await new Promise((r) => setTimeout(r, 150));
      }
      ok(fake2 && fake2 !== fake1, "systray50: the tray restarts once after the helper died");
      {
        let relog = "";
        for (let i = 0; i < 20 && !relog.includes("tray: gui re-attached"); i++) {
          await new Promise((r) => setTimeout(r, 100));
          relog = fs.readFileSync(path.join(cfgDir, "tray.log"), "utf8");
        }
        const exitLine = relog.split("\n").find((l) => l.includes("tray: the helper exited")) || "";
        ok(exitLine.includes(`pid=${process.pid}`), "attach68: the helper-exit line names the process it happened in");
        const reLine = relog.split("\n").find((l) => l.includes("tray: gui re-attached")) || "";
        ok(reLine.includes(`pid=${process.pid} `) && reLine.includes(`ppid=${process.ppid} `) && reLine.includes(`exe=${process.execPath}`),
           "attach68: the re-attach after a helper exit is logged with pid, parent pid and exe");
      }
      await quit();
      eq(quits, 1, "systray50: an explicit quit still ends the app");
    } finally {
      delete process.env.BT_RELEASES_URL;
      if (realCache) require.cache[systray2Path] = realCache;
      delete require.cache[require.resolve("../src/tray-systray")];
      delete require.cache[require.resolve("../src/tray")];
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  }

  // Darwin backend badge: setUpdateBadge switches the icon asset
  // path and re-sends the current menu with it.
  {
    const { DarwinTrayBackend } = require("../src/tray-darwin");
    const repoDir = path.join(__dirname, "..");
    const backend = new DarwinTrayBackend({
      helperPath: "/nonexistent/BtTray",
      repoDir,
      iconPath: path.join(repoDir, "assets", "tray-icon-macos.png"),
    });
    const sent = [];
    backend.child = { stdin: { writable: true, write: (line) => sent.push(JSON.parse(line)) } };
    const entries = [{ kind: "item", id: "quit", title: "Quit", checked: false, enabled: true }];
    backend.setMenu(entries);
    eq(sent.length, 1, "darwin backend: setMenu sends one menu message");
    ok(sent[0].icon.endsWith("tray-icon-macos.png"), "darwin backend: base icon path sent");
    backend.setUpdateBadge(true);
    eq(sent.length, 2, "darwin backend: badge change re-sends the menu");
    ok(sent[1].icon.endsWith("tray-icon-macos-update.png"), "darwin backend: badge icon path sent");
    backend.setUpdateBadge(true);
    eq(sent.length, 2, "darwin backend: repeated badge set is a no-op");
    backend.setUpdateBadge(false);
    eq(sent.length, 3, "darwin backend: badge clear re-sends the menu");
    ok(sent[2].icon.endsWith("tray-icon-macos.png") && !sent[2].icon.endsWith("tray-icon-macos-update.png"),
       "darwin backend: badge clear restores the base icon");
  }

  // Issue #50, rc.14 round: on the owner's Windows machine the
  // rc.13 build STILL died on a toggle click — no settings change,
  // and no tray.log at all, even though rc.13 logged helper exits
  // and dispatch failures there. Two consequences pinned here:
  // (1) every click is recorded SYNCHRONOUSLY at the listener's
  // entry (before any dispatch), so the next real-machine death
  // leaves a bracket — click-received with no dispatch line means
  // the death is inside systray2's own line handling, before this
  // listener runs; click + dispatch-start with no done line means
  // it is inside the action. (2) quit() must call systray2's
  // kill with exitNode=false: its default (true) registers a
  // process.exit(0) on helper exit, which would end the whole app
  // the first time the helper goes away after a Quit.
  {
    class FakeSysTray2 {
      constructor(opts) {
        this.menu = opts.menu;
        this.process = { exitCode: null, signalCode: null };
        this.binPath = "/fake/tray_helper_release";
        this.sent = [];
        this.killArgs = null;
        FakeSysTray2.last = this;
      }
      ready() { return Promise.resolve(); }
      onClick(fn) { this.clickFn = fn; }
      onExit(fn) { this.exitFn = fn; }
      onError(fn) { this.errorFn = fn; }
      async sendAction(a) { this.sent.push(a); }
      async kill(...args) { this.killArgs = args; }
    }
    FakeSysTray2.separator = { separator: true };
    const systray2Path = require.resolve("systray2");
    const realCache = require.cache[systray2Path];
    require.cache[systray2Path] = { exports: { default: FakeSysTray2 } };
    delete require.cache[require.resolve("../src/tray-systray")];
    const { createSystrayBackend } = require("../src/tray-systray");
    try {
      const lines = [];
      const backend = createSystrayBackend({ repoDir: path.join(__dirname, ".."), log: (m) => lines.push(m) });
      const entries = [
        { kind: "item", id: "channel", title: "Developer mode", checked: true, enabled: true },
        { kind: "item", id: "quit", title: "Quit", checked: false, enabled: true },
      ];
      const seen = [];
      backend.onClick(async (id) => {
        // The evidence line must already exist when dispatch runs.
        seen.push({ id, evidenceFirst: lines.length > 0 && /tray click received/.test(lines[lines.length - 1]) });
      });
      backend.onExit(() => {});
      await backend.start(entries);
      const fake = FakeSysTray2.last;
      await fake.clickFn({ __id: 7, item: { btId: "channel", title: "Developer mode" } });
      deepEq(seen, [{ id: "channel", evidenceFirst: true }],
             "systray evidence: the click is logged synchronously before dispatch (Issue #50)");
      ok(lines.some((l) => l.includes("btId=channel")), "systray evidence: the click line names the item (Issue #50)");
      // An unresolvable click (no btId — e.g. a title-only echo) is
      // logged as unresolved and never dispatched.
      await fake.clickFn({ __id: 9, item: { title: "Quit" } });
      eq(seen.length, 1, "systray evidence: a title-only click is not dispatched (Issue #50)");
      ok(lines.some((l) => l.includes("unresolved")), "systray evidence: the unresolved click is recorded (Issue #50)");
      // A throwing handler is contained and logged, never an
      // unhandled rejection (systray2 does not await the listener).
      backend.onClick(async () => { throw new Error("handler boom"); });
      await fake.clickFn({ item: { btId: "channel" } });
      ok(lines.some((l) => l.includes("dispatch failed") && l.includes("handler boom")),
         "systray evidence: a throwing handler is logged, not fatal (Issue #50)");
      await backend.quit();
      deepEq(fake.killArgs, [false], "systray evidence: quit passes exitNode=false to systray2 kill (Issue #50)");
    } finally {
      if (realCache) require.cache[systray2Path] = realCache;
      delete require.cache[require.resolve("../src/tray-systray")];
    }
  }

  console.log(failures === 0 ? "\nALL TRAY-GUI-STARTUP TESTS PASSED" : "\n" + failures + " TRAY-GUI-STARTUP TEST(S) FAILED");
  process.exit(failures === 0 ? 0 : 1);
})();

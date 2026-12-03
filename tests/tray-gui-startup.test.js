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
  // injected through the require cache: click routing by btId and by
  // title fallback, exit/error forwarding, menu updates, quit.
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
      ok(fake && fake.menu.items.length === 3, "systray backend: menu built with separator mapped");
      await fake.clickFn({ item: { btId: "open" } });
      deepEq(clicked, ["open"], "systray backend: click routed by btId");
      await fake.clickFn({ item: { title: "Quit" } });
      deepEq(clicked, ["open", "quit"], "systray backend: click routed by title fallback");
      await fake.clickFn({ item: { title: "No such item" } });
      eq(clicked.length, 2, "systray backend: unknown click item ignored");
      fake.exitFn();
      eq(exits, 1, "systray backend: helper exit forwarded");
      fake.errorFn(new Error("helper grumbled")); // must not throw
      await backend.setMenu(entries);
      eq(fake.sent.length, 1, "systray backend: setMenu sends update-menu");
      eq(fake.sent[0].type, "update-menu", "systray backend: update-menu action type");
      // Update badge: setUpdateBadge re-sends the menu with the
      // badged icon asset; clearing it restores the base icon.
      const baseIcon = fake.sent[0].menu.icon;
      await backend.setUpdateBadge(true);
      eq(fake.sent.length, 2, "systray backend: badge change re-sends the menu");
      const protocol = require("../src/tray-protocol");
      const badgeIcon = fs.readFileSync(path.join(__dirname, "..", "assets",
        protocol.trayIconFile(process.platform, true))).toString("base64");
      eq(fake.sent[1].menu.icon, badgeIcon, "systray backend: badge menu carries the update icon");
      ok(fake.sent[1].menu.icon !== baseIcon, "systray backend: badge icon differs from the base icon");
      await backend.setUpdateBadge(true);
      eq(fake.sent.length, 2, "systray backend: repeated badge set is a no-op");
      await backend.setUpdateBadge(false);
      eq(fake.sent.length, 3, "systray backend: badge clear re-sends the menu");
      eq(fake.sent[2].menu.icon, baseIcon, "systray backend: badge clear restores the base icon");
      await backend.quit();
      eq(fake.killed, true, "systray backend: quit kills the helper");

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
      eq(firstItems.length, 3, "systray identity: initial menu carries the three items");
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
      eq(channel2.__id, 2, "systray identity: the __id systray2 assigned survives the re-render");
      eq(secondItems.find((i) => i.btId === "open").enabled, false,
         "systray identity: re-render mutates enabled in place");
      await backend.setMenu(entries2);
      const sentChannel = fake.sent[0].menu.items.find((i) => i.btId === "channel");
      ok(sentChannel === channel2 && sentChannel.__id === 2 && sentChannel.checked === true,
         "systray identity: update-menu payload carries the same object, __id and checked state");
      await backend.quit();
    } finally {
      if (realCache) require.cache[systray2Path] = realCache;
      delete require.cache[require.resolve("../src/tray-systray")];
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

  console.log(failures === 0 ? "\nALL TRAY-GUI-STARTUP TESTS PASSED" : "\n" + failures + " TRAY-GUI-STARTUP TEST(S) FAILED");
  process.exit(failures === 0 ? 0 : 1);
})();

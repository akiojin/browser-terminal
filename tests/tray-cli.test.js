// Tests for src/tray.js headless subcommands and the update flow.
//
// Headless commands run as child processes against a throwaway HOME
// and config. The update flow runs against a *copied* install tree
// (the apply swaps files in its own repo dir, so it must never point
// at the real checkout) with BT_RELEASES_URL aimed at a local stub
// releases server — no real network, no real GitHub.
const fs = require("fs");
const http = require("http");
const os = require("os");
const path = require("path");
const crypto = require("crypto");
const { spawn, spawnSync } = require("child_process");

const REPO = path.join(__dirname, "..");
const REAL_TRAY = path.join(REPO, "src", "tray.js");
const CURRENT = JSON.parse(fs.readFileSync(path.join(REPO, "package.json"), "utf8")).version;

let failures = 0;
function eq(actual, expected, name) {
  if (actual === expected) console.log("PASS: " + name);
  else { failures++; console.log("FAIL: " + name + "\n  expected: " + JSON.stringify(expected) + "\n  actual:   " + JSON.stringify(actual)); }
}
function ok(cond, name) { eq(!!cond, true, name); }

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function waitFor(fn, timeoutMs = 20000, step = 150) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const v = await fn();
    if (v) return v;
    await sleep(step);
  }
  return null;
}
function freePort() {
  return new Promise((resolve) => {
    const s = http.createServer();
    s.listen(0, "127.0.0.1", () => { const p = s.address().port; s.close(() => resolve(p)); });
  });
}

// Async on purpose: the stub releases server lives in this process,
// so a blocking spawnSync would starve it and every update check
// would run into its fetch timeout instead of answering.
function runTray(trayPath, args, { home, env = {}, timeout = 30000 } = {}) {
  return new Promise((resolve) => {
    const child = spawn(process.execPath, [trayPath, ...args], {
      env: { ...process.env, HOME: home, XDG_CONFIG_HOME: path.join(home, ".config"), ...env },
      stdio: ["ignore", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (d) => { stdout += d; });
    child.stderr.on("data", (d) => { stderr += d; });
    const timer = setTimeout(() => { try { child.kill("SIGKILL"); } catch (_) {} }, timeout);
    child.on("error", (error) => { clearTimeout(timer); resolve({ status: null, stdout, stderr, error }); });
    child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr, error: null }); });
  });
}

function writeConfig(dir, port, extra = "") {
  fs.mkdirSync(dir, { recursive: true });
  const cfgPath = path.join(dir, "config.toml");
  fs.writeFileSync(cfgPath,
    `port = ${port}\ntoken = "cli-test-token"\nbind = "127.0.0.1"\napi_enabled = false\ntray_enabled = false\nshell = "/bin/sh"\n${extra}`);
  return cfgPath;
}

// ---------------------------------------------------------------------------
// Part 1: headless subcommands against the real tray.js
// ---------------------------------------------------------------------------
async function headlessSuite() {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-tray-cli-"));
  const home = path.join(tmp, "home");
  fs.mkdirSync(home, { recursive: true });
  // The config lives at the default path under the throwaway HOME:
  // tray's start plan spawns the server without --config, so the
  // server must find the same file at its default location.
  const port = await freePort();
  const cfgPath = writeConfig(path.join(home, ".config", "browser-terminal"), port);
  const cfgDir = path.dirname(cfgPath);
  try {
    // status: no config yet
    let r = await runTray(REAL_TRAY, ["status", "--config", path.join(tmp, "nope", "config.toml")], { home });
    eq(r.status, 0, "cli: status without config exits 0");
    ok(r.stdout.includes("not created yet"), "cli: status reports missing config");
    ok(r.stdout.includes("server: stopped"), "cli: status reports stopped server");
    ok(r.stdout.includes("autostart: off"), "cli: status reports autostart off");

    // unknown command
    r = await runTray(REAL_TRAY, ["bogus", "--config", cfgPath], { home });
    eq(r.status, 1, "cli: unknown command exits 1");
    ok(r.stderr.includes("unknown command: bogus"), "cli: unknown command is named on stderr");

    // status: with config, plus persisted update state + result
    r = await runTray(REAL_TRAY, ["status", "--config", cfgPath], { home });
    eq(r.status, 0, "cli: status with config exits 0");
    ok(r.stdout.includes("(present)"), "cli: status reports present config");
    ok(r.stdout.includes(`version: v${CURRENT}`), "cli: status reports the running version");
    ok(r.stdout.includes(`server: stopped (port ${port})`), "cli: status reports the configured port");
    fs.writeFileSync(path.join(cfgDir, "update-state.json"),
      JSON.stringify({ lastCheckMs: 1, latestVersion: "99.0.0" }));
    fs.writeFileSync(path.join(cfgDir, "update-result.json"),
      JSON.stringify({ at: "2026-01-01T00:00:00.000Z", fromVersion: "0.3.5", toVersion: "0.3.6", outcome: "updated", message: null }));
    r = await runTray(REAL_TRAY, ["status", "--config", cfgPath], { home });
    ok(r.stdout.includes("update: v99.0.0 available"), "cli: status surfaces a known update");
    ok(r.stdout.includes("last update: v0.3.5 -> v0.3.6 succeeded"), "cli: status surfaces the last update result");
    fs.rmSync(path.join(cfgDir, "update-state.json"));
    fs.rmSync(path.join(cfgDir, "update-result.json"));

    // status: corrupt config -> warning + unknown server state
    const badDir = path.join(tmp, "badcfg");
    fs.mkdirSync(badDir, { recursive: true });
    const badCfg = path.join(badDir, "config.toml");
    fs.writeFileSync(badCfg, "this is = = broken =\n");
    r = await runTray(REAL_TRAY, ["status", "--config", badCfg], { home });
    eq(r.status, 0, "cli: status with corrupt config still exits 0");
    ok(r.stderr.includes("warning:"), "cli: corrupt config warns on stderr");
    ok(r.stdout.includes("server: unknown"), "cli: corrupt config -> server state unknown");

    // open / copy-token without a config
    r = await runTray(REAL_TRAY, ["open", "--config", path.join(tmp, "nope.toml")], { home });
    eq(r.status, 1, "cli: open without config exits 1");
    ok(r.stderr.includes("no config yet"), "cli: open without config explains why");
    r = await runTray(REAL_TRAY, ["copy-token", "--config", path.join(tmp, "nope.toml")], { home });
    eq(r.status, 1, "cli: copy-token without config exits 1");
    ok(r.stderr.includes("no config yet"), "cli: copy-token without config explains why");

    // Everything below is Linux-environment-shaped: it assumes no
    // opener/clipboard tool (macOS ships open/pbcopy), systemd user
    // units for autostart, and the XDG default config location that
    // the lifecycle and restart paths resolve under HOME.
    if (process.platform !== "linux") {
      console.log("SKIP: tray-cli environment blocks (Linux only)");
      return;
    }

    // open with a config: no browser in this environment -> failure
    // is reported, not swallowed.
    r = await runTray(REAL_TRAY, ["open", "--config", cfgPath], { home, timeout: 20000 });
    eq(r.status, 1, "cli: open with config but no browser exits 1");
    ok(/failed to open the browser/.test(r.stderr), "cli: open failure names the opener");

    // copy-token with a config: no clipboard tool installed here.
    r = await runTray(REAL_TRAY, ["copy-token", "--config", cfgPath], { home });
    eq(r.status, 1, "cli: copy-token without a clipboard tool exits 1");
    ok(/failed to copy/.test(r.stderr), "cli: copy failure is named");

    // autostart: query / off-noop / on writes the unit / off removes it
    r = await runTray(REAL_TRAY, ["autostart", "--config", cfgPath], { home });
    eq(r.stdout.trim(), "autostart: off", "cli: autostart query -> off");
    r = await runTray(REAL_TRAY, ["autostart", "off", "--config", cfgPath], { home });
    eq(r.status, 0, "cli: autostart off when off exits 0");
    eq(r.stdout.trim(), "autostart: off", "cli: autostart off is a noop");
    r = await runTray(REAL_TRAY, ["autostart", "on", "--config", cfgPath], { home });
    const unitPath = path.join(home, ".config", "systemd", "user", "browser-terminal.service");
    ok(fs.existsSync(unitPath), "cli: autostart on writes the systemd unit");
    // systemctl has no user bus in this environment, so the load
    // commands fail — but the plan execution up to them is the point.
    ok(r.status === 0 || /systemctl/.test(r.stderr), "cli: autostart on runs the load plan");
    if (fs.existsSync(unitPath)) {
      r = await runTray(REAL_TRAY, ["autostart", "--config", cfgPath], { home });
      eq(r.stdout.trim(), "autostart: tray", "cli: autostart query sees the tray unit");
      r = await runTray(REAL_TRAY, ["autostart", "off", "--config", cfgPath], { home });
      eq(r.status, 0, "cli: autostart off exits 0");
      ok(!fs.existsSync(unitPath), "cli: autostart off removes the unit");
    }

    // start / stop lifecycle against the real server
    r = await runTray(REAL_TRAY, ["stop", "--config", cfgPath], { home });
    eq(r.stdout.trim(), "server already stopped", "cli: stop when stopped");
    r = await runTray(REAL_TRAY, ["start", "--config", cfgPath], { home });
    eq(r.stdout.trim(), "server started", "cli: start spawns the server");
    const up = await waitFor(async () => {
      try {
        const res = await fetch(`http://127.0.0.1:${port}/version?token=cli-test-token`);
        return res.status === 200 ? true : null;
      } catch (_) { return null; }
    }, 10000);
    ok(up, "cli: started server answers /version");
    r = await runTray(REAL_TRAY, ["status", "--config", cfgPath], { home });
    ok(r.stdout.includes("server: running"), "cli: status sees the running server");
    r = await runTray(REAL_TRAY, ["start", "--config", cfgPath], { home });
    eq(r.stdout.trim(), "server already running", "cli: start when running");
    r = await runTray(REAL_TRAY, ["stop", "--config", cfgPath], { home });
    eq(r.stdout.trim(), "server stopped", "cli: stop kills the server");
    const down = await waitFor(async () => {
      try { await fetch(`http://127.0.0.1:${port}/version`); return null; } catch (_) { return true; }
    }, 10000);
    ok(down, "cli: stopped server no longer answers");
    r = await runTray(REAL_TRAY, ["stop", "--config", cfgPath], { home });
    eq(r.stdout.trim(), "server already stopped", "cli: stop again is a noop");

    // Issue #49: a start whose server never answers must not claim
    // success (the garbled-VBS start on Windows printed "started"
    // while nothing ran). Occupy the port with a dumb TCP listener
    // that drops connections without speaking HTTP: the probe never
    // reads 'running', the spawned app dies on EADDRINUSE, and the
    // start must report the non-response instead.
    {
      const net = require("net");
      const busyPort = await freePort();
      const busyCfg = writeConfig(path.join(tmp, "busy"), busyPort);
      const dummy = net.createServer((s) => s.destroy());
      await new Promise((res) => dummy.listen(busyPort, "127.0.0.1", res));
      try {
        r = await runTray(REAL_TRAY, ["start", "--config", busyCfg], { home });
        eq(r.stdout.trim(), "server started but not responding",
           "cli: start that never answers says so (Issue #49)");
      } finally {
        dummy.close();
      }
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

// ---------------------------------------------------------------------------
// Part 2: update flow against a copied install + stub releases server
// ---------------------------------------------------------------------------
// Test fixture for Issue #68, appended to a bundle's server.js: the
// app exits shortly after its first /version answer — the incident's
// "answered once, then vanished". Keyed to the answer rather than
// to a timer from startup, so the worker's confirmation always sees
// the server first, however slow the machine. mode "once" dies only
// the first time (the marker file remembers), "always" on every run.
function dieAfterAnswerFixture(mode, marker) {
  return `
;(() => {
  const original = sendJson;
  let armed = false;
  sendJson = function (res, code, obj) {
    const out = original(res, code, obj);
    if (!armed && obj && obj.name === 'browser-terminal' && typeof obj.version === 'string') {
      const once = ${JSON.stringify(mode === "once")};
      const marker = ${JSON.stringify(marker || "")};
      if (!once || !require('fs').existsSync(marker)) {
        armed = true;
        if (once) require('fs').writeFileSync(marker, 'died once\\n');
        setTimeout(() => process.exit(1), 700);
      }
    }
    return out;
  };
})();
`;
}

function makeBundle(dir, version, { brokenServer = false, omitTray = false, dieMode = null, dieMarker = null } = {}) {
  const bdir = fs.mkdtempSync(path.join(os.tmpdir(), "bt-bundle-"));
  fs.mkdirSync(path.join(bdir, "src"), { recursive: true });
  fs.writeFileSync(path.join(bdir, "package.json"), JSON.stringify({ name: "browser-terminal", version }, null, 2));
  fs.copyFileSync(path.join(REPO, "package-lock.json"), path.join(bdir, "package-lock.json"));
  fs.writeFileSync(path.join(bdir, "README.md"), `bundle ${version}\n`);
  fs.writeFileSync(path.join(bdir, "src", "server.js"),
    brokenServer ? "throw new Error('broken bundle server');\n"
                 : fs.readFileSync(path.join(REPO, "src", "server.js"), "utf8") +
                   (dieMode ? dieAfterAnswerFixture(dieMode, dieMarker) : ""));
  if (!omitTray) fs.copyFileSync(path.join(REPO, "src", "tray.js"), path.join(bdir, "src", "tray.js"));
  // The rest of src/ must come along or the swapped server cannot run.
  for (const f of fs.readdirSync(path.join(REPO, "src"))) {
    if (f === "server.js" || f === "tray.js") continue;
    fs.copyFileSync(path.join(REPO, "src", f), path.join(bdir, "src", f));
  }
  const name = `browser-terminal-v${version}.tar.gz`;
  const out = path.join(dir, name);
  const r = spawnSync("tar", ["-czf", out, "-C", bdir, "src", "package.json", "package-lock.json", "README.md"],
    { encoding: "utf8" });
  if (r.status !== 0) throw new Error("tar failed: " + r.stderr);
  fs.rmSync(bdir, { recursive: true, force: true });
  const bytes = fs.readFileSync(out);
  return { name, bytes, sha256: crypto.createHash("sha256").update(bytes).digest("hex") };
}

async function updateSuite() {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-update-e2e-"));
  const home = path.join(tmp, "home");
  fs.mkdirSync(home, { recursive: true });

  // Copied install tree (version = CURRENT from the real package.json).
  const install = path.join(tmp, "install");
  fs.mkdirSync(install, { recursive: true });
  fs.cpSync(path.join(REPO, "src"), path.join(install, "src"), { recursive: true });
  for (const f of ["package.json", "package-lock.json", "README.md", "LICENSE"]) {
    fs.copyFileSync(path.join(REPO, f), path.join(install, f));
  }
  fs.symlinkSync(path.join(REPO, "node_modules"), path.join(install, "node_modules"), "dir");
  const copyTray = path.join(install, "src", "tray.js");
  const installVersion = () => JSON.parse(fs.readFileSync(path.join(install, "package.json"), "utf8")).version;

  const port = await freePort();
  // Default config location under the throwaway HOME, for the same
  // reason as in the headless suite (restart spawns read it there).
  const cfgPath = writeConfig(path.join(home, ".config", "browser-terminal"), port);
  const cfgDir = path.dirname(cfgPath);

  // Stub releases server with a switchable "latest release".
  const bundleDir = path.join(tmp, "bundles");
  fs.mkdirSync(bundleDir, { recursive: true });
  let latest = null; // { tag, bundle|null, digestOverride, sizeOverride }
  const stub = http.createServer((req, res) => {
    const pathname = new URL(req.url, "http://x").pathname;
    if (pathname === "/latest") {
      if (!latest) { res.writeHead(404); res.end(); return; }
      const assets = [];
      if (latest.bundle) {
        assets.push({
          name: latest.bundle.name,
          browser_download_url: `http://127.0.0.1:${stub.address().port}/dl/${latest.bundle.name}`,
          size: latest.sizeOverride !== undefined ? latest.sizeOverride : latest.bundle.bytes.length,
          digest: "sha256:" + (latest.digestOverride || latest.bundle.sha256),
        });
      }
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ tag_name: `v${latest.tag}`, assets }));
      return;
    }
    if (pathname.startsWith("/dl/")) {
      const name = decodeURIComponent(pathname.slice(4));
      const f = path.join(bundleDir, name);
      if (fs.existsSync(f)) { res.writeHead(200); res.end(fs.readFileSync(f)); }
      else { res.writeHead(404); res.end(); }
      return;
    }
    res.writeHead(404); res.end();
  });
  await new Promise((r) => stub.listen(0, "127.0.0.1", r));
  const stubUrl = `http://127.0.0.1:${stub.address().port}/latest`;
  const env = { BT_RELEASES_URL: stubUrl };
  const runCopy = (args, extra = {}) => runTray(copyTray, [...args, "--config", cfgPath], { home, env, ...extra });

  let serverChild = null;
  const startCopyServer = async () => {
    serverChild = spawn(process.execPath, [path.join(install, "src", "server.js"), "--config", cfgPath],
      { env: { ...process.env, HOME: home, BT_NO_TRAY: "1" }, cwd: install, stdio: ["ignore", "pipe", "pipe"] });
    let out = "";
    serverChild.stdout.on("data", (d) => { out += d; });
    serverChild.stderr.on("data", (d) => { out += d; });
    const up = await waitFor(() => out.includes("listening") || null, 10000);
    if (!up) throw new Error("copy server did not start: " + out);
  };
  const serverVersion = async () => {
    try {
      const res = await fetch(`http://127.0.0.1:${port}/version?token=cli-test-token`);
      if (res.status !== 200) return null;
      return (await res.json()).version;
    } catch (_) { return null; }
  };
  const serverPid = async () => {
    try {
      const res = await fetch(`http://127.0.0.1:${port}/version?token=cli-test-token`);
      if (res.status !== 200) return null;
      return (await res.json()).pid;
    } catch (_) { return null; }
  };
  const readResult = () => {
    try { return JSON.parse(fs.readFileSync(path.join(cfgDir, "update-result.json"), "utf8")); }
    catch (_) { return null; }
  };

  try {
    // check: no releases at all (stub 404s)
    let r = await runCopy(["update"]);
    eq(r.status, 0, "update: check with no releases exits 0");
    ok(r.stdout.includes("latest release: (none published yet)"), "update: no releases reported");

    // check: release == current
    const cur = makeBundle(bundleDir, CURRENT);
    latest = { tag: CURRENT, bundle: cur };
    r = await runCopy(["update"]);
    ok(r.stdout.includes("up to date"), "update: same version -> up to date");
    r = await runCopy(["update", "apply"]);
    ok(r.stdout.includes(`already up to date (v${CURRENT})`), "update: apply when current is a noop");

    // check: newer release without a bundle asset
    latest = { tag: "9.9.8", bundle: null };
    r = await runCopy(["update"]);
    ok(r.stdout.includes("a newer release exists but has no installable bundle asset"),
       "update: newer without asset reported");
    r = await runCopy(["update", "apply"]);
    ok(r.stdout.includes("exists but its release has no installable bundle"),
       "update: apply with no asset explains and stops");

    // check: newer release with a bundle
    const b37 = makeBundle(bundleDir, "9.9.9");
    latest = { tag: "9.9.9", bundle: b37 };
    r = await runCopy(["update"]);
    ok(r.stdout.includes("latest release: v9.9.9"), "update: newer release shown");
    ok(r.stdout.includes("update available"), "update: update offered");

    // apply (foreground): detaches a worker; poll for the outcome.
    r = await runCopy(["update", "apply"]);
    eq(r.status, 0, "update: foreground apply exits 0");
    ok(r.stdout.includes("updating to v9.9.9 in the background"), "update: foreground apply detaches");
    ok(r.stdout.includes("progress log:"), "update: foreground apply names the log");
    const applied = await waitFor(() => (installVersion() === "9.9.9" ? true : null), 30000);
    ok(applied, "update: detached worker swapped the install to 9.9.9");
    const resultSeen = await waitFor(() => {
      try {
        const j = JSON.parse(fs.readFileSync(path.join(cfgDir, "update-result.json"), "utf8"));
        return j.outcome === "updated" && j.toVersion === "9.9.9" ? j : null;
      } catch (_) { return null; }
    });
    ok(resultSeen, "update: worker recorded the successful result");
    ok(fs.readFileSync(path.join(cfgDir, "update.log"), "utf8").includes("updated to v9.9.9"),
       "update: worker progress went to update.log");
    r = await runCopy(["status"]);
    ok(r.stdout.includes("last update: v0.3.6 -> v9.9.9 succeeded") || r.stdout.includes("-> v9.9.9 succeeded"),
       "update: status shows the recorded result");

    // apply (worker, server running): full stop -> swap -> restart ->
    // version confirmation against the real (copied) server.
    await startCopyServer();
    eq(await serverVersion(), "9.9.9", "update: copy server runs 9.9.9 before apply");
    const b40 = makeBundle(bundleDir, "9.9.10");
    latest = { tag: "9.9.10", bundle: b40 };
    r = await runCopy(["update", "apply", "--update-worker"], { timeout: 60000 });
    eq(r.status, 0, "update: worker apply with running server exits 0");
    ok(r.stdout.includes("v9.9.10 installed; restarting the server"), "update: worker reports the swap");
    ok(r.stdout.includes("updated to v9.9.10"), "update: worker confirms the new version");
    eq(installVersion(), "9.9.10", "update: install is now 9.9.10");
    eq(await serverVersion(), "9.9.10", "update: restarted server reports 9.9.10");
    serverChild = null; // the apply restarted it; find it via the port from here on

    // Issue #68: the restart step is no longer silent. The worker
    // logs what it is about to run, the PID it spawned, the
    // confirmation, and both persistence checks (default spacing:
    // 10s) with the answering PID — which must be the process that
    // is actually serving now. The record carries the restart state
    // separately from the update outcome.
    {
      const out = r.stdout;
      ok(/restart: plan: .*spawn/.test(out) && out.includes(copyTray), "restart68: the spawn plan is logged with its command");
      ok(/restart: spawned pid \d+/.test(out), "restart68: the spawned pid is logged");
      ok(/restart: start result: started/.test(out), "restart68: the start result is logged");
      const conf = out.match(/restart: confirmation: v9\.9\.10 answered \(pid (\d+)\)/);
      ok(conf, "restart68: the confirmation is logged with the answering pid");
      const c1 = out.match(/check 1\/2: v9\.9\.10, pid (\d+)/);
      const c2 = out.match(/check 2\/2 \(after 10s\): v9\.9\.10, pid (\d+)/);
      ok(c1 && c2, "restart68: both persistence checks are logged, 10s apart");
      eq(c1 && c2 && c1[1], c2 && c2[1], "restart68: the same pid answered both checks");
      eq(c2 && Number(c2[1]), await serverPid(), "restart68: the logged pid is the process serving now");
      const rec = readResult();
      eq(rec && rec.outcome, "updated", "restart68: the record says updated");
      eq(rec && rec.restart, "confirmed", "restart68: the record says the restart was confirmed");
      eq(rec && rec.message, null, "restart68: a confirmed restart carries no message");
    }

    // digest mismatch: refused before anything changes.
    const bBad = makeBundle(bundleDir, "9.9.11");
    latest = { tag: "9.9.11", bundle: bBad, digestOverride: "0".repeat(64) };
    r = await runCopy(["update", "apply", "--update-worker"], { timeout: 60000 });
    eq(r.status, 1, "update: digest mismatch exits 1");
    ok(r.stderr.includes("checksum mismatch"), "update: digest mismatch is named");
    eq(installVersion(), "9.9.10", "update: digest mismatch changes nothing");
    const failResult = JSON.parse(fs.readFileSync(path.join(cfgDir, "update-result.json"), "utf8"));
    eq(failResult.outcome, "failed", "update: digest mismatch recorded as failed");
    ok(failResult.message.includes("checksum mismatch"), "update: recorded failure carries the reason");

    // size mismatch: refused even earlier.
    latest = { tag: "9.9.11", bundle: bBad, sizeOverride: bBad.bytes.length + 10 };
    r = await runCopy(["update", "apply", "--update-worker"], { timeout: 60000 });
    eq(r.status, 1, "update: size mismatch exits 1");
    ok(r.stderr.includes("download size mismatch"), "update: size mismatch is named");
    eq(installVersion(), "9.9.10", "update: size mismatch changes nothing");

    // bundle whose package.json disagrees with the tag.
    const bWrong = makeBundle(bundleDir, "9.9.10"); // bundle says 9.9.10
    latest = { tag: "9.9.12", bundle: { ...bWrong, name: "browser-terminal-v9.9.12.tar.gz" } };
    fs.copyFileSync(path.join(bundleDir, bWrong.name), path.join(bundleDir, "browser-terminal-v9.9.12.tar.gz"));
    latest.bundle.bytes = fs.readFileSync(path.join(bundleDir, "browser-terminal-v9.9.12.tar.gz"));
    latest.bundle.sha256 = crypto.createHash("sha256").update(latest.bundle.bytes).digest("hex");
    r = await runCopy(["update", "apply", "--update-worker"], { timeout: 60000 });
    eq(r.status, 1, "update: bundle/tag version mismatch exits 1");
    ok(r.stderr.includes("does not match the release"), "update: version mismatch is named");
    eq(installVersion(), "9.9.10", "update: version mismatch changes nothing");

    // bundle missing src/tray.js.
    const bNoTray = makeBundle(bundleDir, "9.9.13", { omitTray: true });
    latest = { tag: "9.9.13", bundle: bNoTray };
    r = await runCopy(["update", "apply", "--update-worker"], { timeout: 60000 });
    eq(r.status, 1, "update: bundle missing tray.js exits 1");
    ok(r.stderr.includes("missing src/server.js or src/tray.js"), "update: missing entry is named");
    eq(installVersion(), "9.9.10", "update: incomplete bundle changes nothing");

    // rollback: the new server is broken, so the old one must return.
    const bBroken = makeBundle(bundleDir, "9.9.14", { brokenServer: true });
    latest = { tag: "9.9.14", bundle: bBroken };
    r = await runCopy(["update", "apply", "--update-worker"], { timeout: 120000 });
    eq(r.status, 1, "update: broken new server exits 1");
    ok(r.stderr.includes("rolled back"), "update: rollback is reported");
    eq(installVersion(), "9.9.10", "update: rollback restores the old install");
    const backUp = await waitFor(async () => ((await serverVersion()) === "9.9.10" ? true : null), 15000);
    ok(backUp, "update: old server is serving again after rollback");
    const rbResult = JSON.parse(fs.readFileSync(path.join(cfgDir, "update-result.json"), "utf8"));
    eq(rbResult.outcome, "failed", "update: rollback recorded as failed");

    // Issue #68, the incident itself: the restarted server answers
    // once and then vanishes. With the first start dying and the
    // retry surviving, the worker must notice (second check, same
    // PID required), retry the start once, and record the restart
    // as recovered — with the retry and its outcome in the log.
    const fastPersist = { BT_RESTART_PERSIST_MS: "2500" };
    const bOnce = makeBundle(bundleDir, "9.9.15", { dieMode: "once", dieMarker: path.join(tmp, "died-once.marker") });
    latest = { tag: "9.9.15", bundle: bOnce };
    r = await runTray(copyTray, ["update", "apply", "--update-worker", "--config", cfgPath],
      { home, env: { ...env, ...fastPersist }, timeout: 120000 });
    eq(r.status, 0, "restart68: an apply whose first start vanished still exits 0");
    ok(fs.existsSync(path.join(tmp, "died-once.marker")), "restart68: the first start really died after answering");
    ok(/check 2\/2 \(after 2\.5s\): no answer/.test(r.stdout), "restart68: the second check sees the server gone");
    ok(/retrying the start once via the autostart launcher route/.test(r.stdout), "restart68: the retry is logged");
    ok(/restart retry: plan: /.test(r.stdout) && /restart retry: spawned pid \d+/.test(r.stdout),
       "restart68: the retry logs its own plan and spawned pid");
    {
      const firstPid = (r.stdout.match(/first start check 1\/2: v9\.9\.15, pid (\d+)/) || [])[1];
      const retryPid = (r.stdout.match(/retry check 2\/2 \(after 2\.5s\): v9\.9\.15, pid (\d+)/) || [])[1];
      ok(firstPid && retryPid && firstPid !== retryPid, "restart68: the log shows which pid answered before and after the retry");
      eq(Number(retryPid), await serverPid(), "restart68: the recovered pid is the process serving now");
      const rec = readResult();
      eq(rec && rec.outcome, "updated", "restart68: a recovered restart is recorded as updated");
      eq(rec && rec.restart, "recovered", "restart68: the record says the restart needed the retry");
      eq(await serverVersion(), "9.9.15", "restart68: the server is serving the new version after the retry");
    }

    // Nothing can be kept up: every start answers once and dies.
    // The update itself succeeded (no rollback: the new version was
    // confirmed), so the record still says updated — but it carries
    // "restart could not be confirmed", and status surfaces it.
    const bAlways = makeBundle(bundleDir, "9.9.16", { dieMode: "always" });
    latest = { tag: "9.9.16", bundle: bAlways };
    r = await runTray(copyTray, ["update", "apply", "--update-worker", "--config", cfgPath],
      { home, env: { ...env, ...fastPersist }, timeout: 120000 });
    eq(r.status, 0, "restart68: an apply whose server cannot be kept up still exits 0 (the update applied)");
    ok(r.stdout.includes("updated to v9.9.16"), "restart68: the worker still reports the update");
    ok(r.stdout.includes("restart could not be confirmed"), "restart68: the worker says the restart could not be confirmed");
    ok(!r.stdout.includes("the server was restarted on the new version"), "restart68: no claim of a successful restart");
    eq(installVersion(), "9.9.16", "restart68: no rollback — the new version stays installed");
    {
      const rec = readResult();
      eq(rec && rec.outcome, "updated", "restart68: the record still says the update succeeded");
      eq(rec && rec.toVersion, "9.9.16", "restart68: the record names the installed version");
      eq(rec && rec.restart, "unconfirmed", "restart68: the record marks the restart as unconfirmed");
      ok(rec && typeof rec.message === "string" && rec.message.startsWith("restart could not be confirmed"),
         "restart68: the record carries the restart-could-not-be-confirmed message");
      const down = await waitFor(async () => ((await serverVersion()) === null ? true : null), 5000);
      ok(down, "restart68: indeed nothing is serving");
      r = await runCopy(["status"]);
      ok(r.stdout.includes("-> v9.9.16 succeeded"), "restart68: status still reports the update as succeeded");
      ok(r.stdout.includes("restart could not be confirmed"), "restart68: status surfaces the unconfirmed restart");
      ok(r.stdout.includes("server: stopped"), "restart68: status shows the stopped server next to it");
      ok(fs.readFileSync(path.join(cfgDir, "update.log"), "utf8").length > 0, "restart68: update.log exists for the detached path");
    }

    // check against a dead releases endpoint -> exit 1 (no news is
    // only for the tray's background check; the CLI surfaces it).
    r = await runTray(copyTray, ["update", "--config", cfgPath],
      { home, env: { BT_RELEASES_URL: "http://127.0.0.1:1/latest" }, timeout: 30000 });
    eq(r.status, 1, "update: unreachable releases endpoint exits 1");
  } finally {
    // Whatever server the applies left running must not outlive us.
    // The restarts spawn the app as tray.js, so match both entries.
    spawnSync("pkill", ["-f", path.join(install, "src", "server.js")]);
    spawnSync("pkill", ["-f", path.join(install, "src", "tray.js")]);
    if (serverChild) { try { serverChild.kill("SIGTERM"); } catch (_) {} }
    stub.close();
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

function runTrayGui(args, { home, env = {}, timeout = 45000 } = {}) {
  return new Promise((resolve) => {
    const preload = path.join(__dirname, "fixtures", "fake-systray-preload.cjs");
    const child = spawn(process.execPath, ["--require", preload, REAL_TRAY, ...args], {
      env: { ...process.env, HOME: home, XDG_CONFIG_HOME: path.join(home, ".config"), ...env },
      stdio: ["ignore", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (d) => { stdout += d; });
    child.stderr.on("data", (d) => { stderr += d; });
    const timer = setTimeout(() => { try { child.kill("SIGKILL"); } catch (_) {} }, timeout);
    child.on("error", (error) => { clearTimeout(timer); resolve({ status: null, stdout, stderr, error }); });
    child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr, error: null }); });
  });
}

async function guiSuite() {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "bt-tray-gui-"));
  try {
    const port = await freePort();
    // The config must live at the default path for this HOME: the
    // plain (non-service) start plan spawns the server without
    // --config, so it reads the default config — the same reason
    // the update suite further up uses the default path.
    const cfgDir = path.join(home, ".config", "browser-terminal");
    fs.mkdirSync(cfgDir, { recursive: true });
    const cfgPath = path.join(cfgDir, "config.toml");
    fs.writeFileSync(cfgPath, [
      `port = ${port}`,
      'token = "gui-token"',
      'bind = "127.0.0.1"',
      "api_enabled = false",
      "tray_enabled = true",
      'shell = "/bin/sh"',
      "",
    ].join("\n"));
    const logPath = path.join(home, "tray-actions.log");
    const guiEnv = {
      FAKE_TRAY_LOG: logPath,
      // The detached update worker spawned by the Update menu item
      // must not reach the real GitHub API: a dead loopback port
      // makes its check fail fast and be recorded as an error.
      BT_RELEASES_URL: "http://127.0.0.1:1/releases",
    };

    // Run A: full click tour. The GUI auto-starts the stopped server
    // on launch; the tour then exercises every menu action, an
    // unknown action id, and finally Quit.
    let r = await runTrayGui(["--config", cfgPath], {
      home,
      env: {
        ...guiEnv,
        FAKE_TRAY_ACTIONS: JSON.stringify([
          { at: 2500, click: "start" },
          { at: 4500, click: "stop" },
          { at: 6000, click: "autostart" },
          { at: 7000, click: "open" },
          { at: 8000, click: "copy-token" },
          { at: 9000, click: "update" },
          { at: 9500, click: "channel" },
          { at: 10000, click: "bogus" },
          { at: 11000, click: "quit" },
        ]),
      },
    });
    eq(r.status, 0, "gui: click tour exits 0 via Quit");
    ok(fs.existsSync(logPath) && fs.readFileSync(logPath, "utf8").includes("update-item"),
       "gui: menu updates were pushed to the backend (as update-item diffs, Issue #50)");
    ok(fs.readFileSync(cfgPath, "utf8").includes('update_channel = "rc"'),
       "gui: channel menu item switched the config to the rc channel");
    // Issue #50 (rc.14): tray.log must exist from a HEALTHY start —
    // rc.13 logged only failures, so on the owner's machine "no
    // tray.log" could not distinguish "nothing was logged" from
    // "logging itself is broken". The startup line proves the
    // file and its path, and every click of the tour left its
    // synchronous bracket (received -> action start -> done); the
    // scripted bogus click is recorded as unresolved, never
    // dispatched.
    {
      const guiTrayLog = fs.readFileSync(path.join(cfgDir, "tray.log"), "utf8");
      ok(guiTrayLog.includes("tray: gui attached"), "gui: tray.log carries the startup line (Issue #50)");
      ok(/tray: gui attached \(pid=\d+ ppid=\d+ exe=\S+ install=\S+;/.test(guiTrayLog),
         "gui: the attach line carries pid, parent pid, exe and install path (Issue #68)");
      ok(guiTrayLog.includes("tray click received") && guiTrayLog.includes("btId=channel"),
         "gui: clicks are recorded in tray.log before dispatch (Issue #50)");
      ok(guiTrayLog.includes("tray action start: channel") && guiTrayLog.includes("tray action done: channel"),
         "gui: dispatch is bracketed in tray.log (Issue #50)");
      ok(guiTrayLog.includes("unresolved") && !guiTrayLog.includes("tray action start: bogus"),
         "gui: the bogus click was recorded as unresolved, not dispatched (Issue #50)");
    }
    r = await runTray(REAL_TRAY, ["status", "--config", cfgPath], { home });
    ok(r.stdout.includes("server: stopped"), "gui: Stop menu item stopped the auto-started server");
    r = await runTray(REAL_TRAY, ["autostart", "off", "--config", cfgPath], { home });
    eq(r.status, 0, "gui: autostart cleanup");

    // Run B (Issue #50): the backend helper exiting on its own
    // must NOT end the app — on the owner's Windows machine the
    // helper dying took the server down with it. The exit is
    // recorded in tray.log next to the config, the server keeps
    // answering, and SIGTERM still ends the app cleanly.
    {
      const preload = path.join(__dirname, "fixtures", "fake-systray-preload.cjs");
      const child = spawn(process.execPath, ["--require", preload, REAL_TRAY, "--config", cfgPath], {
        env: { ...process.env, HOME: home, XDG_CONFIG_HOME: path.join(home, ".config"),
               ...guiEnv, FAKE_TRAY_ACTIONS: JSON.stringify([{ at: 1500, exit: true }]) },
        stdio: ["ignore", "pipe", "pipe"],
      });
      let childStatus = null;
      const closed = new Promise((res) => child.on("close", (s) => { childStatus = s; res(s); }));
      const trayLogPath = path.join(cfgDir, "tray.log");
      const port = Number((fs.readFileSync(cfgPath, "utf8").match(/port\s*=\s*(\d+)/) || [])[1]);
      let logText = "";
      for (let i = 0; i < 100 && !logText.includes("tray helper exited"); i++) {
        await new Promise((res) => setTimeout(res, 200));
        try { logText = fs.readFileSync(trayLogPath, "utf8"); } catch (_) { /* not yet */ }
      }
      ok(logText.includes("tray helper exited"), "gui: helper exit recorded in tray.log (Issue #50)");
      ok(logText.includes("the server keeps running"), "gui: tray.log notes the server survives (Issue #50)");
      eq(childStatus, null, "gui: the app is still running after the helper exit (Issue #50)");
      let alive = false;
      try { await fetch(`http://127.0.0.1:${port}/`); alive = true; } catch (_) { /* refused */ }
      ok(alive, "gui: the server still answers after the helper exit (Issue #50)");
      child.kill("SIGTERM");
      eq(await closed, 0, "gui: SIGTERM still ends the app with code 0 after a helper exit");
    }
    r = await runTray(REAL_TRAY, ["stop", "--config", cfgPath], { home });
    eq(r.status, 0, "gui: cleanup stop after backend-exit run");

    // Run C: a tray.lock held by a live process blocks a second
    // instance, which reports and exits 0.
    fs.writeFileSync(path.join(cfgDir, "tray.lock"), String(process.pid));
    r = await runTrayGui(["--config", cfgPath], { home, env: { ...guiEnv, FAKE_TRAY_ACTIONS: "[]" } });
    eq(r.status, 0, "gui: lock-busy instance exits 0");
    ok(r.stdout.includes("already running"), "gui: lock-busy instance explains itself");
    fs.rmSync(path.join(cfgDir, "tray.lock"), { force: true });

    // Run D: Quit stops the server too (the tray IS the server —
    // one process, one lifecycle). The app starts its core on
    // launch; a Quit click must end the process AND the server.
    r = await runTrayGui(["--config", cfgPath], {
      home,
      env: {
        ...guiEnv,
        FAKE_TRAY_ACTIONS: JSON.stringify([{ at: 4000, click: "quit" }]),
      },
    });
    eq(r.status, 0, "gui: Quit ends the app process");
    const afterQuit = await runTray(REAL_TRAY, ["status", "--config", cfgPath], { home });
    ok(afterQuit.stdout.includes("server: stopped"), "gui: Quit stopped the server with the tray");
  } finally {
    // The plain stop plan matches the server by path; make sure no
    // server spawned from this repo outlives the suite.
    try { spawnSync("pkill", ["-f", path.join(REPO, "src", "server.js")]); } catch (_) {}
    try { spawnSync("pkill", ["-f", path.join(REPO, "src", "tray.js")]); } catch (_) {}
    fs.rmSync(home, { recursive: true, force: true });
  }
}

(async () => {
  if (process.platform === "win32") {
    console.log("SKIP: tray-cli tests (posix only)");
  } else {
    await headlessSuite();
    if (process.platform === "linux") {
      await updateSuite();
    } else {
      console.log("SKIP: update E2E suite (Linux only: XDG config location + service control)");
    }
    if (process.platform === "darwin") {
      // The GUI suite stubs systray2; on darwin the tray uses the
      // native Swift helper instead, so the stub never engages.
      console.log("SKIP: gui suite (systray2 stub does not apply to the darwin helper)");
    } else {
      await guiSuite();
    }
  }
  console.log(failures === 0 ? "\nALL TRAY-CLI TESTS PASSED" : "\n" + failures + " TRAY-CLI TEST(S) FAILED");
  process.exit(failures === 0 ? 0 : 1);
})();

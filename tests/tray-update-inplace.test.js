"use strict";

// In-place update tests for src/tray.js.
//
// The tray-cli update suite exercises applyUpdate end to end, but
// against a *copied* install tree — necessary for behaviour tests,
// yet it leaves the apply code in the real src/tray.js unexecuted.
// This suite runs the real tray.js `update apply` (foreground and
// detached worker) against this repository itself, with the
// releases endpoint stubbed locally. Every file an apply can swap
// is snapshotted first and restored after each case (verified with
// git status), so the tree is left exactly as it was found.

const fs = require("fs");
const http = require("http");
const os = require("os");
const path = require("path");
const crypto = require("crypto");
const { spawn, spawnSync } = require("child_process");

const REPO = path.join(__dirname, "..");
const REAL_TRAY = path.join(REPO, "src", "tray.js");
const CURRENT = JSON.parse(fs.readFileSync(path.join(REPO, "package.json"), "utf8")).version;
const SWAPPABLE = ["src", "package.json", "package-lock.json", "README.md", "LICENSE"];

let failures = 0;
function ok(cond, label) {
  if (cond) console.log("PASS:", label);
  else { failures++; console.log("FAIL:", label); }
}
function eq(a, b, label) {
  if (a === b) console.log("PASS:", label);
  else { failures++; console.log("FAIL:", label, "\n  expected:", b, "\n  actual:  ", a); }
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function waitFor(fn, timeoutMs = 8000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const v = await fn();
    if (v) return v;
    await sleep(150);
  }
  return null;
}
function freePort() {
  return new Promise((resolve) => {
    const s = http.createServer();
    s.listen(0, "127.0.0.1", () => { const p = s.address().port; s.close(() => resolve(p)); });
  });
}
function runTray(args, { home, env = {}, timeout = 90000 } = {}) {
  return new Promise((resolve) => {
    const child = spawn(process.execPath, [REAL_TRAY, ...args], {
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

function snapshot() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "bt-inplace-snap-"));
  for (const e of SWAPPABLE) {
    const live = path.join(REPO, e);
    if (fs.existsSync(live)) fs.cpSync(live, path.join(dir, e), { recursive: true });
  }
  return dir;
}
function restore(snap) {
  for (const e of SWAPPABLE) {
    const live = path.join(REPO, e);
    const saved = path.join(snap, e);
    fs.rmSync(live, { recursive: true, force: true });
    if (fs.existsSync(saved)) fs.cpSync(saved, live, { recursive: true });
  }
  fs.rmSync(path.join(REPO, ".update-staging"), { recursive: true, force: true });
  fs.rmSync(path.join(REPO, ".update-backup"), { recursive: true, force: true });
}
function repoVersion() {
  return JSON.parse(fs.readFileSync(path.join(REPO, "package.json"), "utf8")).version;
}
let baselinePorcelain = null;
function treeClean() {
  const r = spawnSync("git", ["status", "--porcelain", "--", ...SWAPPABLE], { cwd: REPO, encoding: "utf8" });
  return r.status === 0 && r.stdout === baselinePorcelain;
}
function readResult(cfgDir) {
  try { return JSON.parse(fs.readFileSync(path.join(cfgDir, "update-result.json"), "utf8")); }
  catch (_) { return null; }
}

// Build a release bundle from this tree with a bumped version (and
// optionally a broken server) and serve it from a loopback stub.
function buildBundle(version, { brokenServer = false, dieOnceMarker = null } = {}) {
  const stage = fs.mkdtempSync(path.join(os.tmpdir(), "bt-inplace-bundle-"));
  const root = path.join(stage, "root");
  fs.mkdirSync(root);
  fs.cpSync(path.join(REPO, "src"), path.join(root, "src"), { recursive: true });
  const pkg = JSON.parse(fs.readFileSync(path.join(REPO, "package.json"), "utf8"));
  pkg.version = version;
  fs.writeFileSync(path.join(root, "package.json"), JSON.stringify(pkg, null, 2) + "\n");
  for (const f of ["package-lock.json", "README.md", "LICENSE"]) {
    const srcPath = path.join(REPO, f);
    if (fs.existsSync(srcPath)) fs.copyFileSync(srcPath, path.join(root, f));
  }
  if (brokenServer) {
    fs.writeFileSync(path.join(root, "src", "server.js"),
      fs.readFileSync(path.join(root, "src", "server.js"), "utf8") + "\nthrow new Error('broken bundle');\n");
  }
  if (dieOnceMarker) {
    // Issue #68 fixture: the app exits shortly after its first
    // /version answer, once (the marker remembers) — the incident's
    // "answered once, then vanished", keyed to the answer so the
    // worker's confirmation always sees the server first.
    fs.writeFileSync(path.join(root, "src", "server.js"),
      fs.readFileSync(path.join(root, "src", "server.js"), "utf8") + `
;(() => {
  const original = sendJson;
  let armed = false;
  sendJson = function (res, code, obj) {
    const out = original(res, code, obj);
    const marker = ${JSON.stringify(dieOnceMarker)};
    if (!armed && obj && obj.name === 'browser-terminal' && typeof obj.version === 'string' && !require('fs').existsSync(marker)) {
      armed = true;
      require('fs').writeFileSync(marker, 'died once\\n');
      setTimeout(() => process.exit(1), 700);
    }
    return out;
  };
})();
`);
  }
  const name = `browser-terminal-v${version}.tar.gz`;
  const file = path.join(stage, name);
  // Normalize ownership: the tree's files carry group nogroup, and
  // extracting entries owned by an unmapped gid fails on some
  // mounts. A real release bundle is built from a fresh checkout
  // with uniform ownership anyway.
  const tar = spawnSync("tar", ["--owner=0", "--group=0", "--numeric-owner", "-czf", file, "-C", root, "."], { encoding: "utf8" });
  if (tar.status !== 0) throw new Error("tar failed: " + tar.stderr);
  const buf = fs.readFileSync(file);
  return { name, buf, size: buf.length, sha: crypto.createHash("sha256").update(buf).digest("hex"), stage };
}

async function startStub() {
  const state = { release: null, corruptDigest: false, slowDlMs: 0 };
  const server = http.createServer((req, res) => {
    if (req.url === "/releases") {
      if (!state.release) { res.writeHead(404); res.end(); return; }
      const b = state.release;
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({
        tag_name: `v${b.version}`,
        assets: [{
          name: b.name,
          size: b.size,
          digest: "sha256:" + (state.corruptDigest ? "0".repeat(64) : b.sha),
          browser_download_url: `http://127.0.0.1:${server.address().port}/dl/${b.name}`,
        }],
      }));
      return;
    }
    if (req.url && req.url.startsWith("/dl/") && state.release) {
      const buf = state.release.buf;
      const send = () => { res.writeHead(200, { "content-type": "application/gzip" }); res.end(buf); };
      if (state.slowDlMs > 0) setTimeout(send, state.slowDlMs);
      else send();
      return;
    }
    res.writeHead(404); res.end();
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  return { server, state, url: `http://127.0.0.1:${server.address().port}/releases` };
}

async function main() {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "bt-inplace-home-"));
  const snap = snapshot();
  baselinePorcelain = spawnSync("git", ["status", "--porcelain", "--", ...SWAPPABLE], { cwd: REPO, encoding: "utf8" }).stdout;
  const stub = await startStub();
  try {
    const port = await freePort();
    const cfgDir = path.join(home, ".config", "browser-terminal");
    fs.mkdirSync(cfgDir, { recursive: true });
    const cfgPath = path.join(cfgDir, "config.toml");
    fs.writeFileSync(cfgPath, [
      `port = ${port}`,
      'token = "inplace-token"',
      'bind = "127.0.0.1"',
      "api_enabled = false",
      "tray_enabled = false",
      'shell = "/bin/sh"',
      "",
    ].join("\n"));
    // BT_RESTART_PERSIST_MS shortens the 10s spacing of the restart
    // persistence checks (Issue #68); the default spacing is
    // exercised end to end by the tray-cli update suite.
    const env = { BT_RELEASES_URL: stub.url, BT_RESTART_PERSIST_MS: "2500" };
    const versionAt = async () => {
      try {
        const r = await fetch(`http://127.0.0.1:${port}/version?token=inplace-token`);
        return (await r.json()).version;
      } catch (_) { return null; }
    };

    // 1. Foreground apply, server stopped: the CLI only launches
    // the detached worker (Issue #14), so poll for its outcome.
    let b = buildBundle("9.9.20");
    stub.state.release = { version: "9.9.20", ...b };
    let r = await runTray(["update", "apply"], { home, env });
    eq(r.status, 0, "inplace: foreground apply exits 0");
    ok(r.stdout.includes("in the background"), "inplace: foreground apply detaches the worker");
    const done1 = await waitFor(() => {
      const res = readResult(cfgDir);
      return repoVersion() === "9.9.20" && res && res.outcome === "updated" && res.toVersion === "9.9.20" ? res : null;
    }, 30000);
    ok(done1, "inplace: detached worker swapped the tree to 9.9.20");
    restore(snap);
    eq(repoVersion(), CURRENT, "inplace: snapshot restore brings the version back");
    ok(treeClean(), "inplace: tree is clean after restore");

    // 2. Detached worker apply with the server running: the server
    // is stopped, swapped and restarted by the worker.
    r = await runTray(["start"], { home });
    eq(r.status, 0, "inplace: server start");
    eq(await waitFor(versionAt, 10000), CURRENT, "inplace: server runs the current version");
    b = buildBundle("9.9.21");
    stub.state.release = { version: "9.9.21", ...b };
    r = await runTray(["update", "apply", "--update-worker"], { home, env });
    eq(r.status, 0, "inplace: worker apply exits 0");
    const result = readResult(cfgDir);
    eq(result && result.outcome, "updated", "inplace: worker recorded success");
    eq(result && result.toVersion, "9.9.21", "inplace: worker recorded the new version");
    eq(await waitFor(versionAt, 15000), "9.9.21", "inplace: restarted server reports 9.9.21");
    // Issue #68: the restart step is logged (plan, spawned pid,
    // confirmation, both persistence checks) and the record carries
    // the restart state.
    ok(/restart: plan: .*spawn/.test(r.stdout), "inplace: the restart plan is logged (Issue #68)");
    ok(/restart: spawned pid \d+/.test(r.stdout), "inplace: the spawned pid is logged (Issue #68)");
    ok(/restart: confirmation: v9\.9\.21 answered \(pid \d+\)/.test(r.stdout), "inplace: the confirmation is logged (Issue #68)");
    {
      const c1 = r.stdout.match(/check 1\/2: v9\.9\.21, pid (\d+)/);
      const c2 = r.stdout.match(/check 2\/2 \(after 2\.5s\): v9\.9\.21, pid (\d+)/);
      ok(c1 && c2 && c1[1] === c2[1], "inplace: the same pid answered both persistence checks (Issue #68)");
    }
    eq(result && result.restart, "confirmed", "inplace: worker recorded the confirmed restart (Issue #68)");
    r = await runTray(["stop"], { home });
    eq(r.status, 0, "inplace: stop after worker apply");
    restore(snap);
    ok(treeClean(), "inplace: tree is clean after the worker case");

    // 2b. Issue #68: the restarted server answers once and then
    // vanishes. The worker notices on the second check, retries the
    // start once through the autostart launcher route (no unit is
    // registered here, so it falls back to the direct launcher),
    // and records the restart as recovered.
    r = await runTray(["start"], { home });
    eq(r.status, 0, "inplace: server start (restart-retry case)");
    eq(await waitFor(versionAt, 10000), CURRENT, "inplace: server runs again before the restart-retry case");
    const dieMarker = path.join(home, "died-once.marker");
    b = buildBundle("9.9.26", { dieOnceMarker: dieMarker });
    stub.state.release = { version: "9.9.26", ...b };
    r = await runTray(["update", "apply", "--update-worker"], { home, env });
    eq(r.status, 0, "inplace: apply whose first start vanished exits 0 (Issue #68)");
    ok(fs.existsSync(dieMarker), "inplace: the first start really died after answering (Issue #68)");
    ok(/check 2\/2 \(after 2\.5s\): no answer/.test(r.stdout), "inplace: the second check sees the server gone (Issue #68)");
    ok(/retrying the start once via the autostart launcher route/.test(r.stdout), "inplace: the retry is logged (Issue #68)");
    ok(/restart retry: no autostart unit is registered/.test(r.stdout), "inplace: the retry names the route it had to take (Issue #68)");
    ok(/restart retry: spawned pid \d+/.test(r.stdout), "inplace: the retry logs its spawned pid (Issue #68)");
    const recovered = readResult(cfgDir);
    eq(recovered && recovered.outcome, "updated", "inplace: a recovered restart is recorded as updated (Issue #68)");
    eq(recovered && recovered.restart, "recovered", "inplace: the record says the restart needed the retry (Issue #68)");
    eq(await waitFor(versionAt, 15000), "9.9.26", "inplace: the server serves the new version after the retry (Issue #68)");
    r = await runTray(["stop"], { home });
    eq(r.status, 0, "inplace: stop after the restart-retry case");
    restore(snap);
    ok(treeClean(), "inplace: tree is clean after the restart-retry case");

    // 3. A bundle whose server cannot start rolls back.
    r = await runTray(["start"], { home });
    eq(r.status, 0, "inplace: server start (rollback case)");
    eq(await waitFor(versionAt, 10000), CURRENT, "inplace: server runs again before rollback case");
    b = buildBundle("9.9.22", { brokenServer: true });
    stub.state.release = { version: "9.9.22", ...b };
    r = await runTray(["update", "apply", "--update-worker"], { home, env });
    eq(r.status, 1, "inplace: broken bundle apply exits 1");
    const rb = readResult(cfgDir);
    eq(rb && rb.outcome, "failed", "inplace: rollback recorded as failed");
    eq(repoVersion(), CURRENT, "inplace: rollback restored the tree in place");
    eq(await waitFor(versionAt, 15000), CURRENT, "inplace: server is back on the old version");
    r = await runTray(["stop"], { home });
    eq(r.status, 0, "inplace: stop after rollback");
    restore(snap);
    ok(treeClean(), "inplace: tree is clean after the rollback case");

    // 4. Digest mismatch refuses before anything is touched.
    b = buildBundle("9.9.23");
    stub.state.release = { version: "9.9.23", ...b };
    stub.state.corruptDigest = true;
    r = await runTray(["update", "apply", "--update-worker"], { home, env });
    eq(r.status, 1, "inplace: digest mismatch exits 1");
    ok((r.stderr + r.stdout).includes("checksum mismatch"), "inplace: digest mismatch is named");
    eq(repoVersion(), CURRENT, "inplace: digest mismatch left the tree untouched");
    ok(treeClean(), "inplace: tree is clean after the digest case");

    // 5. Issue #48: while an apply is running, update-result.json
    // already holds an in-progress record naming the phase — so a
    // worker that vanishes mid-apply leaves a diagnosable trace —
    // and `status` flags an in-progress record whose heartbeat
    // went stale as a stalled apply instead of staying silent.
    stub.state.corruptDigest = false;
    b = buildBundle("9.9.24");
    stub.state.release = { version: "9.9.24", ...b };
    stub.state.slowDlMs = 3000;
    fs.rmSync(path.join(cfgDir, "update-result.json"), { force: true });
    const worker = spawn(process.execPath, [REAL_TRAY, "update", "apply", "--update-worker"], {
      env: { ...process.env, HOME: home, XDG_CONFIG_HOME: path.join(home, ".config"), ...env },
      stdio: ["ignore", "pipe", "pipe"],
    });
    const workerDone = new Promise((r) => worker.on("close", r));
    const during = await waitFor(() => {
      const res = readResult(cfgDir);
      return res && res.outcome === "in-progress" ? res : null;
    }, 10000);
    ok(during, "inplace: an in-progress record exists while the apply runs (Issue #48)");
    eq(during && during.toVersion, "9.9.24", "inplace: the in-progress record names the target version (Issue #48)");
    ok(during && typeof during.phase === "string" && during.phase.length > 0, "inplace: the in-progress record names its phase (Issue #48)");
    ok(during && typeof during.heartbeatAt === "string" && during.heartbeatAt.length > 0, "inplace: the in-progress record carries a heartbeat (Issue #48)");
    eq(await workerDone, 0, "inplace: the slow-download apply still completes");
    stub.state.slowDlMs = 0;
    const doneSlow = readResult(cfgDir);
    eq(doneSlow && doneSlow.outcome, "updated", "inplace: the terminal record replaces the in-progress one (Issue #48)");
    restore(snap);
    ok(treeClean(), "inplace: tree is clean after the in-progress case");

    const stale = {
      at: new Date(Date.now() - 60 * 60 * 1000).toISOString(),
      heartbeatAt: new Date(Date.now() - 60 * 60 * 1000).toISOString(),
      fromVersion: CURRENT, toVersion: "9.9.25", outcome: "in-progress", phase: "downloading", message: null,
    };
    fs.writeFileSync(path.join(cfgDir, "update-result.json"), JSON.stringify(stale, null, 2) + "\n");
    r = await runTray(["status"], { home, env });
    ok(r.stdout.includes("stalled"), "inplace: status flags a stale in-progress apply as stalled (Issue #48)");
    const fresh = { ...stale, at: new Date().toISOString(), heartbeatAt: new Date().toISOString() };
    fs.writeFileSync(path.join(cfgDir, "update-result.json"), JSON.stringify(fresh, null, 2) + "\n");
    r = await runTray(["status"], { home, env });
    ok(r.stdout.includes("in progress") && !r.stdout.includes("stalled"), "inplace: status shows a fresh in-progress apply without calling it stalled (Issue #48)");
    fs.rmSync(path.join(cfgDir, "update-result.json"), { force: true });
  } finally {
    try { spawnSync("pkill", ["-f", path.join(REPO, "src", "server.js")]); } catch (_) {}
    restore(snap);
    fs.rmSync(snap, { recursive: true, force: true });
    stub.server.close();
    fs.rmSync(home, { recursive: true, force: true });
  }
}

(async () => {
  if (process.platform !== "linux") {
    // The suite drives the apply through the XDG default config
    // location and the direct-spawn restart plan; on darwin the
    // config lives under Library/Application Support and the restart
    // goes through launchd. The macOS apply path is verified on the
    // real machine (Issue #14, 7th).
    console.log("SKIP: tray-update-inplace tests (Linux only)");
  } else {
    await main();
  }
  console.log(failures === 0 ? "\nALL TRAY-UPDATE-INPLACE TESTS PASSED" : "\n" + failures + " TRAY-UPDATE-INPLACE TEST(S) FAILED");
  process.exit(failures === 0 ? 0 : 1);
})();

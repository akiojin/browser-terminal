// Tests for the Issue #8 integration: the tray as part of the
// server's lifecycle.
//
// Unit level (src/tray-core.js, pure): the companion plan the server
// executes (opt-outs, the missing-dependency guard that turns the
// "pulled but never npm-installed" failure into one diagnosable log
// line), the tray GUI's single-instance lock decision, and the
// owned tray's exit rule. Plus src/tray.js parseArgs, which the
// server's spawn line (`tray.js --owned --config <path>`) depends on.
//
// Smoke level (child processes, headless only): the real server
// with the tray disabled by config / by env stays up and says why;
// with the tray enabled the server starts it, keeps serving while
// the tray inevitably fails without a GUI session, and ends on
// SIGTERM.
const fs = require("fs");
const http = require("http");
const os = require("os");
const path = require("path");
const { spawn } = require("child_process");

const core = require("../src/tray-core");
const { parseArgs, runCommands } = require("../src/tray");

let failures = 0;
function eq(actual, expected, name) {
  if (actual === expected) console.log("PASS: " + name);
  else { failures++; console.log("FAIL: " + name + "\n  expected: " + JSON.stringify(expected) + "\n  actual:   " + JSON.stringify(actual)); }
}
function ok(cond, name) { eq(!!cond, true, name); }
function deepEq(actual, expected, name) { eq(JSON.stringify(actual), JSON.stringify(expected), name); }

// --- trayStartupPlan -------------------------------------------------------------
{
  const base = {
    trayEnabled: true,
    env: {},
    modulePresent: () => true,
  };
  const startPlan = core.trayStartupPlan({ ...base, platform: "linux" });
  eq(startPlan.action, "start", "plan: enabled + deps present -> start (in-process)");

  const darwin = core.trayStartupPlan({ ...base, platform: "darwin", modulePresent: () => false });
  eq(darwin.action, "start", "plan: darwin needs no npm GUI dependency (Swift helper)");

  const disabled = core.trayStartupPlan({ ...base, platform: "linux", trayEnabled: false });
  eq(disabled.action, "skip", "plan: tray_enabled = false -> skip");
  ok(/tray_enabled = false/.test(disabled.reason), "plan: disabled reason names the config key");

  const envOff = core.trayStartupPlan({ ...base, platform: "linux", env: { BT_NO_TRAY: "1" } });
  eq(envOff.action, "skip", "plan: BT_NO_TRAY=1 -> skip");
  ok(/BT_NO_TRAY/.test(envOff.reason), "plan: env reason names the variable");
  const envZero = core.trayStartupPlan({ ...base, platform: "linux", env: { BT_NO_TRAY: "0" } });
  eq(envZero.action, "start", "plan: BT_NO_TRAY=0 does not opt out");

  // The Windows failure from Issue #8: code pulled, npm install
  // never run, systray2 missing. The plan must skip with a reason
  // that names the remedy instead of attaching a tray that dies on
  // require.
  const missing = core.trayStartupPlan({ ...base, platform: "win32", modulePresent: () => false });
  eq(missing.action, "skip", "plan: win32 without systray2 -> skip");
  ok(/systray2 is not installed/.test(missing.reason) && /npm install/.test(missing.reason),
     "plan: missing-dependency reason names systray2 and `npm install`");
  const missingLinux = core.trayStartupPlan({ ...base, platform: "linux", modulePresent: (m) => m !== "systray2" });
  eq(missingLinux.action, "skip", "plan: linux without systray2 -> skip");
}

// --- trayLockDecision ------------------------------------------------------------
{
  const alive = (pid) => pid === 4242;
  eq(core.trayLockDecision(null, 100, alive), "acquire", "lock: no lock file -> acquire");
  eq(core.trayLockDecision(4242, 100, alive), "busy", "lock: live other PID -> busy");
  eq(core.trayLockDecision(9999, 100, alive), "acquire", "lock: dead PID (stale lock) -> acquire");
  eq(core.trayLockDecision(100, 100, alive), "acquire", "lock: own PID -> acquire");
}

// --- parseArgs ---------------------------------------------------------------------
{
  deepEq(parseArgs([]), { command: "gui", configPath: null, owned: false, value: null, updateWorker: false },
         "args: no arguments -> gui");
  deepEq(parseArgs(["--owned", "--config", "/c.toml"]),
         { command: "gui", configPath: "/c.toml", owned: true, value: null, updateWorker: false },
         "args: the server's spawn line -> gui, owned, config");
  deepEq(parseArgs(["--config", "/c.toml"]),
         { command: "gui", configPath: "/c.toml", owned: false, value: null, updateWorker: false },
         "args: flags-only invocation -> gui with config (was parsed as a command before)");
  eq(parseArgs(["status"]).command, "status", "args: headless command");
  eq(parseArgs(["status", "--config", "/c.toml"]).configPath, "/c.toml", "args: trailing --config");
  eq(parseArgs(["autostart", "on"]).value, true, "args: autostart on");
  eq(parseArgs(["autostart", "off"]).value, false, "args: autostart off");
  eq(parseArgs(["autostart"]).value, null, "args: autostart without value -> query");
  eq(parseArgs(["update", "apply", "--update-worker"]).updateWorker, true, "args: update worker flag");
  eq(parseArgs(["update", "apply"]).updateWorker, false, "args: plain apply is not the worker");
  eq(parseArgs(["autostart", "on", "--config", "/c.toml"]).configPath, "/c.toml",
     "args: autostart with config");
}

// --- Server smoke tests --------------------------------------------------------------

function freePort() {
  return new Promise((resolve) => {
    const s = http.createServer();
    s.listen(0, "127.0.0.1", () => {
      const p = s.address().port;
      s.close(() => resolve(p));
    });
  });
}

function getStatus(port) {
  return new Promise((resolve) => {
    const req = http.request({ host: "127.0.0.1", port, path: "/", method: "GET", timeout: 3000 }, (res) => {
      res.resume();
      res.on("end", () => resolve(res.statusCode));
    });
    req.on("timeout", () => { req.destroy(); resolve(null); });
    req.on("error", () => resolve(null));
    req.end();
  });
}

async function startServer({ extraConfig = "", env = {} } = {}) {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-integration-"));
  const cfgDir = path.join(tmp, ".config", "browser-terminal");
  fs.mkdirSync(cfgDir, { recursive: true });
  const port = await freePort();
  fs.writeFileSync(path.join(cfgDir, "config.toml"),
    `port = ${port}\ntoken = "test-token"\nbind = "127.0.0.1"\napi_enabled = false\n${extraConfig}`);
  const childEnv = { ...process.env, HOME: tmp, XDG_CONFIG_HOME: path.join(tmp, ".config"), ...env };
  delete childEnv.DISPLAY;
  if (!("BT_NO_TRAY" in env)) delete childEnv.BT_NO_TRAY;
  const child = spawn(process.execPath, [path.join(__dirname, "..", "src", "server.js")], {
    env: childEnv,
    stdio: ["ignore", "pipe", "pipe"],
  });
  let out = "";
  child.stdout.on("data", (d) => { out += d; });
  child.stderr.on("data", (d) => { out += d; });
  const exited = new Promise((r) => child.on("exit", (code, signal) => r({ code, signal })));
  // Wait for the listening line AND the tray line: both are printed
  // in the same startup tick but can arrive in separate pipe chunks.
  const deadline = Date.now() + 15000;
  while (!(out.includes("listening") && out.includes("tray:")) && Date.now() < deadline) {
    if (child.exitCode !== null) break;
    await new Promise((r) => setTimeout(r, 50));
  }
  return { tmp, port, child, exited, output: () => out };
}

async function stopServer(s) {
  s.child.kill("SIGTERM");
  const res = await Promise.race([
    s.exited,
    new Promise((r) => setTimeout(() => r(null), 10000)),
  ]);
  fs.rmSync(s.tmp, { recursive: true, force: true });
  return res;
}

async function smokeTests() {
  // Tray disabled in config: server up, one log line saying why.
  {
    const s = await startServer({ extraConfig: "tray_enabled = false\n" });
    ok(s.output().includes("tray: not started (tray_enabled = false in config)"),
       "smoke: tray_enabled = false is logged as the skip reason");
    eq(await getStatus(s.port), 401, "smoke: server serves (401 without token) with tray disabled");
    const res = await stopServer(s);
    ok(res !== null, "smoke: server exits on SIGTERM (tray disabled)");
  }

  // Tray disabled by env: same contract.
  {
    const s = await startServer({ env: { BT_NO_TRAY: "1" } });
    ok(s.output().includes("tray: not started (BT_NO_TRAY is set)"),
       "smoke: BT_NO_TRAY=1 is logged as the skip reason");
    eq(await getStatus(s.port), 401, "smoke: server serves with BT_NO_TRAY=1");
    const res = await stopServer(s);
    ok(res !== null, "smoke: server exits on SIGTERM (BT_NO_TRAY)");
  }

  // Tray enabled (the default): the app attaches the tray in the
  // same process, and the tray's failure without a GUI session must
  // not affect the server.
  {
    const s = await startServer();
    ok(s.output().includes("tray: started with the server") || s.output().includes("tray: failed to start"),
       "smoke: the in-process tray attempt is logged (headless helper failure is fine)");
    eq(await getStatus(s.port), 401, "smoke: server serves with tray enabled");
    await new Promise((r) => setTimeout(r, 3000));
    eq(s.child.exitCode, null, "smoke: server still alive after the headless tray failure");
    eq(await getStatus(s.port), 401, "smoke: server still serves after the headless tray failure");
    const res = await stopServer(s);
    ok(res !== null && res.code === 0, "smoke: server exits 0 on SIGTERM (tray enabled)");
  }
}

// Plan-command execution with fallbacks (Issue #38): a command
// whose plan entry carries fallbackCommands runs them when it
// fails, and the failure only surfaces when the fallback fails
// too. Exercised with node itself as the command so it behaves the
// same on every platform.
async function runCommandsTests() {
  eq(typeof runCommands, "function", "runCommands: exported for the plan executor tests");
  if (typeof runCommands !== "function") return;
  const fails = [process.execPath, "-e", "process.exit(3)"];
  const works = [process.execPath, "-e", "process.exit(0)"];
  await runCommands([{ argv: works, allowFail: false }]);
  ok(true, "runCommands: a succeeding command resolves");
  await runCommands([{ argv: fails, allowFail: false, fallbackCommands: [{ argv: works, allowFail: false }] }]);
  ok(true, "runCommands: fallback runs when the command fails, and its success resolves");
  let threw = null;
  try {
    await runCommands([{ argv: fails, allowFail: false, fallbackCommands: [{ argv: fails, allowFail: false }] }]);
  } catch (e) { threw = e; }
  ok(threw && /fallback/i.test(threw.message), "runCommands: command + fallback failing rejects, naming both");
  threw = null;
  try {
    await runCommands([{ argv: fails, allowFail: false }]);
  } catch (e) { threw = e; }
  ok(threw && /failed/.test(threw.message), "runCommands: a failing command without fallback rejects (allowFail false)");
  await runCommands([{ argv: fails, allowFail: true }]);
  ok(true, "runCommands: a failing command with allowFail true is swallowed");
}

(async () => {
  await runCommandsTests();
  if (process.platform === "linux" && !process.env.DISPLAY) {
    await smokeTests();
  } else {
    console.log("SKIP: server smoke tests (Linux headless only; macOS/Windows tray startup differs)");
  }
  console.log(failures === 0 ? "\nALL TRAY-INTEGRATION TESTS PASSED" : "\n" + failures + " TRAY-INTEGRATION TEST(S) FAILED");
  process.exit(failures === 0 ? 0 : 1);
})();

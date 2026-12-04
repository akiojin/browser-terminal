// Tests for the session features added after v0.2:
//   - cwd tracking (src/cwd.js + the UI's formatCwdLabel helper)
//   - idle timeout decisions (src/idle.js)
//   - OS service unit generation (src/service-helper.js)
//   - shell spawn arguments (src/shell.js): POSIX sessions are login +
//     interactive so login-shell startup files are honored
//   - an end-to-end pass against a real server: the session list reports
//     the shell's cwd after `cd`, and an idle session is closed when
//     idle_timeout_minutes is set.
const fs = require("fs");
const os = require("os");
const path = require("path");
const { spawn, spawnSync } = require("child_process");
const WebSocket = require("ws");

const { parseOsc7Payload, createOsc7Tracker, readProcCwd, parseLsofCwd } = require("../src/cwd");
const { idleTimeoutMs, isIdle, sweepIntervalMs } = require("../src/idle");
const { launchAgentPlist, systemdUnit, servicePlan, LAUNCHD_LABEL } = require("../src/service-helper");
const { shellArgs, resolveWindowsShellPath } = require("../src/shell");
const { scrollbackCutOffset, trimScrollback } = require("../src/scrollback");

let failures = 0;
function eq(actual, expected, name) {
  if (actual === expected) console.log("PASS: " + name);
  else { failures++; console.log("FAIL: " + name + "\n  expected: " + JSON.stringify(expected) + "\n  actual:   " + JSON.stringify(actual)); }
}
function ok(cond, name) { eq(!!cond, true, name); }

// --- cwd: OSC 7 parsing ------------------------------------------------------
{
  eq(parseOsc7Payload("file:///home/user/proj"), "/home/user/proj", "osc7: plain path");
  eq(parseOsc7Payload("file://localhost/tmp"), "/tmp", "osc7: localhost host accepted");
  eq(parseOsc7Payload("file://otherhost/tmp"), null, "osc7: foreign host rejected");
  eq(parseOsc7Payload("file:///home/user/my%20dir"), "/home/user/my dir", "osc7: percent-decoded");
  eq(parseOsc7Payload("https:///tmp"), null, "osc7: non-file URL rejected");
  eq(parseOsc7Payload(""), null, "osc7: empty rejected");

  const t = createOsc7Tracker();
  eq(t.feed("prompt$ \x1b]7;file:///var/tmp\x07"), "/var/tmp", "osc7 tracker: BEL-terminated");
  eq(t.feed("no sequence here"), null, "osc7 tracker: no sequence -> null");
  const t2 = createOsc7Tracker();
  eq(t2.feed("abc\x1b]7;file:///spl"), null, "osc7 tracker: split sequence waits");
  eq(t2.feed("it/dir\x1b\\"), "/split/dir", "osc7 tracker: ST-terminated split completes");
}

// --- cwd: OS readers ---------------------------------------------------------
{
  if (process.platform === "linux") {
    eq(readProcCwd(process.pid), process.cwd(), "proc: own cwd via /proc");
  }
  eq(readProcCwd(999999, { readlinkSync() { throw new Error("ENOENT"); } }), null,
     "proc: failure -> null");
  eq(parseLsofCwd("p123\nfcwd\nn/Users/someone/proj\n"), "/Users/someone/proj", "lsof: n-line parsed");
  eq(parseLsofCwd("p123\nfcwd\n"), null, "lsof: no n-line -> null");
  eq(parseLsofCwd(""), null, "lsof: empty -> null");
}

// --- idle timeout -------------------------------------------------------------
{
  eq(idleTimeoutMs(undefined), 0, "idle: missing config disables");
  eq(idleTimeoutMs(0), 0, "idle: 0 disables");
  eq(idleTimeoutMs(-5), 0, "idle: negative disables");
  eq(idleTimeoutMs("abc"), 0, "idle: non-numeric disables");
  eq(idleTimeoutMs(30), 30 * 60 * 1000, "idle: 30 minutes in ms");
  eq(idleTimeoutMs(0.05), 3000, "idle: fractional minutes accepted");
  eq(isIdle(1000, 1000 + 2999, 3000), false, "idle: just before deadline stays");
  eq(isIdle(1000, 1000 + 3000, 3000), true, "idle: at deadline closes");
  eq(isIdle(1000, 99999999, 0), false, "idle: disabled never closes");
  eq(sweepIntervalMs(0), 30000, "sweep: disabled -> 30s");
  eq(sweepIntervalMs(3000), 1500, "sweep: half the timeout, clamped");
  eq(sweepIntervalMs(3600000), 30000, "sweep: long timeout -> 30s cap");
}

// --- service helper -------------------------------------------------------------
{
  const plist = launchAgentPlist({
    nodePath: "/opt/homebrew/bin/node",
    serverPath: "/repo/src/server.js",
    workingDir: "/repo",
    logPath: "/home/u/Library/Logs/browser-terminal.log",
  });
  ok(plist.includes(`<string>${LAUNCHD_LABEL}</string>`), "plist: label present");
  ok(plist.includes("<string>/opt/homebrew/bin/node</string>"), "plist: node path present");
  ok(plist.includes("<string>/repo/src/server.js</string>"), "plist: server path present");
  ok(plist.includes("<key>RunAtLoad</key>"), "plist: RunAtLoad present");
  ok(!plist.includes("KeepAlive"), "plist: no KeepAlive (a deliberate stop stays stopped)");

  const unit = systemdUnit({ nodePath: "/usr/bin/node", serverPath: "/repo/src/server.js", workingDir: "/repo" });
  ok(unit.includes("ExecStart=/usr/bin/node /repo/src/server.js"), "unit: ExecStart present");
  ok(unit.includes("WorkingDirectory=/repo"), "unit: WorkingDirectory present");
  ok(unit.includes("WantedBy=default.target"), "unit: user target present");

  const mac = servicePlan("darwin", { homeDir: "/Users/u", nodePath: "/n", serverPath: "/s", workingDir: "/w" });
  eq(mac.supported, true, "plan: darwin supported");
  eq(mac.filePath, "/Users/u/Library/LaunchAgents/com.browser-terminal.plist", "plan: darwin plist path");
  ok(mac.loadCommands.some((c) => c[0] === "launchctl" && c[1] === "load"), "plan: darwin loads via launchctl");

  const lin = servicePlan("linux", { homeDir: "/home/u", nodePath: "/n", serverPath: "/s", workingDir: "/w" });
  eq(lin.filePath, "/home/u/.config/systemd/user/browser-terminal.service", "plan: linux unit path");
  ok(lin.loadCommands.some((c) => c[0] === "systemctl" && c.includes("enable")), "plan: linux enables via systemctl");

  const win = servicePlan("win32", { homeDir: "C:\\Users\\u", nodePath: "n", serverPath: "s", workingDir: "w" });
  eq(win.supported, false, "plan: win32 not automated");
  ok(win.guidance.includes("Task Scheduler"), "plan: win32 guidance mentions Task Scheduler");
}

// --- UI helper: formatCwdLabel --------------------------------------------------
{
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const b = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const e = html.indexOf("/* === UI-HELPERS-END === */");
  if (b < 0 || e < 0) { failures++; console.log("FAIL: UI-HELPERS markers not found"); }
  else {
    const helpers = new Function(html.slice(b, e) + "\nreturn { formatCwdLabel };")();
    eq(helpers.formatCwdLabel("/home/user"), "cwd: /home/user", "ui: cwd label formatted");
    eq(helpers.formatCwdLabel(""), "", "ui: empty cwd -> blank label");
    eq(helpers.formatCwdLabel(null), "", "ui: null cwd -> blank label");
    ok(html.includes('id="cwd"'), "ui: cwd element present in header");
  }
}

// --- UI helpers: session tab title + option label (Issue #43) -------------------
{
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const b = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const e = html.indexOf("/* === UI-HELPERS-END === */");
  if (b < 0 || e < 0) { failures++; console.log("FAIL: UI-HELPERS markers not found (title)"); }
  else {
    const helpers = new Function(html.slice(b, e) +
      "\nreturn { sessionTabTitle, sessionOptionLabel, cwdBaseName, formatMachineLabel };")();
    const { sessionTabTitle, sessionOptionLabel, cwdBaseName, formatMachineLabel } = helpers;
    // Named beats cwd; the distinguishing part always leads.
    eq(sessionTabTitle({ name: "shell-2", user_name: "gwt work", cwd: "/home/u/gwt" }),
       "gwt work · shell-2", "title: user name leads");
    eq(sessionTabTitle({ name: "shell-1", user_name: null, cwd: "/home/u/gwt" }),
       "gwt · shell-1", "title: cwd folder leads when unnamed");
    eq(sessionTabTitle({ name: "shell-1", user_name: "", cwd: "C:\\Users\\u\\proj" }),
       "proj · shell-1", "title: windows cwd basename");
    eq(sessionTabTitle({ name: "shell-1", user_name: null, cwd: "" }),
       "browser-terminal — shell-1", "title: plain fallback without cwd");
    eq(sessionTabTitle({ name: "shell-1", user_name: null, cwd: "/" }),
       "browser-terminal — shell-1", "title: root cwd has no folder name");
    eq(sessionTabTitle({ name: "shell-3", user_name: "  spaced  ", cwd: "/x" }),
       "spaced · shell-3", "title: user name trimmed");
    eq(sessionTabTitle(null), "browser-terminal — shell", "title: null session tolerated");
    // The machine name is NOT part of the tab title (owner decision
    // 2026-12-04, superseding Issue #57's prefix): with the machine
    // leading, tab bars truncate every tab to the same hostname and
    // the session name — the part that changes on a rename (Issue
    // #63) — is pushed out of sight. The machine identity lives in
    // the header strip instead (formatMachineLabel below).
    eq(sessionTabTitle({ name: "shell-2", user_name: "gwt work", cwd: "/home/u/gwt", machine: "7th" }),
       "gwt work · shell-2", "title: machine not prefixed to the user name form");
    eq(sessionTabTitle({ name: "shell-1", user_name: null, cwd: "/home/u/gwt", machine: "WinPC" }),
       "gwt · shell-1", "title: machine not prefixed to the cwd folder form");
    eq(sessionTabTitle({ name: "shell-1", user_name: null, cwd: "", machine: "7th" }),
       "browser-terminal — shell-1", "title: machine not prefixed to the plain fallback");
    eq(sessionTabTitle({ name: "shell-2", user_name: "gwt work", cwd: "/home/u/gwt", machine: "  7th  " }),
       "gwt work · shell-2", "title: machine value irrelevant to the title");
    eq(sessionTabTitle({ name: "shell-2", user_name: "gwt work", cwd: "/home/u/gwt", machine: 42 }),
       "gwt work · shell-2", "title: non-string machine ignored");
    eq(formatMachineLabel("7th"), "7th", "machine label: plain value kept");
    eq(formatMachineLabel("  WinPC "), "WinPC", "machine label: trimmed");
    eq(formatMachineLabel(""), "", "machine label: empty -> blank");
    eq(formatMachineLabel(null), "", "machine label: null -> blank");
    eq(formatMachineLabel(undefined), "", "machine label: undefined -> blank");
    ok(html.includes('id="machine"'), "ui: machine element present in header");
    eq(cwdBaseName("/a/b/"), "b", "basename: trailing slash ignored");
    eq(cwdBaseName(""), "", "basename: empty -> empty");

    eq(sessionOptionLabel({ name: "shell-1", user_name: "gwt work", alive: true }),
       "gwt work (shell-1)", "option: name with label in parens");
    eq(sessionOptionLabel({ name: "shell-1", user_name: null, alive: true }),
       "shell-1", "option: bare label when unnamed");
    eq(sessionOptionLabel({ name: "shell-1", user_name: "x", alive: false }),
       "x (shell-1) (exited)", "option: exited suffix kept");
    ok(html.includes('id="rename"'), "ui: rename button present in header");
    ok(html.includes('id="renameinput"'), "ui: rename input present in header");
  }
}

// --- machine label: config parse + resolution (Issue #57) ----------------------
{
  const { loadOrCreateConfig, resolveMachineLabel } = require("../src/server");
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-machine-"));
  const writeCfg = (name, extra) => {
    const p = path.join(tmp, name);
    fs.writeFileSync(p, ["port = 17337", 'token = "unit-test-token"', extra || ""].join("\n") + "\n");
    return p;
  };
  const labeled = loadOrCreateConfig(writeCfg("labeled.toml", 'machine_label = "my-rig"'));
  eq(labeled.cfg.machine_label, "my-rig", "config: machine_label parsed");
  const unlabeled = loadOrCreateConfig(writeCfg("plain.toml", ""));
  eq(unlabeled.cfg.machine_label, undefined, "config: machine_label absent -> undefined");

  eq(resolveMachineLabel({ machine_label: "test-box" }), "test-box", "machine: config label wins");
  eq(resolveMachineLabel({ machine_label: "  padded  " }), "padded", "machine: label trimmed");
  eq(resolveMachineLabel({ machine_label: "   " }), os.hostname(), "machine: blank label -> hostname");
  eq(resolveMachineLabel({ machine_label: "" }), os.hostname(), "machine: empty label -> hostname");
  eq(resolveMachineLabel({}), os.hostname(), "machine: no label -> hostname");
  eq(resolveMachineLabel({ machine_label: 42 }), os.hostname(), "machine: non-string label -> hostname");
  eq(resolveMachineLabel(null), os.hostname(), "machine: null config -> hostname");
  eq(resolveMachineLabel(labeled.cfg), "my-rig", "machine: parsed config resolves to its label");
  eq(resolveMachineLabel(unlabeled.cfg), os.hostname(), "machine: parsed config without label -> hostname");
  fs.rmSync(tmp, { recursive: true, force: true });
}

// --- shell spawn arguments -----------------------------------------------------
{
  eq(JSON.stringify(shellArgs("darwin")), JSON.stringify(["-l", "-i"]),
     "shellArgs: macOS is login + interactive");
  eq(JSON.stringify(shellArgs("linux")), JSON.stringify(["-l", "-i"]),
     "shellArgs: linux is login + interactive");
  eq(JSON.stringify(shellArgs("win32")), JSON.stringify(["-NoLogo"]),
     "shellArgs: windows keeps -NoLogo only");

  // Windows shell resolution: node-pty cannot spawn a bare name, so the
  // default must be an absolute path (config override wins as-is).
  eq(resolveWindowsShellPath({ configShell: "C:\\custom\\pwsh.exe",
       where: () => "C:\\other\\pwsh.exe", exists: () => true,
       systemRoot: "C:\\Windows" }),
     "C:\\custom\\pwsh.exe",
     "winShell: config override wins");
  eq(resolveWindowsShellPath({ configShell: undefined,
       where: (p) => (p === "pwsh" ? "C:\\Program Files\\PowerShell\\7\\pwsh.exe" : null),
       exists: () => true, systemRoot: "C:\\Windows" }),
     "C:\\Program Files\\PowerShell\\7\\pwsh.exe",
     "winShell: pwsh found via where");
  eq(resolveWindowsShellPath({ configShell: undefined,
       where: (p) => (p === "powershell" ? "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe" : null),
       exists: () => true, systemRoot: "C:\\Windows" }),
     "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
     "winShell: powershell found via where");
  eq(resolveWindowsShellPath({ configShell: undefined,
       where: () => null, exists: () => true, systemRoot: "D:\\WinRoot" }),
     path.join("D:\\WinRoot", "System32", "WindowsPowerShell", "v1.0", "powershell.exe"),
     "winShell: SystemRoot fallback path");

  // End-to-end: with the POSIX args, a real bash must read ~/.bash_profile
  // (a login-only startup file). The marker is set nowhere else, so seeing
  // it proves the login startup path ran.
  if (process.platform !== "win32" && fs.existsSync("/bin/bash")) {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), "bt-shell-test-"));
    try {
      fs.writeFileSync(path.join(home, ".bash_profile"),
        "export BT_LOGIN_MARKER=login-file-read\n");
      const res = spawnSync("/bin/bash",
        [...shellArgs(process.platform), "-c", "printf %s \"$BT_LOGIN_MARKER\""],
        { env: Object.assign({}, process.env, { HOME: home }), encoding: "utf8", timeout: 15000 });
      eq(res.stdout, "login-file-read", "shellArgs: login startup file is read by the spawned shell");
    } finally {
      fs.rmSync(home, { recursive: true, force: true });
    }
  }
}

// --- scrollback trim: replay must start at a parser ground point -------------
{
  const small = Buffer.from("x".repeat(50));
  eq(scrollbackCutOffset(small, 100), 0, "trim: under cap keeps everything");
  eq(trimScrollback(small, 100).length, 50, "trim: under cap returns the buffer");

  const ascii = Buffer.from("x".repeat(300));
  eq(scrollbackCutOffset(ascii, 100), 200, "trim: plain text cuts at the cap target");
  eq(trimScrollback(ascii, 100).length, 100, "trim: plain text keeps exactly cap bytes");

  // "あ" is 3 bytes (E3 81 82): byte 200 is the third byte of a char.
  const wide = Buffer.from("あ".repeat(100), "utf8");
  eq(scrollbackCutOffset(wide, 100), 201, "trim: cut lands on a UTF-8 character boundary");
  eq(trimScrollback(wide, 100).toString("utf8"), "あ".repeat(33), "trim: no mojibake at the cut");

  // Target falls inside a CSI: the tail must not print as literal text.
  const csi = Buffer.from("x".repeat(250) + "\x1b[38;5;196mCOLOR", "utf8");
  eq(trimScrollback(csi, 13).toString("utf8"), "COLOR", "trim: mid-CSI cut skips to the sequence end");

  // Target falls inside an OSC (window title): skip to its terminator.
  const osc = Buffer.from("y".repeat(100) + "\x1b]0;TITLE\x07" + "z".repeat(50), "utf8");
  eq(trimScrollback(osc, 55).toString("utf8"), "z".repeat(50), "trim: mid-OSC cut skips to the terminator");

  // The whole tail lives inside the alt screen: keep the entry sequence
  // so the replay enters the alt screen instead of baking TUI frames
  // onto the main grid (bt-freeze-repro/repro-c-replay-trim.js, C1).
  const head = "shell$ codex\r\n";
  const enter = "\x1b[?1049h";
  const frame = "\x1b[H\x1b[2J" + "TUI-FRAME-1" + "\x1b[3;1H" + "status: working";
  const filler = ("\x1b[3;9H" + "working ").repeat(30);
  const full = Buffer.from(head + enter + frame + filler, "utf8");
  const trimmed = trimScrollback(full, 200);
  eq(trimmed.subarray(0, enter.length).toString("utf8"), enter,
     "trim: alt-screen tail keeps the entry sequence");

  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const TermCore = new Function(
    html.slice(html.indexOf("/* === TERM-CORE-BEGIN === */"), html.indexOf("/* === TERM-CORE-END === */")) +
    "\nreturn TermCore;")();
  const live = new TermCore(40, 6);
  live.feed(full.toString("utf8"));
  const replay = new TermCore(40, 6);
  replay.feed(trimmed.toString("utf8"));
  eq(replay.altActive, true, "trim: replayed stream enters the alt screen");
  eq(replay.altActive, live.altActive, "trim: replayed alt state matches the live client");
  eq(replay.lineText(0), live.lineText(0), "trim: replayed alt frame matches the live client");
  live.feed("\x1b[?1049l");
  replay.feed("\x1b[?1049l");
  eq(live.lineText(0), "shell$ codex", "trim: live client returns to the shell on alt exit");
  // The replay never received the (trimmed-away) shell prompt, so its
  // main screen is blank — the point is that no TUI frame stays baked in.
  eq(replay.lineText(0), "", "trim: no TUI frame baked into the replayed main screen");
}


// --- scrollback trim: irregular scanner paths --------------------------------
// Each case puts the sequence family *before* the cut window so the
// scanner must walk it, then plain text the cut can land on.
{
  const B = (str) => Buffer.from(str, "utf8");
  const withTail = (prefix, total = 300) => B(prefix + "x".repeat(total));

  // DCS / SOS / PM / APC openers are consumed like OSC (to ST or BEL).
  for (const opener of ["\x1bP", "\x1bX", "\x1b^", "\x1b_"]) {
    const buf = withTail(opener + "payload\x1b\\");
    eq(scrollbackCutOffset(buf, 100), buf.length - 100, "trim: " + JSON.stringify(opener) + " sequence is consumed, cut stays in ground text");
  }
  // Charset designation (ESC ( X / ESC ) X) consumes exactly one byte.
  { const buf = withTail("\x1b(0\x1b)B"); eq(scrollbackCutOffset(buf, 100), buf.length - 100, "trim: charset sequences consumed"); }
  // ESC # (DECDWL family) consumes exactly one byte.
  eq(scrollbackCutOffset(withTail("\x1b#8"), 100), 203, "trim: ESC # sequence consumed");
  // A second ESC restarts the escape instead of ending it.
  eq(scrollbackCutOffset(withTail("\x1b\x1b[31m"), 100), 206, "trim: doubled ESC still parses the CSI");
  // OSC aborted by ESC + a non-terminator byte falls back into OSC
  // until the BEL; the cut must not land inside it.
  eq(scrollbackCutOffset(withTail("\x1b]0;ti\x1bXtle\x07"), 100), 212, "trim: OSC with stray ESC inside is consumed to BEL");
  // A CSI aborted by a fresh ESC: the new sequence wins.
  eq(scrollbackCutOffset(withTail("\x1b[38;5\x1b[31m"), 100), 211, "trim: CSI aborted by ESC reparses cleanly");
  // '>'-prefixed CSI and non-alt private modes do not touch alt state.
  { const buf = withTail("\x1b[>4;1m\x1b[?25l\x1b[?47h\x1b[?47l");
    eq(scrollbackCutOffset(buf, 100), buf.length - 100, "trim: prefixed CSI and 47-only alt enter/exit parse"); }
  // RIS (ESC c) clears the alt screen: after it, a ground cut is fine
  // even though an alt entry sequence appeared earlier.
  const ris = B("\x1b[?1049h" + "f".repeat(150) + "\x1bc" + "y".repeat(150));
  eq(scrollbackCutOffset(ris, 100), ris.length - 100, "trim: RIS resets alt state before the cut");

  // A single unbroken CSI longer than the cap: no ground point exists,
  // so the last-resort scan keeps a UTF-8 boundary at/after the target.
  const longCsi = B("\x1b[" + "1".repeat(300));
  eq(scrollbackCutOffset(longCsi, 100), 202, "trim: unbroken CSI falls back to the boundary scan");
  // An unterminated OSC longer than the cap takes the same fallback.
  const longOsc = B("ab\x1b]0;" + "t".repeat(300));
  eq(scrollbackCutOffset(longOsc, 100), longOsc.length - 100, "trim: unterminated OSC falls back to the boundary scan");
  // Nothing but UTF-8 continuation bytes at/after the target: the
  // target itself is returned (no boundary to align to).
  const cont = Buffer.concat([Buffer.from("a".repeat(10)), Buffer.alloc(300, 0x80)]);
  eq(scrollbackCutOffset(cont, 100), 210, "trim: all-continuation tail returns the raw target");
  // Null / empty buffers are tolerated.
  eq(scrollbackCutOffset(null, 100), 0, "trim: null buffer -> 0");
  eq(scrollbackCutOffset(Buffer.alloc(0), 100), 0, "trim: empty buffer -> 0");
}

// --- shell: powershell fallback when even the fallback is missing --------------
{
  const missing = resolveWindowsShellPath({
    configShell: undefined,
    where: () => null,
    exists: () => false,
    systemRoot: "C:\\Windows",
  });
  eq(missing, "powershell", "shell: no powershell anywhere -> bare name as last resort");
}

// --- Integration: real server ---------------------------------------------------
async function integration() {
  if (process.platform === "win32") { console.log("SKIP: integration (posix only)"); return; }
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-features-"));
  const port = 17400 + Math.floor(Math.random() * 400);
  const token = "feature-test-token";
  const cfgPath = path.join(tmp, "config.toml");
  fs.writeFileSync(cfgPath, [
    `port = ${port}`,
    `token = "${token}"`,
    `bind = "127.0.0.1"`,
    `api_enabled = true`,
    `idle_timeout_minutes = 0.05`,
    "",
  ].join("\n"));

  const child = spawn(process.execPath, [path.join(__dirname, "..", "src", "server.js"), "--config", cfgPath],
    { stdio: ["ignore", "pipe", "pipe"], cwd: tmp });
  let serverLog = "";
  child.stdout.on("data", (d) => { serverLog += d; });
  child.stderr.on("data", (d) => { serverLog += d; });

  const base = `http://127.0.0.1:${port}`;
  const headers = { Authorization: `Bearer ${token}`, "Content-Type": "application/json" };
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  async function listSessions() {
    const res = await fetch(`${base}/api/sessions`, { headers });
    if (!res.ok) throw new Error(`list -> ${res.status}`);
    return res.json();
  }
  try {
    // Wait for the server to accept requests.
    let up = false;
    for (let i = 0; i < 50 && !up; i++) {
      try { await listSessions(); up = true; } catch (_) { await sleep(200); }
    }
    ok(up, "integration: server started");
    if (!up) { console.log(serverLog); return; }
    ok(serverLog.includes("session idle timeout"), "integration: idle timeout announced in log");

    // /perf: token-gated like the other UI endpoints; a valid snapshot
    // is appended as one JSON line to perf.log in the server's cwd.
    const perfPayload = { kind: "bt-perf", renders: { count: 3 }, feeds: { bytes: 42 } };
    const perfNoAuth = await fetch(`${base}/perf`, {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify(perfPayload),
    });
    eq(perfNoAuth.status, 401, "integration: /perf without token -> 401");
    const perfRes = await fetch(`${base}/perf?token=${encodeURIComponent(token)}`, {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify(perfPayload),
    });
    eq(perfRes.status, 200, "integration: /perf with token -> 200");
    const perfLines = fs.readFileSync(path.join(tmp, "perf.log"), "utf8").trim().split("\n");
    eq(perfLines.length, 1, "integration: /perf appended exactly one line");
    const perfEntry = JSON.parse(perfLines[0]);
    ok(typeof perfEntry.server_ts === "string" && perfEntry.server_ts.length > 0,
       "integration: /perf line carries the server timestamp");
    eq(perfEntry.renders.count, 3, "integration: /perf line preserves the snapshot body");
    eq(perfEntry.feeds.bytes, 42, "integration: /perf line preserves nested fields");
    const perfBad = await fetch(`${base}/perf?token=${encodeURIComponent(token)}`, {
      method: "POST", headers: { "Content-Type": "application/json" }, body: "{not json",
    });
    eq(perfBad.status, 400, "integration: /perf with invalid JSON -> 400");
    eq(fs.readFileSync(path.join(tmp, "perf.log"), "utf8").trim().split("\n").length, 1,
       "integration: rejected /perf posts append nothing");

    // Token gate: the form submits via GET to "/", so only fields in
    // the form survive. A /?perf=1 request must carry perf=1 through
    // the submit as a hidden field, or the terminal page loads without
    // it and perf measurement never starts.
    const gatePerf = await fetch(`${base}/?perf=1`);
    eq(gatePerf.status, 401, "integration: gate for /?perf=1 -> 401");
    ok((await gatePerf.text()).includes('<input type="hidden" name="perf" value="1">'),
       "integration: gate for /?perf=1 keeps perf as a hidden field");
    const gatePlain = await fetch(`${base}/`);
    eq(gatePlain.status, 401, "integration: gate for / -> 401");
    ok(!(await gatePlain.text()).includes('name="perf"'),
       "integration: gate for / has no perf field");
    const gatePerf0 = await fetch(`${base}/?perf=0`);
    eq(gatePerf0.status, 401, "integration: gate for /?perf=0 -> 401");
    ok(!(await gatePerf0.text()).includes('name="perf"'),
       "integration: gate preserves only perf=1, not perf=0");
    const gateAuth = await fetch(`${base}/?perf=1&token=${encodeURIComponent(token)}`);
    eq(gateAuth.status, 200, "integration: authorized /?perf=1 -> 200 (UI served, no gate)");

    const createRes = await fetch(`${base}/api/sessions`, {
      method: "POST", headers, body: JSON.stringify({ name: "integ" }),
    });
    const created = await createRes.json();
    ok(!!created.id, "integration: session created");
    eq(created.cwd, os.homedir(), "integration: session starts in home dir");

    // WS attach to a nonexistent session id: the error must carry the
    // machine-readable code the client's recovery path keys on.
    const bogus = await new Promise((resolve) => {
      const out = { error: null, closed: false };
      const sock = new WebSocket(`ws://127.0.0.1:${port}/ws?token=${token}&session=deadbeef`);
      sock.on("message", (d, isBinary) => {
        if (isBinary) return;
        try { const m = JSON.parse(d.toString()); if (m.type === "error") out.error = m; } catch (_) {}
      });
      sock.on("close", () => { out.closed = true; resolve(out); });
      sock.on("error", () => {});
      setTimeout(() => { try { sock.close(); } catch (_) {} resolve(out); }, 3000);
    });
    ok(bogus.error && bogus.error.code === "no_such_session",
       "integration: bogus session id returns code no_such_session");
    ok(bogus.closed, "integration: bogus session socket is closed by the server");

    // Destroying a session must close its attached sockets, so the tab
    // is not left as a silent zombie (its recovery path takes over).
    const attached = new WebSocket(`ws://127.0.0.1:${port}/ws?token=${token}&session=new`);
    const sessMsg = await new Promise((resolve) => {
      attached.on("message", (d, isBinary) => {
        if (isBinary) return;
        try { resolve(JSON.parse(d.toString())); } catch (_) {}
      });
      attached.on("error", () => {});
      setTimeout(() => resolve(null), 3000);
    });
    ok(sessMsg && sessMsg.type === "session" && !!sessMsg.id, "integration: ws attach returns a session");
    const attachedClosed = new Promise((resolve) => {
      attached.on("close", () => resolve(true));
      setTimeout(() => resolve(false), 5000);
    });
    if (sessMsg && sessMsg.id) {
      await fetch(`${base}/sessions/${sessMsg.id}?token=${encodeURIComponent(token)}`, { method: "DELETE" });
    }
    ok(await attachedClosed, "integration: destroying a session closes its attached socket");

    await fetch(`${base}/api/exec`, {
      method: "POST", headers,
      body: JSON.stringify({ session: created.id, command: "cd /" }),
    });
    let cwd = null;
    for (let i = 0; i < 40; i++) {
      const list = await listSessions();
      const entry = list.find((s) => s.id === created.id);
      if (entry) cwd = entry.cwd;
      if (cwd === "/") break;
      await sleep(200);
    }
    eq(cwd, "/", "integration: cwd follows `cd /` in the session list");

    // No further input: the idle timeout (3s) must close the session.
    let gone = false;
    for (let i = 0; i < 100; i++) {
      const list = await listSessions();
      if (!list.find((s) => s.id === created.id)) { gone = true; break; }
      await sleep(200);
    }
    ok(gone, "integration: idle session is closed by the timeout");
    ok(serverLog.includes("closing idle session"), "integration: idle close is logged");
  } finally {
    // SIGTERM so the server exits through its handler (and V8 can
    // flush the child's coverage data when running under c8).
    child.kill("SIGTERM");
    await Promise.race([new Promise((r) => child.on("exit", r)), sleep(3000)]);
    if (child.exitCode === null) child.kill("SIGKILL");
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

integration()
  .catch((e) => { failures++; console.log("FAIL: integration threw: " + e.message); })
  .then(() => {
    console.log(failures === 0 ? "\nALL SESSION-FEATURE TESTS PASSED" : "\n" + failures + " SESSION-FEATURE TEST(S) FAILED");
    process.exit(failures === 0 ? 0 : 1);
  });

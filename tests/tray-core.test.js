// Tests for src/tray-core.js: config reading, open-URL building, the
// HTTP server probe, OS integration plans (autostart / start / stop /
// open / clipboard) and the tray menu model. Everything runs against
// temp dirs, fake dependency shims and a stub HTTP server — no GUI, no
// real service manager, no real config is touched.
const fs = require("fs");
const http = require("http");
const os = require("os");
const path = require("path");

const core = require("../src/tray-core");

let failures = 0;
function eq(actual, expected, name) {
  if (actual === expected) console.log("PASS: " + name);
  else { failures++; console.log("FAIL: " + name + "\n  expected: " + JSON.stringify(expected) + "\n  actual:   " + JSON.stringify(actual)); }
}
function ok(cond, name) { eq(!!cond, true, name); }
function deepEq(actual, expected, name) { eq(JSON.stringify(actual), JSON.stringify(expected), name); }

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-tray-"));

// --- defaultConfigPath ------------------------------------------------------
{
  eq(core.defaultConfigPath("darwin", {}, "/Users/u"),
     "/Users/u/Library/Application Support/browser-terminal/config.toml", "config path: darwin");
  eq(core.defaultConfigPath("win32", { APPDATA: "C:\\Users\\u\\AppData\\Roaming" }, "C:\\Users\\u"),
     path.win32.join("C:\\Users\\u\\AppData\\Roaming", "browser-terminal", "config.toml"), "config path: win32 APPDATA");
  eq(core.defaultConfigPath("linux", { XDG_CONFIG_HOME: "/xdg" }, "/home/u"),
     "/xdg/browser-terminal/config.toml", "config path: linux XDG");
  eq(core.defaultConfigPath("linux", {}, "/home/u"),
     "/home/u/.config/browser-terminal/config.toml", "config path: linux default");
}

// --- readConfig ---------------------------------------------------------------
{
  const cfgPath = path.join(tmp, "config.toml");
  eq(core.readConfig(cfgPath), null, "readConfig: missing file -> null");
  fs.writeFileSync(cfgPath, 'port = 17337\ntoken = "test-token-123"\nbind = "127.0.0.1"\n');
  const cfg = core.readConfig(cfgPath);
  eq(cfg.port, 17337, "readConfig: port");
  eq(cfg.token, "test-token-123", "readConfig: token");
  eq(cfg.bind, "127.0.0.1", "readConfig: bind");
  fs.writeFileSync(cfgPath, 'token = "only-token"\n');
  const cfg2 = core.readConfig(cfgPath);
  eq(cfg2.port, 17337, "readConfig: default port when omitted");
  let threw = false;
  fs.writeFileSync(cfgPath, 'token = ""\n');
  try { core.readConfig(cfgPath); } catch (_) { threw = true; }
  ok(threw, "readConfig: empty token throws");
  threw = false;
  fs.writeFileSync(cfgPath, "this is = = not toml [[[\n");
  try { core.readConfig(cfgPath); } catch (_) { threw = true; }
  ok(threw, "readConfig: invalid TOML throws");
}

// --- buildOpenUrl -------------------------------------------------------------
{
  eq(core.buildOpenUrl({ port: 17337, token: "abc", bind: "127.0.0.1" }),
     "http://127.0.0.1:17337/?token=abc", "url: basic");
  eq(core.buildOpenUrl({ port: 9999, token: "a b&c", bind: "0.0.0.0" }),
     "http://127.0.0.1:9999/?token=a%20b%26c", "url: wildcard bind maps to 127.0.0.1, token encoded");
}

// --- open / clipboard commands --------------------------------------------------
{
  deepEq(core.openUrlCommand("darwin", "http://x"), ["open", "http://x"], "open cmd: darwin");
  eq(core.openUrlCommand("win32", "http://x")[0], "rundll32", "open cmd: win32");
  deepEq(core.openUrlCommand("linux", "http://x"), ["xdg-open", "http://x"], "open cmd: linux");
  deepEq(core.clipboardCommand("darwin"), ["pbcopy"], "clipboard cmd: darwin");
  deepEq(core.clipboardCommand("win32"), ["clip"], "clipboard cmd: win32");
  eq(core.clipboardCommand("linux")[0], "xclip", "clipboard cmd: linux");
}

// --- Windows autostart plan -----------------------------------------------------
{
  const opts = { configPath: "C:\\Users\\u\\AppData\\Roaming\\browser-terminal\\config.toml",
                 nodePath: "C:\\Program Files\\nodejs\\node.exe", serverPath: "C:\\bt\\src\\tray.js" };
  const plan = core.windowsAutostartPlan(opts);
  eq(plan.taskName, "browser-terminal", "win plan: task name");
  ok(plan.vbsPath.endsWith("start-browser-terminal.vbs"), "win plan: vbs next to config");
  ok(plan.vbsContents.includes("WScript.Shell"), "win vbs: shell object");
  ok(plan.vbsContents.includes(", 0, False"), "win vbs: hidden window, no wait");
  ok(plan.vbsContents.includes("node.exe") && plan.vbsContents.includes("tray.js"), "win vbs: runs node + script");
  // Issue #39: the Run argument must be ONE VBScript string literal
  // whose value is the full command line. The old generator quoted
  // each path separately, producing two adjacent literals — a
  // VBScript syntax error that made wscript die instantly, so login
  // autostart never worked on Windows.
  eq(core.windowsVbsContents(opts).split("\r\n")[1],
     'sh.Run """C:\\Program Files\\nodejs\\node.exe"" ""C:\\bt\\src\\tray.js""", 0, False',
     "win vbs: Run argument is a single string literal (Issue #39)");
  // Extra args (the start plan passes --config, Issue #24): flags
  // stay bare, values with spaces are quoted, all inside the same
  // single literal.
  eq(core.windowsVbsContents({ ...opts, args: ["--config", "C:\\Users\\u\\My Config\\config.toml"] }).split("\r\n")[1],
     'sh.Run """C:\\Program Files\\nodejs\\node.exe"" ""C:\\bt\\src\\tray.js"" --config ""C:\\Users\\u\\My Config\\config.toml""", 0, False',
     "win vbs: extra args join the same single literal");
  deepEq(plan.enableCommands[0].argv.slice(0, 3), ["schtasks", "/create", "/tn"], "win plan: create argv");
  ok(plan.enableCommands[0].argv.includes("onlogon"), "win plan: onlogon trigger");
  ok(plan.enableCommands[0].argv.includes("/f"), "win plan: /f makes re-enable idempotent");
  deepEq(plan.disableCommands[0].argv.slice(0, 2), ["schtasks", "/delete"], "win plan: delete argv");
  // Issue #38: where schtasks /create is refused, enabling falls
  // back to the per-user Run key (no elevation needed), and
  // disabling removes both registrations.
  eq(plan.runKeyPath, "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run", "win plan: run key path");
  eq(plan.runValueName, "browser-terminal", "win plan: run value name");
  const fb = plan.enableCommands[0].fallbackCommands || [];
  eq(fb.length, 1, "win plan: enable carries one fallback command");
  if (fb.length === 1) {
    deepEq(fb[0].argv, ["reg", "add", "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run",
                        "/v", "browser-terminal", "/t", "REG_SZ",
                        "/d", `wscript.exe "${plan.vbsPath}"`, "/f"],
           "win plan: fallback registers the Run value launching the same wrapper");
    eq(fb[0].allowFail, false, "win plan: the fallback itself must succeed");
  }
  deepEq((plan.runQueryCommand || {}).argv, ["reg", "query", "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run", "/v", "browser-terminal"],
         "win plan: run-key query argv");
  const regDelete = plan.disableCommands.find((c) => c.argv[0] === "reg");
  ok(regDelete && regDelete.argv[1] === "delete" && regDelete.allowFail === true,
     "win plan: disable removes the Run value too (allowFail: it may not exist)");
}

// --- Autostart plans & modes ----------------------------------------------------
const planOpts = { homeDir: "/Users/u", nodePath: "/n", serverPath: "/bt/src/server.js",
                   workingDir: "/bt", configPath: "/cfg/config.toml" };
{
  const legacy = core.autostartPlan("darwin", planOpts);
  eq(legacy.kind, "unit-file", "autostart plan: darwin kind");
  ok(legacy.contents.includes("/bt/src/server.js"), "autostart plan: legacy runs server.js");
  const tray = core.autostartPlan("darwin", { ...planOpts, programPath: "/bt/src/tray.js" });
  ok(tray.contents.includes("/bt/src/tray.js"), "autostart plan: programPath runs tray.js");
  eq(tray.filePath, legacy.filePath, "autostart plan: same plist path (no double registration)");

  const deps = (files) => ({
    existsSync: (p) => p in files,
    readFileSync: (p) => files[p],
    runQuery: () => 1,
  });
  eq(core.autostartMode("darwin", planOpts, deps({})), "off", "mode: no plist -> off");
  eq(core.autostartMode("darwin", planOpts, deps({ [legacy.filePath]: "node /bt/src/server.js" })), "server", "mode: server plist -> server");
  eq(core.autostartMode("darwin", planOpts, deps({ [legacy.filePath]: "node /bt/src/tray.js" })), "tray", "mode: tray plist -> tray");

  const on = core.autostartSetCommands("darwin", { ...planOpts, programPath: "/bt/src/tray.js" }, true, "off");
  ok(on.writeFile && on.writeFile.contents.includes("tray.js"), "set on from off: writes tray plist");
  ok(on.commands.length > 0, "set on from off: loads the agent");
  const convert = core.autostartSetCommands("darwin", { ...planOpts, programPath: "/bt/src/tray.js" }, true, "server");
  ok(convert.writeFile && convert.writeFile.contents.includes("tray.js"), "set on from server: converts to tray");
  const noopOn = core.autostartSetCommands("darwin", planOpts, true, "tray");
  eq(noopOn.writeFile, null, "set on from tray: no-op");
  eq(noopOn.commands.length, 0, "set on from tray: no commands");
  const off = core.autostartSetCommands("darwin", planOpts, false, "tray");
  eq(off.removeFile, legacy.filePath, "set off: removes plist");
  ok(off.commands.length > 0, "set off: unloads the agent");
  const noopOff = core.autostartSetCommands("darwin", planOpts, false, "off");
  eq(noopOff.removeFile, null, "set off from off: no-op");

  const winOn = core.autostartSetCommands("win32",
    { configPath: "C:\\c\\config.toml", nodePath: "n", serverPath: "s", programPath: "C:\\bt\\src\\tray.js" }, true, "off");
  ok(winOn.writeFile && winOn.writeFile.contents.includes("tray.js"), "win set on: vbs runs tray.js");
  eq(winOn.commands[0].argv[1], "/create", "win set on: schtasks create");
}

// --- VBS wrapper encoding (Issue #49) -------------------------------------------
// wscript decodes a .vbs file as the system ANSI code page unless a
// BOM says otherwise, so a wrapper written as BOM-less UTF-8 garbles
// every non-ASCII character in the install path: node cannot find
// the script and dies instantly, while the start that wrote the
// wrapper reports success. The plans must mark the wrapper write
// as UTF-16LE, and the bytes derived from the plan must carry the
// FF FE BOM and decode back to exactly the generated contents.
{
  const jpOpts = { configPath: "C:\\Users\\太郎\\AppData\\Roaming\\browser-terminal\\config.toml",
                   nodePath: "C:\\Program Files\\nodejs\\node.exe",
                   serverPath: "C:\\Users\\太郎\\tools\\browser-terminal\\src\\tray.js" };
  const contents = core.windowsVbsContents(jpOpts);
  ok(contents.split("\r\n")[1].includes("太郎"), "vbs49: contents keep the non-ASCII path");

  const on = core.autostartSetCommands("win32", jpOpts, true, "off");
  eq(on.writeFile.encoding, "utf16le", "vbs49: autostart writeFile is marked utf16le");
  const bytes = core.planFileBytes(on.writeFile);
  eq(bytes[0], 0xff, "vbs49: autostart bytes start with the BOM (FF)");
  eq(bytes[1], 0xfe, "vbs49: autostart bytes start with the BOM (FE)");
  eq(bytes.subarray(2).toString("utf16le"), contents, "vbs49: autostart bytes decode back to the exact contents");
  ok(bytes.subarray(2).toString("utf16le").split("\r\n")[1].startsWith('sh.Run """'),
     "vbs49: decoded wrapper keeps the single-literal Run line");

  const start = core.serverControlPlan("win32", "start",
    { ...jpOpts, trayPath: jpOpts.serverPath, port: 17337, serviceInstalled: false });
  eq(start.spawn.writeFile.encoding, "utf16le", "vbs49: start-plan writeFile is marked utf16le");
  const startBytes = core.planFileBytes(start.spawn.writeFile);
  eq(startBytes[0], 0xff, "vbs49: start-plan bytes start with the BOM (FF)");
  eq(startBytes[1], 0xfe, "vbs49: start-plan bytes start with the BOM (FE)");
  eq(startBytes.subarray(2).toString("utf16le"), start.spawn.writeFile.contents,
     "vbs49: start-plan bytes decode back to the exact contents");

  // Text plans (plist / systemd unit) stay plain UTF-8 with no BOM.
  const unit = core.autostartSetCommands("darwin", planOpts, true, "off");
  ok(unit.writeFile.encoding !== "utf16le", "vbs49: unit-file writeFile is not utf16le");
  const unitBytes = core.planFileBytes(unit.writeFile);
  eq(unitBytes.toString("utf8"), unit.writeFile.contents, "vbs49: unit-file bytes are the plain contents");
}

// --- Restart observability + retry route (Issue #68) -------------------------
{
  // describeStartPlan: one line for update.log saying exactly what
  // the restart step is about to run (the win32 incident left no
  // record of the spawn at all).
  const win = { nodePath: "C:\\node\\node.exe", serverPath: "C:\\bt\\src\\server.js", trayPath: "C:\\bt\\src\\tray.js",
                configPath: "C:\\Users\\u\\AppData\\Roaming\\browser-terminal\\config.toml", port: 17337 };
  const vbsStart = core.describeStartPlan(core.serverControlPlan("win32", "start", { ...win, serviceInstalled: false }));
  ok(vbsStart.includes("spawn") && vbsStart.includes("wscript.exe") && vbsStart.includes("start-browser-terminal.vbs"),
     "plan68: the win32 launcher spawn is described with its command");
  ok(vbsStart.includes("server.log"), "plan68: the spawn description names where the output goes");
  const taskStart = core.describeStartPlan(core.serverControlPlan("win32", "start", { ...win, serviceInstalled: true }));
  ok(taskStart.includes("schtasks /run /tn browser-terminal"), "plan68: a delegated start is described by its command line");
  ok(!taskStart.includes("spawn"), "plan68: a delegated start does not claim a spawn");
  const nix = { nodePath: "/n", serverPath: "/bt/src/server.js", trayPath: "/bt/src/tray.js", configPath: "/cfg/config.toml", port: 17337 };
  const direct = core.describeStartPlan(core.serverControlPlan("linux", "start", { ...nix, serviceInstalled: false }));
  ok(direct.includes("/n /bt/src/tray.js --config /cfg/config.toml"), "plan68: the direct spawn is described with its full argv");
  const dar = core.describeStartPlan(core.serverControlPlan("darwin", "start",
    { ...nix, serviceInstalled: true, plistPath: "/Users/u/Library/LaunchAgents/com.browser-terminal.plist" }));
  ok(dar.includes("launchctl load") && dar.includes("launchctl start"), "plan68: every command of a multi-command plan is described");
  eq(core.describeStartPlan({ commands: [], spawn: null }), "nothing to run", "plan68: an empty plan says so");
  eq(core.describeStartPlan(null), "nothing to run", "plan68: a missing plan says so");

  // autostartLauncherRegistered: can the restart retry go through
  // the OS autostart unit (the route that starts the app at login)?
  const opts = { homeDir: "/home/u", nodePath: "/n", serverPath: "/bt/src/server.js", programPath: "/bt/src/tray.js",
                 workingDir: "/bt", configPath: "/cfg/config.toml" };
  const deps = (o) => ({ existsSync: () => !!o.unit, readFileSync: () => "", runQuery: (argv) => (o.query ? o.query(argv) : 1) });
  eq(core.autostartLauncherRegistered("linux", opts, deps({ unit: true })), true, "route68: linux with the systemd unit -> registered");
  eq(core.autostartLauncherRegistered("linux", opts, deps({ unit: false })), false, "route68: linux without the unit -> not registered");
  eq(core.autostartLauncherRegistered("darwin", { ...opts, homeDir: "/Users/u" }, deps({ unit: true })), true, "route68: darwin with the LaunchAgent -> registered");
  eq(core.autostartLauncherRegistered("darwin", { ...opts, homeDir: "/Users/u" }, deps({ unit: false })), false, "route68: darwin without the LaunchAgent -> not registered");
  const winOpts = { ...win, programPath: win.trayPath, homeDir: "C:\\Users\\u", workingDir: "C:\\bt" };
  eq(core.autostartLauncherRegistered("win32", winOpts, deps({ query: (argv) => (argv[0] === "schtasks" ? 0 : 1) })), true,
     "route68: win32 with the scheduled task -> registered");
  // A Run-key-only registration (Issue #38) has no task for
  // schtasks /run to start, so it does not count as a launch route.
  eq(core.autostartLauncherRegistered("win32", winOpts, deps({ query: (argv) => (argv[0] === "reg" ? 0 : 1) })), false,
     "route68: win32 with only the Run key -> not a launchable unit");
  eq(core.autostartLauncherRegistered("win32", winOpts, deps({})), false, "route68: win32 with nothing registered -> not registered");
  eq(core.autostartLauncherRegistered("freebsd", opts, deps({ unit: true })), false, "route68: an unsupported platform -> not registered");

  // processTag: who wrote this tray.log line? The incident's
  // "tray helper exited" line could not be attributed to the old
  // or the new instance.
  eq(core.processTag({ pid: 4242, ppid: 17, execPath: "/usr/bin/node", installDir: "/bt" }),
     "pid=4242 ppid=17 exe=/usr/bin/node install=/bt", "tag68: pid, parent pid, exe and install path");
  eq(core.processTag({ pid: 4242 }), "pid=4242 ppid=? exe=? install=?", "tag68: unknown fields are marked, never dropped");
}

// --- Server control plans ---------------------------------------------------------
{
  const base = { nodePath: "/n", serverPath: "/bt/src/server.js", configPath: "/cfg/config.toml",
                 plistPath: "/Users/u/Library/LaunchAgents/com.browser-terminal.plist", port: 17337 };
  const svcStart = core.serverControlPlan("darwin", "start", { ...base, serviceInstalled: true });
  deepEq(svcStart.commands.map((c) => c.argv[1]), ["load", "start"], "control: darwin service start delegates to launchctl");
  eq(svcStart.spawn, null, "control: darwin service start does not spawn");
  const svcStop = core.serverControlPlan("darwin", "stop", { ...base, serviceInstalled: true });
  deepEq(svcStop.commands[0].argv, ["launchctl", "stop", "com.browser-terminal"], "control: darwin service stop");
  const directStart = core.serverControlPlan("darwin", "start", { ...base, serviceInstalled: false });
  eq(directStart.commands.length, 0, "control: direct start has no commands");
  deepEq(directStart.spawn.args, ["/bt/src/server.js", "--config", "/cfg/config.toml"], "control: direct start spawns the app entry with the config path");
  const appStart = core.serverControlPlan("linux", "start", { ...base, trayPath: "/bt/src/tray.js", serviceInstalled: false });
  deepEq(appStart.spawn.args, ["/bt/src/tray.js", "--config", "/cfg/config.toml"], "control: direct start spawns tray.js (the app) when trayPath is given");
  eq(directStart.spawn.logPath, "/cfg/server.log", "control: direct start logs next to config");
  const directStop = core.serverControlPlan("linux", "stop", { ...base, serviceInstalled: false });
  deepEq(directStop.commands[0].argv, ["pkill", "-f", "/bt/src/server\\.js( --config .*)?$"], "control: direct stop pkills the app path, anchored so the stop CLI itself never matches");
  const appStop = core.serverControlPlan("linux", "stop", { ...base, trayPath: "/bt/src/tray.js", serviceInstalled: false });
  deepEq(appStop.commands[0].argv, ["pkill", "-f", "(/bt/src/tray\\.js|/bt/src/server\\.js)( --config .*)?$"], "control: direct stop targets the app AND a headless server, anchored");
  const agent = { label: "com.akiojin.browser-terminal", uid: 501, plistPath: "/Users/u/Library/LaunchAgents/com.akiojin.browser-terminal.plist" };
  const agentStop = core.serverControlPlan("darwin", "stop", { ...base, serviceInstalled: false, serverAgent: agent });
  deepEq(agentStop.commands[0].argv, ["launchctl", "bootout", "gui/501/com.akiojin.browser-terminal"], "control: darwin server-agent stop boots out the agent");
  eq(agentStop.spawn, null, "control: darwin server-agent stop does not spawn");
  const agentStart = core.serverControlPlan("darwin", "start", { ...base, serviceInstalled: false, serverAgent: agent });
  deepEq(agentStart.commands[0].argv, ["launchctl", "bootstrap", "gui/501", "/Users/u/Library/LaunchAgents/com.akiojin.browser-terminal.plist"], "control: darwin server-agent start bootstraps first");
  deepEq(agentStart.commands[1].argv, ["launchctl", "kickstart", "-k", "gui/501/com.akiojin.browser-terminal"], "control: darwin server-agent start kickstarts the agent");
  eq(core.serverLaunchAgentPath("/Users/u"), "/Users/u/Library/LaunchAgents/com.akiojin.browser-terminal.plist", "control: server agent plist path");
  const detected = core.detectServerLaunchAgent("darwin", { homeDir: "/Users/u", uid: 501 }, { existsSync: (p) => p.endsWith("com.akiojin.browser-terminal.plist") });
  deepEq(detected, { label: "com.akiojin.browser-terminal", uid: 501, plistPath: "/Users/u/Library/LaunchAgents/com.akiojin.browser-terminal.plist" }, "control: server agent detected when plist exists");
  eq(core.detectServerLaunchAgent("darwin", { homeDir: "/Users/u", uid: 501 }, { existsSync: () => false }), null, "control: no server agent without plist");
  eq(core.detectServerLaunchAgent("linux", { homeDir: "/Users/u", uid: 501 }, { existsSync: () => true }), null, "control: server agent is darwin-only");
  const linStart = core.serverControlPlan("linux", "start", { ...base, serviceInstalled: true });
  deepEq(linStart.commands[0].argv, ["systemctl", "--user", "start", "browser-terminal.service"], "control: linux service start");
  const winStart = core.serverControlPlan("win32", "start", { ...base, serviceInstalled: true });
  deepEq(winStart.commands[0].argv, ["schtasks", "/run", "/tn", "browser-terminal"], "control: win service start runs the task");
  // Issue #37: with no task registered, a plain node spawn stays
  // attached to the caller's console on Windows — closing the
  // terminal kills the app. The direct start must go through the
  // VBS wrapper (wscript: hidden, console-less), written fresh by
  // the plan so it can never be a stale copy.
  const winCfg = "C:\\Users\\u\\AppData\\Roaming\\browser-terminal\\config.toml";
  const winVbs = "C:\\Users\\u\\AppData\\Roaming\\browser-terminal\\start-browser-terminal.vbs";
  const winDirect = core.serverControlPlan("win32", "start",
    { nodePath: "C:\\Program Files\\nodejs\\node.exe", serverPath: "C:\\bt\\src\\server.js",
      trayPath: "C:\\bt\\src\\tray.js", configPath: winCfg, port: 17337, serviceInstalled: false });
  deepEq(winDirect.commands, [], "control: win32 direct start has no commands");
  eq(winDirect.spawn.command, "wscript.exe", "control: win32 direct start launches via wscript (Issue #37)");
  deepEq(winDirect.spawn.args, [winVbs], "control: win32 direct start runs the VBS wrapper");
  const wf = winDirect.spawn.writeFile || { path: null, contents: "" };
  ok(winDirect.spawn.writeFile && wf.path === winVbs,
     "control: win32 direct start writes the wrapper it runs");
  ok(wf.contents.includes("tray.js"),
     "control: win32 wrapper runs the app entry (tray.js)");
  ok(wf.contents.includes("--config") && wf.contents.includes("config.toml"),
     "control: win32 wrapper keeps the caller's config path (Issue #24)");
  eq(wf.contents.split("\r\n")[1],
     'sh.Run """C:\\Program Files\\nodejs\\node.exe"" ""C:\\bt\\src\\tray.js"" --config ""C:\\Users\\u\\AppData\\Roaming\\browser-terminal\\config.toml""", 0, False',
     "control: win32 wrapper is the fixed single-literal form (Issue #39)");
  ok(winDirect.spawn.logPath.endsWith("server.log"), "control: win32 direct start logs next to config");
  const winStop = core.serverControlPlan("win32", "stop", { ...base, serviceInstalled: false });
  eq(winStop.commands[0].argv[0], "powershell", "control: win direct stop via powershell");
  ok(winStop.commands[0].argv.join(" ").includes("17337"), "control: win direct stop targets the port");
}

// --- Menu model -------------------------------------------------------------------
{
  const running = core.menuModel({ serverState: "running", port: 17337, autostart: true, hasConfig: true });
  const byId = Object.fromEntries(running.map((i) => [i.id, i]));
  eq(byId.status, undefined, "menu: no status line (state is carried by start/stop enablement)");
  eq(byId.open.enabled, true, "menu: open enabled when running");
  eq(byId.start.enabled, false, "menu: start disabled when running");
  eq(byId.stop.enabled, true, "menu: stop enabled when running");
  eq(byId.autostart.checked, true, "menu: autostart checked");
  eq(byId.channel.checked, false, "menu: channel defaults to stable (unchecked)");
  eq(byId.channel.enabled, true, "menu: channel toggle is always enabled");
  const rcModel = core.menuModel({ serverState: "running", port: 17337, autostart: true, hasConfig: true, channel: "rc" });
  eq(Object.fromEntries(rcModel.map((i) => [i.id, i])).channel.checked, true, "menu: channel checked on the rc channel");
  const stopped = core.menuModel({ serverState: "stopped", port: 17337, autostart: false, hasConfig: false });
  const byId2 = Object.fromEntries(stopped.map((i) => [i.id, i]));
  eq(byId2.start.enabled, true, "menu: start enabled when stopped");
  eq(byId2.stop.enabled, false, "menu: stop disabled when stopped");
  eq(byId2.open.enabled, false, "menu: open disabled when stopped");
  eq(byId2["copy-token"].enabled, false, "menu: copy-token disabled without config");
  eq(byId2.autostart.checked, false, "menu: autostart unchecked");
  const unknown = core.menuModel({ serverState: "unknown", port: 17337, autostart: false, hasConfig: true });
  const byId3 = Object.fromEntries(unknown.map((i) => [i.id, i]));
  eq(byId3.start.enabled, true, "menu: start enabled when state unknown");
  eq(byId3.stop.enabled, false, "menu: stop disabled when state unknown");
  eq(byId3.update, undefined, "menu: no update item without an update offer");

  const offered = core.menuModel({ serverState: "running", port: 17337, autostart: false, hasConfig: true, update: { version: "0.3.0" } });
  const byId4 = Object.fromEntries(offered.map((i) => [i.id, i]));
  eq(byId4.update.title, "Update available: v0.3.0", "menu: update item names the version");
  // Session guard: live sessions disable the update item and say why.
  const guarded = core.menuModel({ serverState: "running", port: 17337, autostart: false, hasConfig: true,
    update: { version: "0.3.0", blockedBySessions: 2 } });
  const g = Object.fromEntries(guarded.map((i) => [i.id, i]));
  eq(g.update.enabled, false, "menu guard: update disabled while sessions are live");
  eq(g.update.title, "Update available: v0.3.0 (end 2 sessions first)", "menu guard: title says what must happen first");
  const guarded1 = core.menuModel({ serverState: "running", port: 17337, autostart: false, hasConfig: true,
    update: { version: "0.3.0", blockedBySessions: 1 } });
  eq(Object.fromEntries(guarded1.map((i) => [i.id, i])).update.title,
     "Update available: v0.3.0 (end 1 session first)", "menu guard: singular wording for one session");
  const unguarded = core.menuModel({ serverState: "running", port: 17337, autostart: false, hasConfig: true,
    update: { version: "0.3.0", blockedBySessions: 0 } });
  eq(Object.fromEntries(unguarded.map((i) => [i.id, i])).update.enabled, true,
     "menu guard: update enabled with no live sessions");
  eq(byId4.update.enabled, true, "menu: update item enabled");
  const applying = core.menuModel({ serverState: "running", port: 17337, autostart: false, hasConfig: true, update: { version: "0.3.0", applying: true } });
  const byId5 = Object.fromEntries(applying.map((i) => [i.id, i]));
  eq(byId5.update.title, "Updating…", "menu: update item shows progress while applying");
  eq(byId5.update.enabled, false, "menu: update item disabled while applying");
}

// --- probeServer against a stub HTTP server ----------------------------------------

// --- autostartEnabled / schtasks branches / unsupported platforms -------------
{
  const deps = (over) => Object.assign({
    existsSync: () => false,
    readFileSync: () => "",
    runQuery: () => 1,
  }, over);
  const linOpts = { homeDir: "/home/u", nodePath: "/n", serverPath: "/bt/src/server.js", configPath: "/cfg/config.toml" };
  eq(core.autostartEnabled("linux", linOpts, deps({ existsSync: () => true })), true,
     "enabled: linux unit file present -> true");
  eq(core.autostartEnabled("linux", linOpts, deps({})), false,
     "enabled: linux unit file absent -> false");
  const winOpts = { configPath: "C:\\c\\config.toml", nodePath: "n", serverPath: "s" };
  eq(core.autostartEnabled("win32", winOpts, deps({ runQuery: () => 0 })), true,
     "enabled: win32 task query exit 0 -> true");
  eq(core.autostartEnabled("win32", winOpts, deps({ runQuery: () => 1 })), false,
     "enabled: win32 task query exit 1 -> false");
  // Issue #38: the Run-key registration counts as enabled too.
  const byTool = (task, reg) => deps({ runQuery: (argv) => (argv[0] === "reg" ? reg : task) });
  eq(core.autostartEnabled("win32", winOpts, byTool(1, 0)), true,
     "enabled: win32 run-key query exit 0 (no task) -> true");
  eq(core.autostartEnabled("win32", winOpts, byTool(1, 1)), false,
     "enabled: win32 neither task nor run key -> false");
  eq(core.autostartEnabled("aix", linOpts, deps({})), false,
     "enabled: unsupported platform -> false");

  // autostartMode on win32 goes through the scheduled-task query and
  // the VBS wrapper contents.
  eq(core.autostartMode("win32", winOpts, deps({ runQuery: () => 1 })), "off",
     "mode win32: query fails -> off");
  eq(core.autostartMode("win32", winOpts, deps({ runQuery: () => 0, readFileSync: () => "wscript tray.js" })), "tray",
     "mode win32: wrapper runs tray.js -> tray");
  eq(core.autostartMode("win32", winOpts, deps({ runQuery: () => 0, readFileSync: () => "wscript server.js" })), "server",
     "mode win32: wrapper runs server.js -> server");
  eq(core.autostartMode("win32", winOpts, deps({ runQuery: () => 0, readFileSync: () => { throw new Error("gone"); } })), "server",
     "mode win32: unreadable wrapper -> server (legacy assumption)");
  // Issue #38: a Run-key-only registration is ON but is not a
  // controllable service — mode must never read 'server' for it, or
  // Start/Stop would delegate to a scheduled task that does not
  // exist.
  eq(core.autostartMode("win32", winOpts, byTool(1, 0)), "tray",
     "mode win32: run key only (wrapper unread) -> tray, not off/server");
  eq(core.autostartMode("win32", winOpts, { ...byTool(1, 0), readFileSync: () => "wscript server.js" }), "tray",
     "mode win32: run key only + server wrapper -> still tray (no task to delegate to)");
  eq(core.autostartMode("win32", winOpts, { ...byTool(0, 0), readFileSync: () => "wscript server.js" }), "server",
     "mode win32: task present + server wrapper -> server (run key changes nothing)");
  eq(core.autostartMode("aix", linOpts, deps({})), "off", "mode: unsupported platform -> off");

  // autostartSetCommands: win32 disable paths and the unsupported noop.
  const winOffNoop = core.autostartSetCommands("win32", winOpts, false, "off");
  eq(winOffNoop.removeFile, null, "set win32 off from off: no file removal");
  deepEq(winOffNoop.commands, [], "set win32 off from off: no commands");
  const winOff = core.autostartSetCommands("win32", winOpts, false, "tray");
  ok(winOff.removeFile && winOff.removeFile.endsWith("browser-terminal.vbs") || typeof winOff.removeFile === "string",
     "set win32 off: removes the wrapper file");
  eq(winOff.commands[0].argv[1], "/delete", "set win32 off: schtasks delete");
  ok(winOff.commands.some((c) => c.argv[0] === "reg" && c.argv[1] === "delete"),
     "set win32 off: run value deleted too (Issue #38)");
  const winOnFb = core.autostartSetCommands("win32", winOpts, true, "off");
  ok(winOnFb.commands[0].fallbackCommands && winOnFb.commands[0].fallbackCommands[0].argv[0] === "reg",
     "set win32 on: create carries the run-key fallback (Issue #38)");
  const unsup = core.autostartSetCommands("aix", linOpts, true, "off");
  deepEq(unsup, { writeFile: null, removeFile: null, commands: [] }, "set: unsupported platform -> noop plan");

  // serverControlPlan: remaining stop branches + invalid action.
  const base = { nodePath: "/n", serverPath: "/bt/src/server.js", configPath: "/cfg/config.toml",
                 plistPath: "/Users/u/Library/LaunchAgents/com.browser-terminal.plist", port: 17337 };
  const linSvcStop = core.serverControlPlan("linux", "stop", { ...base, serviceInstalled: true });
  deepEq(linSvcStop.commands[0].argv, ["systemctl", "--user", "stop", "browser-terminal.service"],
         "control: linux service stop");
  const winSvcStop = core.serverControlPlan("win32", "stop", { ...base, serviceInstalled: true });
  deepEq(winSvcStop.commands[0].argv, ["schtasks", "/end", "/tn", "browser-terminal"],
         "control: win32 service stop ends the task");
  const bogus = core.serverControlPlan("linux", "restart", { ...base, serviceInstalled: false });
  deepEq(bogus, { commands: [], spawn: null }, "control: unknown action -> empty plan");
}

async function probeTests() {
  const stub = http.createServer((req, res) => { res.writeHead(401); res.end("token required"); });
  await new Promise((r) => stub.listen(0, "127.0.0.1", r));
  const port = stub.address().port;
  eq(await core.probeServer({ port }), "running", "probe: HTTP 401 response -> running");
  await new Promise((r) => stub.close(r));
  // The listener is closed, but a single probe can still race the
  // teardown on some Node/OS combinations; poll briefly for 'stopped'.
  let afterClose = "";
  for (let i = 0; i < 10; i++) {
    afterClose = await core.probeServer({ port, timeoutMs: 800 });
    if (afterClose === "stopped") break;
    await new Promise((r) => setTimeout(r, 150));
  }
  eq(afterClose, "stopped", "probe: refused connection -> stopped");

  // Irregular transports: a request factory that throws synchronously,
  // a request that only ever times out, and a non-refusal socket error
  // must all read as 'unknown', never reject.
  const throwing = { request() { throw new Error("sync boom"); } };
  eq(await core.probeServer({ port: 1, httpImpl: throwing }), "unknown", "probe: sync throw -> unknown");
  const { EventEmitter } = require("events");
  const hanging = {
    request() {
      const req = new EventEmitter();
      req.end = () => { setImmediate(() => req.emit("timeout")); };
      req.destroy = () => {};
      return req;
    },
  };
  eq(await core.probeServer({ port: 1, httpImpl: hanging, timeoutMs: 50 }), "unknown", "probe: timeout -> unknown");
  const resetErr = {
    request() {
      const req = new EventEmitter();
      req.end = () => { const e = new Error("reset"); e.code = "ECONNRESET"; setImmediate(() => req.emit("error", e)); };
      req.destroy = () => {};
      return req;
    },
  };
  eq(await core.probeServer({ port: 1, httpImpl: resetErr }), "unknown", "probe: non-refusal error -> unknown");
}

// `tray.js start` verifies the port answers before claiming the
// server started (Issue #49): waitForServer polls the probe within
// a budget and reports whether the server actually came up.
async function waitTests() {
  const mkDeps = (states) => {
    let t = 0;
    let i = 0;
    return {
      probe: async () => states[Math.min(i++, states.length - 1)],
      sleep: async (ms) => { t += ms; },
      now: () => t,
    };
  };
  eq(await core.waitForServer({ port: 1, timeoutMs: 1000, intervalMs: 100 }, mkDeps(["running"])), true,
     "wait49: already running -> true");
  eq(await core.waitForServer({ port: 1, timeoutMs: 1000, intervalMs: 100 }, mkDeps(["stopped", "stopped", "running"])), true,
     "wait49: comes up within the budget -> true");
  eq(await core.waitForServer({ port: 1, timeoutMs: 1000, intervalMs: 100 }, mkDeps(["stopped"])), false,
     "wait49: never comes up -> false");
  eq(await core.waitForServer({ port: 1, timeoutMs: 1000, intervalMs: 100 }, mkDeps(["unknown"])), false,
     "wait49: unknown is not up -> false");
}

(async () => {
  await probeTests();
  await waitTests();
  fs.rmSync(tmp, { recursive: true, force: true });
  console.log(failures === 0 ? "\nALL TRAY-CORE TESTS PASSED" : "\n" + failures + " TRAY-CORE TEST(S) FAILED");
  process.exit(failures === 0 ? 0 : 1);
})();

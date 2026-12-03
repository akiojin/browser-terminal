// Tests for src/tray-protocol.js: backend selection, the canonical
// menu entries (grouping + separators), the darwin Swift helper's
// JSON-lines protocol (menu message shape, line encoding, event
// parsing) and the darwin helper resolution plan's decision table.
//
// Everything is pure: no fs, no processes, no GUI. The Swift compile
// and the real menu rendering can only be verified on a Mac; that is
// tracked as a real-machine check on the PR.
const protocol = require("../src/tray-protocol");
const core = require("../src/tray-core");

let failures = 0;
function eq(actual, expected, name) {
  if (actual === expected) console.log("PASS: " + name);
  else { failures++; console.log("FAIL: " + name + "\n  expected: " + JSON.stringify(expected) + "\n  actual:   " + JSON.stringify(actual)); }
}
function ok(cond, name) { eq(!!cond, true, name); }
function deepEq(actual, expected, name) { eq(JSON.stringify(actual), JSON.stringify(expected), name); }

// --- backendForPlatform -------------------------------------------------------
{
  eq(protocol.backendForPlatform("darwin"), "darwin-swift", "backend: darwin uses the native Swift helper");
  eq(protocol.backendForPlatform("win32"), "systray2", "backend: win32 stays on systray2");
  eq(protocol.backendForPlatform("linux"), "systray2", "backend: linux stays on systray2");
}

// --- menuEntries ---------------------------------------------------------------
{
  const model = core.menuModel({ serverState: "running", port: 17337, autostart: true, hasConfig: true });
  const entries = protocol.menuEntries(model);
  deepEq(entries.map((e) => (e.kind === "separator" ? "|" : e.id)),
         ["open", "copy-token", "|", "start", "stop", "|", "autostart", "channel", "|", "quit"],
         "entries: grouping and separators match the layout (no leading separator without an update)");
  ok(!entries.some((e) => e.id === "status"), "entries: no status line");
  ok(!entries.some((e) => e.id === "update"), "entries: no update item without an offer");
  const offered = protocol.menuEntries(core.menuModel(
    { serverState: "running", port: 17337, autostart: true, hasConfig: true, update: { version: "0.3.0" } }));
  deepEq(offered.map((e) => (e.kind === "separator" ? "|" : e.id)),
         ["update", "|", "open", "copy-token", "|", "start", "stop", "|", "autostart", "channel", "|", "quit"],
         "entries: the update offer leads the menu when present (it is what the icon badge points at)");
  const autostart = entries.find((e) => e.id === "autostart");
  eq(autostart.checked, true, "entries: autostart check state carried through");
  const open = entries.find((e) => e.id === "open");
  eq(open.enabled, true, "entries: open enabled while running with a config");
  eq(entries.find((e) => e.id === "start").enabled, false, "entries: start disabled while running");
  eq(entries.find((e) => e.id === "stop").enabled, true, "entries: stop enabled while running");
  // A partial model (unknown ids are skipped, never invented).
  deepEq(protocol.menuEntries([{ id: "quit", title: "Quit", enabled: true, checked: false }]).map((e) => e.id || "|"),
         ["quit"], "entries: missing ids are skipped and no stray separators are left behind");
}

// --- swiftMenuMessage / encodeLine / parseHelperLine ----------------------------
{
  const model = core.menuModel({ serverState: "stopped", port: 17337, autostart: false, hasConfig: false });
  const msg = protocol.swiftMenuMessage(protocol.menuEntries(model), "/repo/assets/tray-icon.png");
  eq(msg.type, "menu", "swift menu: type");
  eq(msg.icon, "/repo/assets/tray-icon.png", "swift menu: icon path passed through");
  eq(msg.tooltip, "browser-terminal", "swift menu: tooltip");
  deepEq(msg.items[2], { separator: true }, "swift menu: separator encoding");
  deepEq(msg.items[0], { id: "open", title: "Open in browser", checked: false, enabled: false },
         "swift menu: item encoding");
  ok(!msg.items.some((i) => i.id === "status"), "swift menu: no status line");
  const copy = msg.items.find((i) => i.id === "copy-token");
  eq(copy.enabled, false, "swift menu: disabled without a config");
  // The start/stop enablement is the state signal now that the
  // status line is gone, so pin it on the wire: stopped -> Start
  // enabled, Stop disabled.
  eq(msg.items.find((i) => i.id === "start").enabled, true, "swift menu: start enabled while stopped");
  eq(msg.items.find((i) => i.id === "stop").enabled, false, "swift menu: stop disabled while stopped");

  const line = protocol.encodeLine(msg);
  ok(line.endsWith("\n") && !line.slice(0, -1).includes("\n"), "encodeLine: exactly one trailing newline");
  deepEq(JSON.parse(line), msg, "encodeLine: round-trips as JSON");

  deepEq(protocol.swiftExitMessage(), { type: "exit" }, "swift exit message");

  deepEq(protocol.parseHelperLine('{"type":"ready"}'), { type: "ready" }, "parse: ready");
  deepEq(protocol.parseHelperLine('{"type":"clicked","id":"open"}'), { type: "clicked", id: "open" }, "parse: clicked with id");
  eq(protocol.parseHelperLine('{"type":"clicked"}'), null, "parse: clicked without id -> null");
  eq(protocol.parseHelperLine('{"type":"clicked","id":""}'), null, "parse: clicked with empty id -> null");
  eq(protocol.parseHelperLine('{"type":"something-else"}'), null, "parse: unknown type -> null");
  eq(protocol.parseHelperLine("not json at all"), null, "parse: garbage -> null");
  eq(protocol.parseHelperLine(""), null, "parse: empty line -> null");
}

// --- darwin helper paths ---------------------------------------------------------
{
  eq(protocol.darwinBundledHelperPath("/repo"), "/repo/native/macos/BtTray", "paths: bundled binary");
  eq(protocol.darwinHelperSourcePath("/repo"), "/repo/native/macos/BtTray.swift", "paths: source");
  eq(protocol.darwinCachedHelperPath("/Users/u"), "/Users/u/.cache/browser-terminal/BtTray", "paths: cache");
}

// --- darwinHelperPlan decision table ----------------------------------------------
{
  const base = {
    bundledPath: "/repo/native/macos/BtTray",
    cachePath: "/Users/u/.cache/browser-terminal/BtTray",
    sourcePath: "/repo/native/macos/BtTray.swift",
    bundledExists: false,
    cacheMtimeMs: null,
    sourceMtimeMs: 1000,
    swiftc: "swiftc",
  };

  deepEq(protocol.darwinHelperPlan({ ...base, bundledExists: true }),
         { action: "use", path: base.bundledPath },
         "plan: bundled universal binary wins");

  deepEq(protocol.darwinHelperPlan({ ...base, cacheMtimeMs: 2000 }),
         { action: "use", path: base.cachePath },
         "plan: fresh cache is used");

  deepEq(protocol.darwinHelperPlan({ ...base, cacheMtimeMs: 1000 }),
         { action: "use", path: base.cachePath },
         "plan: cache as new as the source is used");

  const stale = protocol.darwinHelperPlan({ ...base, cacheMtimeMs: 500 });
  eq(stale.action, "build", "plan: stale cache rebuilds from source");
  deepEq(stale.argv, ["swiftc", "-O", "-o", base.cachePath, base.sourcePath], "plan: build argv compiles natively into the cache");
  eq(stale.outPath, base.cachePath, "plan: build output is the cache path");

  eq(protocol.darwinHelperPlan({ ...base }).action, "build", "plan: no cache builds from source");

  deepEq(protocol.darwinHelperPlan({ ...base, cacheMtimeMs: 500, sourceMtimeMs: null }),
         { action: "use", path: base.cachePath },
         "plan: cache without a source is used as-is");

  const noSwift = protocol.darwinHelperPlan({ ...base, swiftc: null });
  eq(noSwift.action, "error", "plan: build needed but no swiftc -> error");
  ok(/swiftc/.test(noSwift.message) && /xcode-select --install/.test(noSwift.message),
     "plan: no-swiftc error names the fix (Xcode Command Line Tools)");

  const nothing = protocol.darwinHelperPlan({ ...base, sourceMtimeMs: null, swiftc: null });
  eq(nothing.action, "error", "plan: no bundled, no cache, no source -> error");
  ok(/not found/.test(nothing.message), "plan: missing-helper error says what was looked for");
}

// --- trayIconFile ------------------------------------------------------------------
{
  eq(protocol.trayIconFile("darwin", false), "tray-icon-macos.png", "icon: darwin base");
  eq(protocol.trayIconFile("darwin", true), "tray-icon-macos-update.png", "icon: darwin badge variant");
  eq(protocol.trayIconFile("win32", false), "tray-icon.ico", "icon: win32 base");
  eq(protocol.trayIconFile("win32", true), "tray-icon-update.ico", "icon: win32 badge variant");
  eq(protocol.trayIconFile("linux", false), "tray-icon.png", "icon: linux base");
  eq(protocol.trayIconFile("linux", true), "tray-icon-update.png", "icon: linux badge variant");
}

console.log(failures === 0 ? "\nALL TRAY-PROTOCOL TESTS PASSED" : "\n" + failures + " TRAY-PROTOCOL TEST(S) FAILED");
process.exit(failures === 0 ? 0 : 1);

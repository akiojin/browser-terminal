// Tray GUI protocol + backend selection for browser-terminal.
//
// Pure functions only (no fs, no child processes), so the wire format
// and every decision can be unit-tested on any host. src/tray.js
// picks a backend with backendForPlatform() and hands it menu
// entries built by menuEntries() from the tray-core menu model:
//
//   darwin        -> src/tray-darwin.js  (native Swift helper,
//                                         native/macos/BtTray.swift)
//   win32 / linux -> src/tray-systray.js (systray2)
//
// The darwin helper speaks JSON lines, in the same spirit as
// systray2's wire format: Node sends menu definitions on the
// helper's stdin and receives click events on its stdout.
//
//   Node -> helper: {"type":"menu", icon, tooltip, items:[...]}
//                   {"type":"exit"}
//   helper -> Node: {"type":"ready"}
//                   {"type":"clicked","id":"open"}
//
// Nothing here ever sees the token: menus carry titles and ids only.

'use strict';

const path = require('path');

// ---------------------------------------------------------------------------
// Backend selection
// ---------------------------------------------------------------------------

function backendForPlatform(platform) {
  return platform === 'darwin' ? 'darwin-swift' : 'systray2';
}

// ---------------------------------------------------------------------------
// Menu entries (canonical form shared by both backends)
// ---------------------------------------------------------------------------

// The established menu layout: the tray-core model items grouped
// with separators between the groups. Backends render these entries
// into their own wire format. No status group: the server state is
// conveyed by Start/Stop enablement (see tray-core menuModel()).
// Menu order, top to bottom: the update offer first (it is what
// the icon badge points at, so the click should land on it),
// then the everyday actions, the server controls, the settings
// toggles, and Quit last (the macOS convention).
const MENU_GROUPS = [
  ['update'],
  ['open', 'copy-token'],
  ['start', 'stop'],
  ['autostart', 'channel'],
  ['quit'],
];

function menuEntries(model) {
  const byId = new Map(model.map((m) => [m.id, m]));
  const entries = [];
  for (const group of MENU_GROUPS) {
    const groupEntries = [];
    for (const id of group) {
      const m = byId.get(id);
      if (!m) continue;
      groupEntries.push({ kind: 'item', id: m.id, title: m.title, checked: !!m.checked, enabled: !!m.enabled });
    }
    // A separator only between two groups that both render items:
    // an absent group (e.g. no update offered) must not leave a
    // stray separator at the top or doubled separators.
    if (groupEntries.length === 0) continue;
    if (entries.length > 0) entries.push({ kind: 'separator' });
    entries.push(...groupEntries);
  }
  return entries;
}

// ---------------------------------------------------------------------------
// Tray icon assets
// ---------------------------------------------------------------------------

// Which committed icon asset a backend should show. When an update
// is available the badge variant (orange disc + "!" on colour icons;
// a solid disc with a knocked-out "!" on the macOS template) is
// used so the update is visible without opening the menu.
function trayIconFile(platform, updateAvailable) {
  if (platform === 'darwin') return updateAvailable ? 'tray-icon-macos-update.png' : 'tray-icon-macos.png';
  if (platform === 'win32') return updateAvailable ? 'tray-icon-update.ico' : 'tray-icon.ico';
  return updateAvailable ? 'tray-icon-update.png' : 'tray-icon.png';
}

// ---------------------------------------------------------------------------
// Darwin helper protocol (JSON lines)
// ---------------------------------------------------------------------------

function swiftMenuMessage(entries, iconPath) {
  return {
    type: 'menu',
    icon: iconPath,
    tooltip: 'browser-terminal',
    items: entries.map((e) =>
      e.kind === 'separator'
        ? { separator: true }
        : { id: e.id, title: e.title, checked: !!e.checked, enabled: !!e.enabled }),
  };
}

function swiftExitMessage() {
  return { type: 'exit' };
}

function encodeLine(obj) {
  return JSON.stringify(obj) + '\n';
}

// Parse one line of helper stdout. Returns {type:'ready'} or
// {type:'clicked', id}; anything else (garbage, unknown types,
// clicks without an id) returns null so the caller can ignore it.
function parseHelperLine(line) {
  let obj;
  try {
    obj = JSON.parse(line);
  } catch (_) {
    return null;
  }
  if (!obj || typeof obj !== 'object') return null;
  if (obj.type === 'ready') return { type: 'ready' };
  if (obj.type === 'clicked' && typeof obj.id === 'string' && obj.id) {
    return { type: 'clicked', id: obj.id };
  }
  return null;
}

// ---------------------------------------------------------------------------
// Darwin helper resolution
// ---------------------------------------------------------------------------

// Where things live. The bundled binary is produced by CI (universal:
// arm64 + x86_64, see .github/workflows/tray-helper-macos.yml) and
// ships inside release distributions next to its source; it is never
// committed to git. The cache lives outside the checkout, like
// systray2's ~/.cache copy.
function darwinBundledHelperPath(repoDir) {
  return path.posix.join(repoDir, 'native', 'macos', 'BtTray');
}

function darwinHelperSourcePath(repoDir) {
  return path.posix.join(repoDir, 'native', 'macos', 'BtTray.swift');
}

function darwinCacheDir(homeDir) {
  return path.posix.join(homeDir, '.cache', 'browser-terminal');
}

function darwinCachedHelperPath(homeDir) {
  return path.posix.join(darwinCacheDir(homeDir), 'BtTray');
}

// Decide how to get a runnable helper, in order:
//   1. the bundled universal binary, when present
//   2. the cached build, when it is at least as new as the source
//   3. build from source with swiftc into the cache (checkout /
//      development fallback)
//   4. otherwise an error naming exactly what is missing
//
// opts: { bundledPath, cachePath, sourcePath, bundledExists,
//         cacheMtimeMs|null, sourceMtimeMs|null, swiftc|null }
// Returns {action:'use', path} | {action:'build', argv, outPath} |
// {action:'error', message}.
function darwinHelperPlan(opts) {
  if (opts.bundledExists) return { action: 'use', path: opts.bundledPath };
  if (opts.cacheMtimeMs != null &&
      (opts.sourceMtimeMs == null || opts.cacheMtimeMs >= opts.sourceMtimeMs)) {
    return { action: 'use', path: opts.cachePath };
  }
  if (opts.sourceMtimeMs == null) {
    return {
      action: 'error',
      message:
        `macOS tray helper not found: no bundled binary at ${opts.bundledPath} ` +
        `and no source at ${opts.sourcePath}. Use a release build that bundles ` +
        'the universal BtTray helper, or run from a full checkout.',
    };
  }
  if (!opts.swiftc) {
    return {
      action: 'error',
      message:
        'macOS tray helper is not built and swiftc was not found. Install the ' +
        'Xcode Command Line Tools (`xcode-select --install`), or use a release ' +
        'build that bundles the universal BtTray helper. ' +
        'The headless commands (status / open / start / stop / autostart) work without the tray.',
    };
  }
  return {
    action: 'build',
    argv: [opts.swiftc, '-O', '-o', opts.cachePath, opts.sourcePath],
    outPath: opts.cachePath,
  };
}

module.exports = {
  backendForPlatform,
  MENU_GROUPS,
  menuEntries,
  swiftMenuMessage,
  trayIconFile,
  swiftExitMessage,
  encodeLine,
  parseHelperLine,
  darwinBundledHelperPath,
  darwinHelperSourcePath,
  darwinCacheDir,
  darwinCachedHelperPath,
  darwinHelperPlan,
};

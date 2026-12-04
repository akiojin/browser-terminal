// Update check / apply core for browser-terminal.
//
// The pure decisions (version comparison, release parsing, settings,
// scheduling, the swap file set) live here so they can be unit-tested
// without a network, a GUI, or a real install. src/tray.js executes:
// it fetches the latest GitHub Release, downloads the code bundle,
// swaps the files, restarts the server, and rolls everything back if
// the new server does not come up on the new version.
//
// Update model (owner's call, 2026-11-30 / Issue #4):
// - Versions live in package.json; releases are GitHub Releases with
//   a tag "v<version>" and one code-bundle asset
//   "browser-terminal-v<version>.tar.gz".
// - The tray only *detects* and *offers*. Applying is always an
//   explicit user action (tray menu item or `tray.js update apply`);
//   nothing downloads or restarts on its own.
// - Automatic checks can be turned off with `update_check = false`
//   in config.toml; the interval is `update_interval_hours`
//   (default 1). A manual check always runs.

'use strict';

const crypto = require('crypto');
const fs = require('fs');
const http = require('http');
const https = require('https');
const path = require('path');
const { parse: parseToml } = require('smol-toml');

const GITHUB_REPO = 'akiojin/browser-terminal';
const LATEST_RELEASE_URL = `https://api.github.com/repos/${GITHUB_REPO}/releases/latest`;
const RELEASES_LIST_URL = `https://api.github.com/repos/${GITHUB_REPO}/releases?per_page=30`;
const DEFAULT_INTERVAL_HOURS = 1;
const MIN_INTERVAL_HOURS = 1;

// Files/dirs an update replaces. Everything else in the install dir
// (node_modules unless dependencies changed, .git, user files) is
// left untouched. The bundle must contain at least src/server.js,
// src/tray.js and package.json to be considered installable.
const SWAP_ENTRIES = [
  'src',
  'assets',
  'native',
  'scripts',
  'docs',
  'package.json',
  'package-lock.json',
  'README.md',
  'LICENSE',
];
const STAGING_DIR_NAME = '.update-staging';
const BACKUP_DIR_NAME = '.update-backup';
const STATE_FILE_NAME = 'update-state.json';

// ---------------------------------------------------------------------------
// Versions
// ---------------------------------------------------------------------------

// "v1.2.3" / "1.2.3" -> [1, 2, 3]; anything else -> null. A missing
// component counts as 0 ("1.2" -> [1, 2, 0]); pre-release suffixes are
// stripped ("1.2.3-beta" -> [1, 2, 3]) — bt releases are plain.
function parseVersion(value) {
  if (typeof value !== 'string') return null;
  const m = value.trim().replace(/^v/i, '').split('-')[0].match(/^(\d+)(?:\.(\d+))?(?:\.(\d+))?$/);
  if (!m) return null;
  return [Number(m[1]), Number(m[2] || 0), Number(m[3] || 0)];
}

// The RC number of a version string: N for "X.Y.Z-rc.N", 0 for any
// other prerelease suffix, null for a final release (or unparseable
// input). bt only publishes rc.N prereleases.
function rcNumber(value) {
  if (typeof value !== 'string') return null;
  const m = value.trim().replace(/^v/i, '').match(/^\d+(?:\.\d+){0,2}-(.+)$/);
  if (!m) return null;
  const rc = m[1].match(/^rc\.(\d+)$/);
  return rc ? Number(rc[1]) : 0;
}

// -1 / 0 / 1, or null when either side is unparseable. Numeric parts
// decide first; on a tie, a final release beats its RCs and RCs order
// by N ("0.3.8-rc.2" > "0.3.8-rc.1", "0.3.8" > "0.3.8-rc.9").
function compareVersions(a, b) {
  const pa = parseVersion(a);
  const pb = parseVersion(b);
  if (!pa || !pb) return null;
  for (let i = 0; i < 3; i++) {
    if (pa[i] !== pb[i]) return pa[i] < pb[i] ? -1 : 1;
  }
  const ra = rcNumber(a);
  const rb = rcNumber(b);
  if (ra === null && rb === null) return 0;
  if (ra === null) return 1; // a is final, b is an RC
  if (rb === null) return -1;
  if (ra !== rb) return ra < rb ? -1 : 1;
  return 0;
}

function isNewerVersion(latest, current, channel) {
  const c = compareVersions(latest, current);
  if (c !== null && c > 0) return true;
  // RC-channel catch-up (Issue #45): on the rc channel, a same-base
  // RC still counts as newer than a plain-final current version.
  return channel === 'rc' && isSameBaseRcCatchUp(current, latest);
}

// Issue #45: a git-tag checkout's package.json carries the BASE
// version ("0.4.0" for the v0.4.0-rc.7 tag — the -rc.N suffix is
// stamped only into release bundles), and plain semver orders
// 0.4.0-rc.9 BELOW 0.4.0, so an RC-channel install on a base checkout
// could never update within the same base version. The user opted
// into RCs, and a base checkout is effectively pre-RC for that cycle,
// so on the rc channel a prerelease candidate of the SAME base as a
// plain-final current version counts as an update. Everything else
// keeps plain semver: a different base, a current version that is
// itself an RC (downgrade protection), and the stable channel are
// all unaffected.
function isSameBaseRcCatchUp(currentVersion, candidateVersion) {
  if (rcNumber(currentVersion) !== null) return false; // current is a prerelease itself
  if (rcNumber(candidateVersion) === null) return false; // candidate is a final release
  const cur = parseVersion(currentVersion);
  const cand = parseVersion(candidateVersion);
  if (!cur || !cand) return false;
  return cur[0] === cand[0] && cur[1] === cand[1] && cur[2] === cand[2];
}

// ---------------------------------------------------------------------------
// GitHub Release parsing
// ---------------------------------------------------------------------------

function codeBundleAssetName(version) {
  return `browser-terminal-v${version}.tar.gz`;
}

// Normalize a GitHub "latest release" API object into
// { tagName, version, codeAsset: { name, url, size, digest } | null }.
// Returns null for anything that is not a usable release object.
// `digest` is the hex part of the asset's "sha256:<hex>" digest, or
// null when the API did not provide one.
function releaseInfo(release) {
  if (!release || typeof release !== 'object') return null;
  const tagName = typeof release.tag_name === 'string' ? release.tag_name : '';
  const versionParts = parseVersion(tagName);
  if (!versionParts) return null;
  const rc = rcNumber(tagName);
  const version = versionParts.join('.') + (rc !== null ? `-rc.${rc}` : '');
  const assets = Array.isArray(release.assets) ? release.assets : [];
  const asset = assets.find((a) => a && a.name === codeBundleAssetName(version));
  let codeAsset = null;
  if (asset && typeof asset.browser_download_url === 'string') {
    let digest = null;
    if (typeof asset.digest === 'string') {
      const dm = asset.digest.match(/^sha256:([0-9a-f]{64})$/i);
      if (dm) digest = dm[1].toLowerCase();
    }
    codeAsset = {
      name: asset.name,
      url: asset.browser_download_url,
      size: Number(asset.size) || 0,
      digest,
    };
  }
  return { tagName, version, prerelease: rc !== null || release.prerelease === true, codeAsset };
}

// 'update' (a newer, installable release exists) | 'current' (no
// newer release) | 'no-asset' (newer release without a code bundle) |
// 'unknown' (unparseable input). `channel` is the install's update
// channel ('rc' | 'stable'); it only matters for the Issue #45
// same-base RC catch-up, which never fires on the stable channel.
function updateAvailability(currentVersion, info, channel) {
  if (!info) return 'unknown';
  const cmp = compareVersions(info.version, currentVersion);
  if (cmp === null) return 'unknown';
  if (cmp <= 0 && !(channel === 'rc' && isSameBaseRcCatchUp(currentVersion, info.version))) {
    return 'current';
  }
  return info.codeAsset ? 'update' : 'no-asset';
}

// ---------------------------------------------------------------------------
// Settings (from config.toml) and check scheduling
// ---------------------------------------------------------------------------

// Update settings from a parsed config.toml object. Unknown / invalid
// values fall back to the defaults; this never throws, because a
// broken update setting must not break the tray.
function updateSettings(raw) {
  const r = raw && typeof raw === 'object' ? raw : {};
  let hours = Number(r.update_interval_hours);
  if (!Number.isFinite(hours) || hours <= 0) hours = DEFAULT_INTERVAL_HOURS;
  if (hours < MIN_INTERVAL_HOURS) hours = MIN_INTERVAL_HOURS;
  return {
    enabled: r.update_check !== false,
    intervalMs: Math.round(hours * 60 * 60 * 1000),
    // 'stable' (default): only full releases are offered. 'rc': the
    // newest release overall, RCs included, is offered.
    channel: r.update_channel === 'rc' ? 'rc' : 'stable',
  };
}

// Persist the update channel in config.toml, rewriting only the
// update_channel line: an existing line is replaced in place, a
// missing one is appended, a missing file is created with just the
// line. Every other line (comments included) is preserved byte for
// byte — the tray's channel toggle must never mangle a hand-edited
// config. Returns the normalized channel ('rc' | 'stable').
function setUpdateChannel(configPath, channel, fsImpl) {
  const f = fsImpl || fs;
  const next = channel === 'rc' ? 'rc' : 'stable';
  let text = '';
  try { text = f.readFileSync(configPath, 'utf8'); } catch (_) { /* created below */ }
  const line = `update_channel = "${next}"`;
  if (/^\s*update_channel\s*=.*$/m.test(text)) {
    text = text.replace(/^\s*update_channel\s*=.*$/m, line);
  } else {
    if (text && !text.endsWith('\n')) text += '\n';
    text += line + '\n';
  }
  ensureParentDir(f, configPath);
  f.writeFileSync(configPath, text);
  return next;
}

// Read update settings from a config.toml file. A missing or
// unparseable file yields the defaults (checks on, 1h).
function loadUpdateSettings(configPath, fsImpl) {
  const f = fsImpl || fs;
  try {
    if (!f.existsSync(configPath)) return updateSettings(null);
    return updateSettings(parseToml(f.readFileSync(configPath, 'utf8')));
  } catch (_) {
    return updateSettings(null);
  }
}

function shouldCheck(nowMs, lastCheckMs, settings) {
  if (!settings || !settings.enabled) return false;
  if (!lastCheckMs) return true;
  return nowMs - lastCheckMs >= settings.intervalMs;
}

// ---------------------------------------------------------------------------
// Persisted check state (next to config.toml)
// ---------------------------------------------------------------------------

function updateStatePath(configPath) {
  return path.join(path.dirname(configPath), STATE_FILE_NAME);
}

// Validate persisted state JSON. Anything unexpected -> the empty
// state { lastCheckMs: 0, latestVersion: null }.
function parseUpdateState(text) {
  const empty = { lastCheckMs: 0, latestVersion: null };
  let obj;
  try {
    obj = JSON.parse(text);
  } catch (_) {
    return empty;
  }
  if (!obj || typeof obj !== 'object') return empty;
  const lastCheckMs = Number(obj.lastCheckMs) || 0;
  const latestVersion =
    typeof obj.latestVersion === 'string' && parseVersion(obj.latestVersion) ? obj.latestVersion : null;
  return { lastCheckMs, latestVersion };
}

// --- Apply result record ---------------------------------------------------
// The apply runs detached (Issue #14) and its terminal may be gone by
// the time it finishes, so the outcome is persisted next to the config
// and surfaced by `tray.js status` / `tray.js update`.

function updateResultPath(configPath) {
  return path.join(path.dirname(configPath), 'update-result.json');
}

function updateLogPath(configPath) {
  return path.join(path.dirname(configPath), 'update.log');
}

function parseUpdateResult(text) {
  let obj;
  try {
    obj = JSON.parse(text);
  } catch (_) {
    return null;
  }
  if (!obj || typeof obj !== 'object') return null;
  if (typeof obj.at !== 'string' || typeof obj.outcome !== 'string') return null;
  const out = {
    at: obj.at,
    fromVersion: typeof obj.fromVersion === 'string' ? obj.fromVersion : null,
    toVersion: typeof obj.toVersion === 'string' ? obj.toVersion : null,
    outcome: obj.outcome,
  };
  // Issue #48: in-progress records carry the phase the worker had
  // reached and a heartbeat timestamp. Older records (written
  // before phase records existed) parse to exactly the old shape.
  if (typeof obj.phase === 'string') out.phase = obj.phase;
  if (typeof obj.heartbeatAt === 'string') out.heartbeatAt = obj.heartbeatAt;
  // Issue #68: whether the server was kept up after the swap is
  // recorded separately from the update outcome ('confirmed' |
  // 'recovered' | 'unconfirmed' | 'not-needed'). Older records
  // have no such field and keep their shape.
  if (typeof obj.restart === 'string') out.restart = obj.restart;
  out.message = typeof obj.message === 'string' ? obj.message : null;
  return out;
}

function readUpdateResult(configPath, fsImpl) {
  const f = fsImpl || fs;
  try {
    return parseUpdateResult(f.readFileSync(updateResultPath(configPath), 'utf8'));
  } catch (_) {
    return null;
  }
}

function writeUpdateResult(configPath, result, fsImpl) {
  const f = fsImpl || fs;
  ensureParentDir(f, updateResultPath(configPath));
  f.writeFileSync(updateResultPath(configPath), JSON.stringify(result, null, 2) + '\n');
}

// An in-progress apply whose heartbeat is older than this is
// reported as stalled: the phases are minutes at worst (a bundle
// download, an npm install), so ten silent minutes mean the
// worker is gone, not busy (Issue #48).
const APPLY_STALE_MS = 10 * 60 * 1000;

// Has this in-progress apply stopped reporting progress? The
// worker rewrites update-result.json at every phase boundary
// (heartbeatAt); the start time stands in for records written
// before heartbeats existed. Terminal outcomes are never stalled.
function applyStalled(result, nowMs, staleMs) {
  if (!result || result.outcome !== 'in-progress') return false;
  if (!Number.isFinite(nowMs)) return false;
  const beat = Date.parse(result.heartbeatAt || result.at);
  if (!Number.isFinite(beat)) return false;
  return nowMs - beat > (Number.isFinite(staleMs) ? staleMs : APPLY_STALE_MS);
}

function formatUpdateResult(result, nowMs) {
  if (!result) return null;
  const when = result.at.replace('T', ' ').replace(/\.\d+Z$/, ' UTC').replace(/Z$/, ' UTC');
  if (result.outcome === 'updated') {
    // Issue #68: the update can succeed while the server could not
    // be kept up afterwards. That is still "succeeded" — the new
    // version is installed — but never a bare success: the record's
    // message ("restart could not be confirmed: ...") rides along.
    const note = result.message ? ` — ${result.message}` : '';
    return `last update: v${result.fromVersion} -> v${result.toVersion} succeeded${note} (${when})`;
  }
  if (result.outcome === 'in-progress') {
    const phase = typeof result.phase === 'string' && result.phase ? ` in phase '${result.phase}'` : '';
    const target = result.toVersion ? ` to v${result.toVersion}` : '';
    if (applyStalled(result, nowMs)) {
      return `last update: stalled${phase}${target} — no progress recorded for over ${Math.round(APPLY_STALE_MS / 60000)} minutes; ` +
        `the apply worker appears to have exited (started ${when}). Check update.log, then retry the update`;
    }
    return `update in progress${phase}${target} (started ${when})`;
  }
  const detail = result.message ? `: ${result.message}` : '';
  return `last update: ${result.outcome}${detail} (${when})`;
}

// Has a detached apply that started at startedAtMs reached its
// recorded outcome? The worker persists update-result.json when it
// finishes (success OR failure); the tray watches for a result at
// or after the apply it launched so a failure that happens before
// the app is stopped still clears the menu's "Updating..." state
// (Issue #32). A small skew tolerates clock granularity between
// the launcher and the worker.
function applyOutcomeRecorded(result, startedAtMs) {
  if (!result || typeof result.at !== 'string') return false;
  // Issue #48: in-progress phase records share the file with the
  // terminal record; they are progress, not an outcome, and must
  // not clear the tray's "Updating..." state.
  if (result.outcome !== 'updated' && result.outcome !== 'failed') return false;
  const at = Date.parse(result.at);
  if (!Number.isFinite(at) || !Number.isFinite(startedAtMs)) return false;
  return at >= startedAtMs - 5000;
}

function readUpdateState(configPath, fsImpl) {
  const f = fsImpl || fs;
  try {
    return parseUpdateState(f.readFileSync(updateStatePath(configPath), 'utf8'));
  } catch (_) {
    return { lastCheckMs: 0, latestVersion: null };
  }
}

function ensureParentDir(f, filePath) {
  // A fresh install may not have a config directory yet (found by the
  // Issue #14 smoke test: checkLatest crashed writing state before
  // the config was ever created).
  if (typeof f.mkdirSync === 'function') f.mkdirSync(path.dirname(filePath), { recursive: true });
}

function writeUpdateState(configPath, state, fsImpl) {
  const f = fsImpl || fs;
  ensureParentDir(f, updateStatePath(configPath));
  f.writeFileSync(updateStatePath(configPath), JSON.stringify(state, null, 2) + '\n');
}

// ---------------------------------------------------------------------------
// Apply planning
// ---------------------------------------------------------------------------

function stagingDir(repoDir) {
  return path.join(repoDir, STAGING_DIR_NAME);
}

function backupDir(repoDir) {
  return path.join(repoDir, BACKUP_DIR_NAME);
}

// fs.rmSync(path, { recursive: true }) crashes the whole process
// (exit 0xC0000409, no exception to catch) on at least one real
// Windows install (Issue #48) — even for a path that does not exist.
// The update worker died on its very first staging cleanup, leaving
// an in-progress record and no trace. So trees are removed by hand:
// lstat, then unlink/rmdir entry by entry. The recursive form of
// rmSync is never used on the update path.
function removeTreeSync(target) {
  let stat;
  try { stat = fs.lstatSync(target); } catch (_) { return; }
  if (!stat.isDirectory()) { removeFileSync(target); return; }
  for (const entry of fs.readdirSync(target)) {
    removeTreeSync(path.join(target, entry));
  }
  fs.rmdirSync(target);
}

function removeFileSync(target) {
  try { fs.unlinkSync(target); } catch (_) { /* already gone */ }
}

// Which entries to swap for this bundle: the standard set that the
// bundle actually contains, plus node_modules when dependencies were
// reinstalled in staging (includeNodeModules).
function swapEntries(presentEntries, includeNodeModules) {
  const present = new Set(presentEntries);
  const entries = SWAP_ENTRIES.filter((e) => present.has(e));
  if (includeNodeModules && present.has('node_modules')) entries.push('node_modules');
  return entries;
}

// A downloaded bundle is installable when its package.json parses and
// its version is exactly the target version.
function bundleVersion(packageJsonText) {
  try {
    const pkg = JSON.parse(packageJsonText);
    if (pkg && typeof pkg.version === 'string' && parseVersion(pkg.version)) return pkg.version;
  } catch (_) {
    /* fall through */
  }
  return null;
}

function verifyDigest(sha256Hex, digest) {
  if (!digest) return true; // nothing to verify against
  return typeof sha256Hex === 'string' && sha256Hex.toLowerCase() === digest.toLowerCase();
}

// ---------------------------------------------------------------------------
// HTTP helpers (request impl injectable for tests)
// ---------------------------------------------------------------------------

function defaultRequest(url) {
  return url.startsWith('https:') ? https.request : http.request;
}

// GET a URL, following redirects (max 5). Calls back with
// { status, headers, body: Buffer }. opts.request overrides the
// request implementation (tests pass http.request with a local URL).
function getUrl(url, opts, cb) {
  const o = opts || {};
  const request = o.request || defaultRequest(url);
  const redirects = o.redirects || 0;
  let req;
  try {
    req = request(
      url,
      { method: 'GET', timeout: o.timeoutMs || 15000, headers: o.headers || {} },
      (res) => {
        const status = res.statusCode || 0;
        if (status >= 300 && status < 400 && res.headers.location) {
          res.resume();
          if (redirects >= 5) return cb(new Error(`too many redirects for ${url}`));
          const next = new URL(res.headers.location, url).toString();
          return getUrl(next, { ...o, redirects: redirects + 1, request: o.request || defaultRequest(next) }, cb);
        }
        const chunks = [];
        let settled = false;
        const done = (e, v) => { if (!settled) { settled = true; cb(e, v); } };
        res.on('data', (c) => chunks.push(c));
        res.on('end', () => done(null, { status, headers: res.headers, body: Buffer.concat(chunks) }));
        res.on('error', done);
        // Issue #48: same mid-body hazard as downloadToFile — a
        // response that closes without 'end' must settle the
        // callback, not leave the caller pending forever.
        res.on('aborted', () => done(new Error(`response aborted for ${url}`)));
        res.on('close', () => done(new Error(`response closed before completion for ${url}`)));
      },
    );
  } catch (e) {
    return cb(e);
  }
  req.on('timeout', () => req.destroy(new Error(`timeout fetching ${url}`)));
  req.on('error', cb);
  req.end();
}

function getJson(url, opts) {
  return new Promise((resolve, reject) => {
    getUrl(
      url,
      { ...(opts || {}), headers: { 'User-Agent': 'browser-terminal-update-check', Accept: 'application/vnd.github+json' } },
      (err, res) => {
        if (err) return reject(err);
        if (res.status !== 200) return reject(new Error(`GET ${url} -> HTTP ${res.status}`));
        try {
          resolve(JSON.parse(res.body.toString('utf8')));
        } catch (e) {
          reject(new Error(`invalid JSON from ${url}: ${e.message}`));
        }
      },
    );
  });
}

// Fetch and normalize the latest release. Resolves to releaseInfo()
// output, or null when the repository has no published release yet
// (the API 404s /releases/latest in that case — a normal state, not
// an error). Rejects on other network / HTTP / JSON errors.
async function fetchLatestRelease(opts) {
  const o = opts || {};
  let json;
  try {
    json = await getJson(o.channel === 'rc' ? (o.listUrl || RELEASES_LIST_URL) : (o.url || LATEST_RELEASE_URL), o);
  } catch (e) {
    if (/HTTP 404/.test(e.message)) return null;
    throw e;
  }
  if (o.channel !== 'rc') return releaseInfo(json);
  // RC channel: the list endpoint returns releases newest-first, but
  // pick by version comparison so ordering quirks and a final release
  // interleaved with RCs both resolve to the true newest. Drafts are
  // never offered.
  if (!Array.isArray(json)) return null;
  let best = null;
  for (const rel of json) {
    if (!rel || rel.draft) continue;
    const info = releaseInfo(rel);
    if (!info) continue;
    if (!best || compareVersions(info.version, best.version) > 0) best = info;
  }
  return best;
}

// Stream a URL to a file, returning { bytes, sha256 }. Follows
// redirects like getUrl. Used for the code bundle download.
//
// Issue #48: a response that dies mid-body does not reliably emit
// 'error' — on the win32 worker it emitted nothing at all, the
// promise never settled, and once the dead socket's handles were
// gone the event loop drained and the process exited silently
// with no result recorded. 'aborted' and a premature 'close' now
// reject explicitly, and the partial file is removed so a later
// step can never mistake it for a complete download.
function downloadToFile(url, destPath, opts) {
  const o = opts || {};
  return new Promise((resolve, reject) => {
    const request = o.request || defaultRequest(url);
    const redirects = o.redirects || 0;
    let req;
    try {
      req = request(url, { method: 'GET', timeout: o.timeoutMs || 60000 }, (res) => {
        const status = res.statusCode || 0;
        if (status >= 300 && status < 400 && res.headers.location) {
          res.resume();
          if (redirects >= 5) return reject(new Error(`too many redirects for ${url}`));
          const next = new URL(res.headers.location, url).toString();
          return resolve(
            downloadToFile(next, destPath, { ...o, redirects: redirects + 1, request: o.request || defaultRequest(next) }),
          );
        }
        if (status !== 200) {
          res.resume();
          return reject(new Error(`GET ${url} -> HTTP ${status}`));
        }
        const hash = crypto.createHash('sha256');
        let bytes = 0;
        let settled = false;
        let resEnded = false;
        const out = fs.createWriteStream(destPath);
        const fail = (e) => {
          if (settled) return;
          settled = true;
          try { out.destroy(); } catch (_) { /* already gone */ }
          try { removeFileSync(destPath); } catch (_) { /* best effort */ }
          reject(e);
        };
        res.on('data', (c) => {
          bytes += c.length;
          hash.update(c);
        });
        res.on('end', () => { resEnded = true; });
        res.pipe(out);
        out.on('finish', () => {
          if (settled) return;
          settled = true;
          resolve({ bytes, sha256: hash.digest('hex') });
        });
        out.on('error', fail);
        res.on('error', fail);
        res.on('aborted', () => fail(new Error(`download aborted for ${url} (connection closed mid-body)`)));
        res.on('close', () => {
          // 'close' also follows a normal 'end' — and can precede
          // the write stream's 'finish' — so only a close with no
          // 'end' seen is a failure.
          if (!resEnded) fail(new Error(`download closed before completion for ${url}`));
        });
      });
    } catch (e) {
      return reject(e);
    }
    req.on('timeout', () => req.destroy(new Error(`timeout downloading ${url}`)));
    req.on('error', reject);
    req.end();
  });
}

// The running server's version, from GET /version (token-authorized,
// like /sessions). Resolves to the version string, or null when the
// server is unreachable / unauthorized / an older build without the
// endpoint. Never rejects.
function fetchServerVersion(opts) {
  return fetchServerIdentity(opts).then((id) => (id ? id.version : null));
}

// Who is answering on the port: { version, pid } from GET /version,
// or null when nothing usable answers (same conditions as
// fetchServerVersion). pid is null for a build older than Issue #68
// that does not report it. Never rejects.
function fetchServerIdentity(opts) {
  const host = opts.host && opts.host !== '0.0.0.0' ? opts.host : '127.0.0.1';
  const request = (opts.httpImpl || http).request;
  return new Promise((resolve) => {
    let done = false;
    const finish = (v) => {
      if (!done) {
        done = true;
        resolve(v);
      }
    };
    let req;
    try {
      req = request(
        {
          host,
          port: opts.port,
          path: `/version?token=${encodeURIComponent(opts.token || '')}`,
          method: 'GET',
          timeout: opts.timeoutMs || 1500,
        },
        (res) => {
          const chunks = [];
          res.on('data', (c) => chunks.push(c));
          res.on('end', () => {
            if (res.statusCode !== 200) return finish(null);
            try {
              const obj = JSON.parse(Buffer.concat(chunks).toString('utf8'));
              if (!obj || typeof obj.version !== 'string') return finish(null);
              finish({ version: obj.version, pid: Number.isInteger(obj.pid) && obj.pid > 0 ? obj.pid : null });
            } catch (_) {
              finish(null);
            }
          });
          res.on('error', () => finish(null));
        },
      );
    } catch (_) {
      finish(null);
      return;
    }
    req.on('timeout', () => {
      req.destroy();
      finish(null);
    });
    req.on('error', () => finish(null));
    req.end();
  });
}

// ---------------------------------------------------------------------------
// Restart persistence (Issue #68)
// ---------------------------------------------------------------------------
//
// The first fully successful win32 self-update (rc.21 -> rc.22)
// confirmed the new version on ONE /version answer, recorded
// "updated", and seconds later nothing was serving — for 37 minutes.
// One answer proves the new code can start, not that it stays up.
// So after the swap is confirmed, the worker settles the restart:
//
//   - a restart counts as confirmed only when the SAME PID answers
//     the target version on two checks spaced ~10s apart;
//   - a restart that did not persist is retried ONCE, through the
//     OS autostart unit when one is registered (the route that
//     brings the app up at login, outside the worker's own spawn);
//   - when nothing can be kept up, the update is still recorded as
//     applied — it is — with a separate "restart could not be
//     confirmed" message that status surfaces.
//
// Every check logs the answering PID, so "answered once, then
// vanished" shows which process answered and when it stopped.
//
// Scope (agreed on the issue): this settles and RECORDS the
// restart; it is not a supervisor. A server that dies after the
// second check, or one that cannot be kept up at all, stays down
// until the next start — instant restart after an abnormal exit
// belongs to a process supervisor, not to the self-update.

const RESTART_PERSIST_DELAY_MS = 10000;

// The spacing of the two persistence checks. BT_RESTART_PERSIST_MS
// overrides it (the e2e tests shorten it; the default is the
// acceptance bar). Anything unparseable or negative is ignored.
function restartPersistDelayMs(env) {
  const raw = env ? env.BT_RESTART_PERSIST_MS : undefined;
  if (raw === undefined || raw === null || String(raw).trim() === '') return RESTART_PERSIST_DELAY_MS;
  const n = Number(raw);
  if (!Number.isFinite(n) || n < 0) return RESTART_PERSIST_DELAY_MS;
  return Math.round(n);
}

// A /version identity as log text.
function describeIdentity(id) {
  if (!id) return 'no answer';
  return `v${id.version}, pid ${id.pid === null || id.pid === undefined ? 'unknown' : id.pid}`;
}

// Is the server still there? Two checks, opts.delayMs apart
// (default 10s); confirmed only when both answer opts.version from
// the same known PID.
//
// opts: { version, delayMs?, label?, waitMs?, intervalMs? } —
//   waitMs lets the FIRST check poll (every intervalMs, default
//   500) for the target version to come up; used after a retry
//   start. Without it the first check is a single request.
// deps: { identify() -> Promise<{version, pid}|null>, sleep(ms), log(line) }
// Resolves { confirmed, pid, first, second, reason }; never rejects
// on a failed check (reason says why it is not confirmed).
async function confirmRestartPersisted(opts, deps) {
  const version = opts.version;
  const delayMs = opts.delayMs !== undefined ? opts.delayMs : RESTART_PERSIST_DELAY_MS;
  const intervalMs = opts.intervalMs !== undefined ? opts.intervalMs : 500;
  const tag = opts.label ? `restart: ${opts.label}` : 'restart:';
  const log = deps.log || (() => {});
  const notConfirmed = (first, second, reason) => {
    log(`${tag} NOT confirmed: ${reason}`);
    return { confirmed: false, pid: null, first, second, reason };
  };

  let first = await deps.identify();
  let waited = 0;
  while ((!first || first.version !== version) && waited < (opts.waitMs || 0)) {
    await deps.sleep(intervalMs);
    waited += intervalMs;
    first = await deps.identify();
  }
  log(`${tag} check 1/2: ${describeIdentity(first)}`);
  if (!first) return notConfirmed(first, null, 'the server did not answer');
  if (first.version !== version) {
    return notConfirmed(first, null, `the server answered as v${first.version}, not v${version}`);
  }
  if (first.pid === null) {
    return notConfirmed(first, null, 'the server did not report its PID, so the same process cannot be verified');
  }

  await deps.sleep(delayMs);
  const second = await deps.identify();
  log(`${tag} check 2/2 (after ${delayMs / 1000}s): ${describeIdentity(second)}`);
  if (!second) {
    return notConfirmed(first, second, `the server (pid ${first.pid}) answered once and then stopped answering`);
  }
  if (second.version !== version) {
    return notConfirmed(first, second, `the server answered as v${second.version}, not v${version}, on the second check`);
  }
  if (second.pid !== first.pid) {
    return notConfirmed(first, second,
      `the answering process changed between the checks (pid ${first.pid} -> pid ${second.pid === null ? 'unknown' : second.pid})`);
  }
  log(`${tag} confirmed: pid ${first.pid} answered v${version} on both checks`);
  return { confirmed: true, pid: first.pid, first, second, reason: null };
}

// Settle the restart of a confirmed apply: persistence check, one
// retry, and the state to record.
//
// opts: { version, delayMs?, retryWaitMs?, intervalMs? }
// deps: { identify, sleep, log, retryStart() -> Promise<string> }
//   retryStart starts the app through the autostart launcher route
//   and resolves to a short result text; it may reject.
// Resolves { state, pid, message }:
//   'confirmed'   the first start persisted
//   'recovered'   it did not, the retry did
//   'unconfirmed' nothing could be kept up; message (always starting
//                 "restart could not be confirmed") goes into the
//                 result record
async function settleRestart(opts, deps) {
  const log = deps.log || (() => {});
  const base = { version: opts.version, delayMs: opts.delayMs, intervalMs: opts.intervalMs };
  const first = await confirmRestartPersisted({ ...base, label: 'first start' }, deps);
  if (first.confirmed) return { state: 'confirmed', pid: first.pid, message: null };

  log(`restart: the server did not persist after the first start (${first.reason}); ` +
    'retrying the start once via the autostart launcher route');
  try {
    log(`restart: retry start result: ${await deps.retryStart()}`);
  } catch (e) {
    log(`restart: retry start failed: ${e && e.message ? e.message : e}`);
  }
  const retry = await confirmRestartPersisted({
    ...base,
    label: 'retry',
    waitMs: opts.retryWaitMs !== undefined ? opts.retryWaitMs : 10000,
  }, deps);
  if (retry.confirmed) {
    log(`restart: recovered by the retry; pid ${retry.pid} is serving v${opts.version}`);
    return { state: 'recovered', pid: retry.pid, message: null };
  }
  const message = `restart could not be confirmed: after one retry, ${retry.reason} ` +
    `(first start: ${first.reason}) — the new version is installed; start browser-terminal manually (details: update.log)`;
  log(`restart: could not be confirmed after one retry; the update itself stays applied (v${opts.version} is installed)`);
  return { state: 'unconfirmed', pid: null, message };
}

// How many sessions with a live process does the running server
// hold? Reads the UI-facing /sessions with the config token (the
// same auth as /version). Resolves null when the count cannot be
// established (unreachable, 401, malformed body) — callers treat
// unknown as "do not stop the server" (the update guard).
function fetchActiveSessionCount(opts) {
  const host = opts.host && opts.host !== '0.0.0.0' ? opts.host : '127.0.0.1';
  const request = (opts.httpImpl || http).request;
  return new Promise((resolve) => {
    let done = false;
    const finish = (v) => {
      if (!done) {
        done = true;
        resolve(v);
      }
    };
    let req;
    try {
      req = request(
        {
          host,
          port: opts.port,
          path: `/sessions?token=${encodeURIComponent(opts.token || '')}`,
          method: 'GET',
          timeout: opts.timeoutMs || 1500,
        },
        (res) => {
          const chunks = [];
          res.on('data', (c) => chunks.push(c));
          res.on('end', () => {
            if (res.statusCode !== 200) return finish(null);
            try {
              const arr = JSON.parse(Buffer.concat(chunks).toString('utf8'));
              if (!Array.isArray(arr)) return finish(null);
              finish(arr.filter((s) => s && s.alive === true).length);
            } catch (_) {
              finish(null);
            }
          });
          res.on('error', () => finish(null));
        },
      );
    } catch (_) {
      finish(null);
      return;
    }
    req.on('timeout', () => {
      req.destroy();
      finish(null);
    });
    req.on('error', () => finish(null));
    req.end();
  });
}

module.exports = {
  GITHUB_REPO,
  LATEST_RELEASE_URL,
  DEFAULT_INTERVAL_HOURS,
  SWAP_ENTRIES,
  STAGING_DIR_NAME,
  BACKUP_DIR_NAME,
  parseVersion,
  compareVersions,
  isNewerVersion,
  codeBundleAssetName,
  releaseInfo,
  updateAvailability,
  updateSettings,
  setUpdateChannel,
  loadUpdateSettings,
  shouldCheck,
  updateStatePath,
  updateResultPath,
  updateLogPath,
  parseUpdateResult,
  readUpdateResult,
  applyOutcomeRecorded,
  applyStalled,
  APPLY_STALE_MS,
  writeUpdateResult,
  formatUpdateResult,
  parseUpdateState,
  readUpdateState,
  writeUpdateState,
  stagingDir,
  backupDir,
  removeTreeSync,
  removeFileSync,
  swapEntries,
  bundleVersion,
  verifyDigest,
  fetchLatestRelease,
  rcNumber,
  downloadToFile,
  fetchServerVersion,
  fetchServerIdentity,
  fetchActiveSessionCount,
  RESTART_PERSIST_DELAY_MS,
  restartPersistDelayMs,
  describeIdentity,
  confirmRestartPersisted,
  settleRestart,
};

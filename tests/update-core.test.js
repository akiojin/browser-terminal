// Tests for src/update-core.js: version comparison, GitHub Release
// parsing, update settings + scheduling, persisted check state, the
// swap plan, and the HTTP helpers (against a local stub server — no
// real network, no real GitHub).
const fs = require("fs");
const http = require("http");
const os = require("os");
const path = require("path");

const upd = require("../src/update-core");

let failures = 0;
function eq(actual, expected, name) {
  if (actual === expected) console.log("PASS: " + name);
  else { failures++; console.log("FAIL: " + name + "\n  expected: " + JSON.stringify(expected) + "\n  actual:   " + JSON.stringify(actual)); }
}
function ok(cond, name) { eq(!!cond, true, name); }
function deepEq(actual, expected, name) { eq(JSON.stringify(actual), JSON.stringify(expected), name); }

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-update-"));

// --- versions -----------------------------------------------------------------
{
  deepEq(upd.parseVersion("v1.2.3"), [1, 2, 3], "version: v-prefixed tag");
  deepEq(upd.parseVersion("1.2"), [1, 2, 0], "version: missing patch counts as 0");
  deepEq(upd.parseVersion("0.10.0"), [0, 10, 0], "version: two-digit component");
  eq(upd.parseVersion("latest"), null, "version: unparseable -> null");
  eq(upd.parseVersion(42), null, "version: non-string -> null");
  eq(upd.compareVersions("0.3.0", "0.2.0"), 1, "compare: newer");
  eq(upd.compareVersions("0.2.0", "0.3.0"), -1, "compare: older");
  eq(upd.compareVersions("v0.2.0", "0.2.0"), 0, "compare: equal ignoring v prefix");
  eq(upd.compareVersions("1.0.0", "0.99.9"), 1, "compare: major dominates");
  eq(upd.compareVersions("x", "0.2.0"), null, "compare: unparseable -> null");
  eq(upd.isNewerVersion("0.3.0", "0.2.0"), true, "isNewer: true");
  eq(upd.isNewerVersion("0.2.0", "0.2.0"), false, "isNewer: same is not newer");
  eq(upd.isNewerVersion(null, "0.2.0"), false, "isNewer: null is not newer");

  // Prerelease (RC) ordering: rc.N sorts below its final, above the
  // previous final, and by N among RCs of the same version.
  eq(upd.compareVersions("0.3.8-rc.2", "0.3.8-rc.1"), 1, "compare rc: higher N is newer");
  eq(upd.compareVersions("0.3.8-rc.1", "0.3.8-rc.2"), -1, "compare rc: lower N is older");
  eq(upd.compareVersions("0.3.8-rc.1", "0.3.8-rc.1"), 0, "compare rc: same RC is equal");
  eq(upd.compareVersions("0.3.8", "0.3.8-rc.9"), 1, "compare rc: final beats any RC");
  eq(upd.compareVersions("0.3.8-rc.1", "0.3.7"), 1, "compare rc: RC beats previous final");
  eq(upd.compareVersions("0.3.8-rc.1", "0.3.8"), -1, "compare rc: RC is below its final");
  eq(upd.isNewerVersion("0.3.8-rc.1", "0.3.8"), false, "isNewer rc: RC is not newer than its final");
}

// --- release parsing ------------------------------------------------------------
{
  const release = {
    tag_name: "v0.3.0",
    assets: [
      { name: "notes.txt", browser_download_url: "https://example.invalid/notes.txt", size: 10 },
      {
        name: "browser-terminal-v0.3.0.tar.gz",
        browser_download_url: "https://example.invalid/browser-terminal-v0.3.0.tar.gz",
        size: 12345,
        digest: "sha256:" + "a".repeat(64),
      },
    ],
  };
  const info = upd.releaseInfo(release);
  eq(info.version, "0.3.0", "release: version from tag");
  eq(info.tagName, "v0.3.0", "release: tag carried through");
  eq(info.codeAsset.name, "browser-terminal-v0.3.0.tar.gz", "release: bundle asset picked by name");
  eq(info.codeAsset.size, 12345, "release: asset size");
  eq(info.codeAsset.digest, "a".repeat(64), "release: sha256 digest extracted");
  const rcInfo = upd.releaseInfo({
    tag_name: "v0.3.8-rc.2",
    prerelease: true,
    assets: [{
      name: "browser-terminal-v0.3.8-rc.2.tar.gz",
      browser_download_url: "https://example.invalid/browser-terminal-v0.3.8-rc.2.tar.gz",
      size: 999,
    }],
  });
  eq(rcInfo.version, "0.3.8-rc.2", "release rc: version keeps the rc suffix");
  eq(rcInfo.prerelease, true, "release rc: prerelease flagged");
  eq(rcInfo.codeAsset.name, "browser-terminal-v0.3.8-rc.2.tar.gz", "release rc: bundle asset picked by full version name");
  eq(info.prerelease, false, "release: final is not a prerelease");
  eq(upd.updateAvailability("0.3.8-rc.1", rcInfo), "update", "availability rc: newer RC -> update");
  eq(upd.updateAvailability("0.3.8-rc.2", upd.releaseInfo({ tag_name: "v0.3.8", assets: release.assets.map(a => ({ ...a, name: "browser-terminal-v0.3.8.tar.gz" })) })), "update", "availability rc: final after RC -> update (promotion)");

  eq(upd.updateAvailability("0.2.0", info), "update", "availability: newer + asset -> update");
  eq(upd.updateAvailability("0.3.0", info), "current", "availability: same -> current");
  eq(upd.updateAvailability("0.4.0", info), "current", "availability: older release -> current");

  const bare = upd.releaseInfo({ tag_name: "v0.3.0", assets: [] });
  eq(bare.codeAsset, null, "release: no bundle asset -> null");
  eq(upd.updateAvailability("0.2.0", bare), "no-asset", "availability: newer without asset -> no-asset");
  eq(upd.releaseInfo({ tag_name: "nightly", assets: [] }), null, "release: unversioned tag -> null");
  eq(upd.releaseInfo(null), null, "release: null -> null");
  eq(upd.updateAvailability("0.2.0", null), "unknown", "availability: no info -> unknown");
  eq(upd.codeBundleAssetName("0.3.0"), "browser-terminal-v0.3.0.tar.gz", "asset name convention");
}

// --- availability: RC-channel same-base catch-up (Issue #45) --------------------
// A git-tag checkout's package.json carries the BASE version ("0.4.0"
// for the v0.4.0-rc.7 tag; the -rc.N suffix is stamped only into
// release bundles). Plain semver orders 0.4.0-rc.9 BELOW 0.4.0, so an
// RC-channel install on a base checkout could never update within the
// same base version. On the rc channel (and only there), a same-base
// RC of a plain-final current version counts as an update.
{
  const mkRc = (v) => upd.releaseInfo({
    tag_name: "v" + v,
    prerelease: true,
    assets: [{
      name: "browser-terminal-v" + v + ".tar.gz",
      browser_download_url: "https://example.invalid/browser-terminal-v" + v + ".tar.gz",
      size: 1,
    }],
  });
  const rc9 = mkRc("0.4.0-rc.9");
  const rc3 = mkRc("0.4.0-rc.3");
  const oldRc = mkRc("0.3.9-rc.1");
  const rc9Bare = upd.releaseInfo({ tag_name: "v0.4.0-rc.9", prerelease: true, assets: [] });

  // The bug case: base checkout on the rc channel.
  eq(upd.updateAvailability("0.4.0", rc9, "rc"), "update", "catch-up: base current + same-base RC on rc channel -> update");
  eq(upd.updateAvailability("0.4.0", rc9Bare, "rc"), "no-asset", "catch-up: same-base RC without asset on rc channel -> no-asset");
  // Channel gating: stable / unspecified channel keeps plain semver.
  eq(upd.updateAvailability("0.4.0", rc9, "stable"), "current", "catch-up: stable channel -> current");
  eq(upd.updateAvailability("0.4.0", rc9), "current", "catch-up: no channel -> current");
  // Semver ordering otherwise intact on the rc channel.
  eq(upd.updateAvailability("0.4.0-rc.3", rc9, "rc"), "update", "catch-up: older RC -> newer RC still update");
  eq(upd.updateAvailability("0.4.0", oldRc, "rc"), "current", "catch-up: RC of an older base -> current");
  eq(upd.updateAvailability("0.4.0-rc.9", rc3, "rc"), "current", "catch-up: newer RC -> older RC stays current (no downgrade)");
  eq(upd.updateAvailability("0.4.0-rc.9", rc9, "rc"), "current", "catch-up: same RC -> current");

  // isNewerVersion (persisted-state consumers: status line, tray
  // badge seeding) follows the same channel-aware rule.
  eq(upd.isNewerVersion("0.4.0-rc.9", "0.4.0", "rc"), true, "catch-up isNewer: same-base RC over base on rc channel");
  eq(upd.isNewerVersion("0.4.0-rc.9", "0.4.0"), false, "catch-up isNewer: no channel -> false");
  eq(upd.isNewerVersion("0.4.0-rc.9", "0.4.0", "stable"), false, "catch-up isNewer: stable channel -> false");
  eq(upd.isNewerVersion("0.3.9-rc.1", "0.4.0", "rc"), false, "catch-up isNewer: older-base RC -> false");
  eq(upd.isNewerVersion("0.4.0-rc.3", "0.4.0-rc.9", "rc"), false, "catch-up isNewer: downgrade -> false");
  eq(upd.isNewerVersion("0.4.0", "0.4.0-rc.9", "rc"), true, "catch-up isNewer: final over its RC still true");
}

// --- settings + scheduling -------------------------------------------------------
{
  deepEq(upd.updateSettings(null), { enabled: true, intervalMs: 1 * 3600 * 1000, channel: "stable" }, "settings: defaults");
  eq(upd.updateSettings({ update_channel: "rc" }).channel, "rc", "settings: update_channel=rc opts into RCs");
  eq(upd.updateSettings({ update_channel: "stable" }).channel, "stable", "settings: explicit stable");
  eq(upd.updateSettings({ update_channel: "beta" }).channel, "stable", "settings: unknown channel falls back to stable");
  eq(upd.updateSettings({ update_check: false }).enabled, false, "settings: update_check=false disables");
  eq(upd.updateSettings({ update_check: true }).enabled, true, "settings: explicit on");
  eq(upd.updateSettings({ update_interval_hours: 6 }).intervalMs, 6 * 3600 * 1000, "settings: interval hours");
  eq(upd.updateSettings({ update_interval_hours: 0 }).intervalMs, 1 * 3600 * 1000, "settings: 0 falls back to default");
  eq(upd.updateSettings({ update_interval_hours: 0.5 }).intervalMs, 3600 * 1000, "settings: clamped to 1h minimum");

  const on = { enabled: true, intervalMs: 3600 * 1000 };
  eq(upd.shouldCheck(10000, 0, on), true, "schedule: never checked -> check");
  eq(upd.shouldCheck(10000, 9000, on), false, "schedule: within interval -> wait");
  eq(upd.shouldCheck(10000 + 3600 * 1000, 10000, on), true, "schedule: interval elapsed -> check");
  eq(upd.shouldCheck(10000, 0, { enabled: false, intervalMs: 1 }), false, "schedule: disabled -> never");

  const cfgPath = path.join(tmp, "config.toml");
  deepEq(upd.loadUpdateSettings(cfgPath), upd.updateSettings(null), "settings: missing file -> defaults");
  fs.writeFileSync(cfgPath, "port = 17337\nupdate_check = false\nupdate_interval_hours = 12\n");
  deepEq(upd.loadUpdateSettings(cfgPath), { enabled: false, intervalMs: 12 * 3600 * 1000, channel: "stable" }, "settings: read from config.toml");
  fs.writeFileSync(cfgPath, 'update_channel = "rc"\n');
  eq(upd.loadUpdateSettings(cfgPath).channel, "rc", "settings: channel read from config.toml");

  // setUpdateChannel: surgical rewrite of just the channel line.
  const mem2 = {};
  const fsMem = {
    readFileSync: (pp) => { if (!(pp in mem2)) throw new Error("nf"); return mem2[pp]; },
    writeFileSync: (pp, s) => { mem2[pp] = s; },
  };
  const cfgMem = "/cfg/config.toml";
  mem2[cfgMem] = 'port = 17337\n# a comment\nupdate_channel = "stable"\ntoken = "x"\n';
  eq(upd.setUpdateChannel(cfgMem, "rc", fsMem), "rc", "channel write: returns the new channel");
  eq(mem2[cfgMem], 'port = 17337\n# a comment\nupdate_channel = "rc"\ntoken = "x"\n',
     "channel write: replaces only the channel line, everything else untouched");
  eq(upd.setUpdateChannel(cfgMem, "stable", fsMem), "stable", "channel write: toggles back to stable");
  ok(mem2[cfgMem].includes('update_channel = "stable"'), "channel write: stable line written");
  mem2[cfgMem] = "port = 17337";
  upd.setUpdateChannel(cfgMem, "rc", fsMem);
  eq(mem2[cfgMem], 'port = 17337\nupdate_channel = "rc"\n', "channel write: appends the line when missing (and terminates the last line)");
  delete mem2[cfgMem];
  upd.setUpdateChannel(cfgMem, "rc", fsMem);
  eq(mem2[cfgMem], 'update_channel = "rc"\n', "channel write: creates the file when missing");
  eq(upd.setUpdateChannel(cfgMem, "bogus", fsMem), "stable", "channel write: unknown value normalizes to stable");
  fs.writeFileSync(cfgPath, "this is not = valid = toml =");
  deepEq(upd.loadUpdateSettings(cfgPath), upd.updateSettings(null), "settings: broken TOML -> defaults, no throw");
}

// --- persisted state --------------------------------------------------------------
{
  deepEq(upd.parseUpdateState('{"lastCheckMs": 123, "latestVersion": "0.3.0"}'),
         { lastCheckMs: 123, latestVersion: "0.3.0" }, "state: round trip");
  deepEq(upd.parseUpdateState("not json"), { lastCheckMs: 0, latestVersion: null }, "state: garbage -> empty");
  deepEq(upd.parseUpdateState('{"lastCheckMs": "x", "latestVersion": "soon"}'),
         { lastCheckMs: 0, latestVersion: null }, "state: invalid fields dropped");
  const cfgPath = path.join(tmp, "sub", "config.toml");
  fs.mkdirSync(path.dirname(cfgPath), { recursive: true });
  deepEq(upd.readUpdateState(cfgPath), { lastCheckMs: 0, latestVersion: null }, "state: missing file -> empty");
  upd.writeUpdateState(cfgPath, { lastCheckMs: 7, latestVersion: "1.0.0" });
  deepEq(upd.readUpdateState(cfgPath), { lastCheckMs: 7, latestVersion: "1.0.0" }, "state: write + read");
  eq(upd.updateStatePath(cfgPath), path.join(tmp, "sub", "update-state.json"), "state: lives next to config.toml");
}

// --- swap plan ----------------------------------------------------------------------
{
  ok(upd.SWAP_ENTRIES.includes("src") && upd.SWAP_ENTRIES.includes("package.json"), "swap: core entries present");
  ok(!upd.SWAP_ENTRIES.includes("node_modules"), "swap: node_modules not in the base set");
  deepEq(upd.swapEntries(["src", "package.json", "node_modules", "junk"], false),
         ["src", "package.json"], "swap: only present standard entries");
  deepEq(upd.swapEntries(["src", "node_modules"], true),
         ["src", "node_modules"], "swap: node_modules added when deps reinstalled");
  deepEq(upd.swapEntries(["src"], true), ["src"], "swap: node_modules not invented");
  eq(upd.bundleVersion('{"version":"0.3.0"}'), "0.3.0", "bundle: version read");
  eq(upd.bundleVersion('{"version":"soon"}'), null, "bundle: unparseable version -> null");
  eq(upd.bundleVersion("not json"), null, "bundle: invalid JSON -> null");
  eq(upd.verifyDigest("ABC", "abc"), true, "digest: case-insensitive match");
  eq(upd.verifyDigest("abc", "def"), false, "digest: mismatch");
  eq(upd.verifyDigest("abc", null), true, "digest: no digest provided -> pass");
  eq(upd.stagingDir("/repo"), path.join("/repo", ".update-staging"), "staging dir inside the install");
  eq(upd.backupDir("/repo"), path.join("/repo", ".update-backup"), "backup dir inside the install");
}

// --- HTTP helpers against a stub server ----------------------------------------------
async function httpTests() {
  const releaseJson = JSON.stringify({
    tag_name: "v9.9.9",
    assets: [{ name: "browser-terminal-v9.9.9.tar.gz", browser_download_url: "http://127.0.0.1/bundle", size: 3 }],
  });
  const stub = http.createServer((req, res) => {
    const pathname = new URL(req.url, "http://x").pathname;
    if (pathname === "/latest") { res.writeHead(200, { "Content-Type": "application/json" }); res.end(releaseJson); }
    else if (pathname === "/redir") { res.writeHead(302, { Location: "/latest" }); res.end(); }
    else if (pathname === "/bundle") { res.writeHead(200); res.end("abc"); }
    else if (pathname === "/version") {
      if (new URL(req.url, "http://x").searchParams.get("token") === "sekret") {
        res.writeHead(200, { "Content-Type": "application/json" }); res.end('{"name":"browser-terminal","version":"9.9.9"}');
      } else { res.writeHead(401); res.end(); }
    }
    else if (pathname === "/sessions") {
      if (new URL(req.url, "http://x").searchParams.get("to" + "ken") === "sekret") {
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end('[{"id":"a","alive":true},{"id":"b","alive":false},{"id":"c","alive":true}]');
      } else { res.writeHead(401); res.end(); }
    }
    else if (pathname === "/list") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify([
        { tag_name: "v0.3.9-rc.1", prerelease: true, draft: true, assets: [{ name: "browser-terminal-v0.3.9-rc.1.tar.gz", browser_download_url: "http://127.0.0.1/bundle", size: 3 }] },
        { tag_name: "v0.3.8-rc.1", prerelease: true, assets: [{ name: "browser-terminal-v0.3.8-rc.1.tar.gz", browser_download_url: "http://127.0.0.1/bundle", size: 3 }] },
        { tag_name: "v0.3.8-rc.2", prerelease: true, assets: [{ name: "browser-terminal-v0.3.8-rc.2.tar.gz", browser_download_url: "http://127.0.0.1/bundle", size: 3 }] },
        { tag_name: "v0.3.7", prerelease: false, assets: [{ name: "browser-terminal-v0.3.7.tar.gz", browser_download_url: "http://127.0.0.1/bundle", size: 3 }] },
      ]));
    }
    else if (pathname === "/boom") { res.writeHead(500); res.end(); }
    else if (pathname === "/badjson") { res.writeHead(200, { "Content-Type": "application/json" }); res.end("this is not json"); }
    else if (pathname === "/dl-redir") { res.writeHead(302, { Location: "/bundle" }); res.end(); }
    else if (pathname === "/loop") { res.writeHead(302, { Location: "/loop" }); res.end(); }
    else if (pathname === "/abort") {
      // Issue #48: promise a 100-byte body, send 3 bytes, then drop
      // the socket — the response aborts mid-body with no 'end' and
      // (on this path) no 'error' either.
      res.writeHead(200, { "Content-Length": 100 });
      res.write("abc", () => { res.socket.destroy(); });
    }
    else { res.writeHead(404); res.end(); }
  });
  await new Promise((r) => stub.listen(0, "127.0.0.1", r));
  const port = stub.address().port;
  const base = `http://127.0.0.1:${port}`;

  const info = await upd.fetchLatestRelease({ url: `${base}/latest`, request: http.request });
  eq(info.version, "9.9.9", "http: latest release fetched + parsed");
  eq(info.codeAsset.url, "http://127.0.0.1/bundle", "http: asset url carried through");
  const viaRedirect = await upd.fetchLatestRelease({ url: `${base}/redir`, request: http.request });
  eq(viaRedirect.version, "9.9.9", "http: redirect followed");
  eq(await upd.fetchLatestRelease({ url: `${base}/missing`, request: http.request }), null,
     "http: 404 (no releases yet) -> null, not an error");

  // RC channel: the list endpoint, newest version wins regardless of
  // list order, drafts are excluded even when newer.
  const rcPicked = await upd.fetchLatestRelease({ channel: "rc", listUrl: `${base}/list`, request: http.request });
  eq(rcPicked.version, "0.3.8-rc.2", "http rc: newest non-draft release picked from the list");
  eq(rcPicked.prerelease, true, "http rc: picked release is the RC");
  eq(await upd.fetchLatestRelease({ channel: "rc", listUrl: `${base}/missing`, request: http.request }), null,
     "http rc: 404 on the list -> null, not an error");
  let threw = false;
  try { await upd.fetchLatestRelease({ url: `${base}/boom`, request: http.request }); } catch (_) { threw = true; }
  ok(threw, "http: 500 rejects");

  const dest = path.join(tmp, "bundle.tar.gz");
  const dl = await upd.downloadToFile(`${base}/bundle`, dest, { request: http.request });
  eq(dl.bytes, 3, "download: byte count");
  eq(fs.readFileSync(dest, "utf8"), "abc", "download: contents written");
  eq(dl.sha256, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", "download: sha256 of contents");
  ok(upd.verifyDigest(dl.sha256, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"), "download: digest verifies");

  // Irregular HTTP paths.
  let badJsonThrew = false;
  try { await upd.fetchLatestRelease({ url: `${base}/badjson`, request: http.request }); } catch (e) { badJsonThrew = /invalid JSON/.test(e.message); }
  ok(badJsonThrew, "http irregular: 200 with invalid JSON rejects as invalid JSON");

  const syncThrow = () => { throw new Error("sync request boom"); };
  let syncThrew = false;
  try { await upd.fetchLatestRelease({ url: `${base}/latest`, request: syncThrow }); } catch (e) { syncThrew = /sync request boom/.test(e.message); }
  ok(syncThrew, "http irregular: synchronously throwing request impl propagates");

  const dlRedir = path.join(tmp, "bundle2.tar.gz");
  const dl2 = await upd.downloadToFile(`${base}/dl-redir`, dlRedir, { request: http.request });
  eq(dl2.bytes, 3, "download irregular: redirect followed to the payload");
  let loopThrew = false;
  try { await upd.downloadToFile(`${base}/loop`, path.join(tmp, "loop.bin"), { request: http.request }); } catch (e) { loopThrew = /too many redirects/.test(e.message); }
  ok(loopThrew, "download irregular: redirect loop rejected");
  let nfThrew = false;
  try { await upd.downloadToFile(`${base}/missing`, path.join(tmp, "nf.bin"), { request: http.request }); } catch (e) { nfThrew = /HTTP 404/.test(e.message); }
  ok(nfThrew, "download irregular: 404 rejected with status");
  let dlSyncThrew = false;
  try { await upd.downloadToFile(`${base}/bundle`, path.join(tmp, "x.bin"), { request: syncThrow }); } catch (e) { dlSyncThrew = /sync request boom/.test(e.message); }
  ok(dlSyncThrew, "download irregular: synchronously throwing request impl propagates");

  // Issue #48: a response that aborts mid-body must SETTLE the
  // download (reject), never leave the promise pending — a pending
  // promise with no live handles lets the detached worker's event
  // loop drain and the process vanish without a result. The race
  // turns "never settles" into a test failure instead of a hang.
  {
    const settled = await Promise.race([
      upd.downloadToFile(`${base}/abort`, path.join(tmp, "abort.bin"), { request: http.request })
        .then(() => ({ how: "resolved" }), (e) => ({ how: "rejected", message: e.message })),
      new Promise((r) => setTimeout(() => r({ how: "pending" }), 3000)),
    ]);
    eq(settled.how, "rejected", "download irregular: mid-body abort rejects instead of hanging (Issue #48)");
    ok(/abort|closed|ended/i.test(settled.message || ""), "download irregular: abort rejection names the cause (Issue #48)");
    ok(!fs.existsSync(path.join(tmp, "abort.bin")), "download irregular: the partial file is removed after an abort (Issue #48)");
  }

  eq(await upd.fetchServerVersion({ port, token: "sekret" }), "9.9.9", "server version: read from /version");
  eq(await upd.fetchServerVersion({ port, token: "wrong" }), null, "server version: 401 -> null");
  eq(await upd.fetchActiveSessionCount({ port, token: "sekret" }), 2, "active sessions: counts only alive sessions");
  eq(await upd.fetchActiveSessionCount({ port, token: "wrong" }), null, "active sessions: 401 -> null (unknown, guard aborts)");
  await new Promise((r) => stub.close(r));
  eq(await upd.fetchServerVersion({ port, token: "sekret", timeoutMs: 500 }), null, "server version: unreachable -> null");

  // Transport-level irregulars via a fake http impl: sync throw,
  // timeout, a response stream error, and a non-JSON 200 body all
  // resolve to null (fetchServerVersion never rejects).
  const { EventEmitter } = require("events");
  const fakeReq = (behave) => ({
    request(opts, cb) {
      const req = new EventEmitter();
      req.end = () => setImmediate(() => behave(req, cb));
      req.destroy = () => {};
      return req;
    },
  });
  eq(await upd.fetchServerVersion({ port: 1, token: "t", httpImpl: { request() { throw new Error("sync"); } } }),
     null, "server version irregular: sync throw -> null");
  eq(await upd.fetchServerVersion({ port: 1, token: "t", timeoutMs: 50, httpImpl: fakeReq((req) => req.emit("timeout")) }),
     null, "server version irregular: timeout -> null");
  eq(await upd.fetchServerVersion({ port: 1, token: "t", httpImpl: fakeReq((req, cb) => {
       const res = new EventEmitter(); res.statusCode = 200;
       cb(res); res.emit("error", new Error("stream died"));
     }) }), null, "server version irregular: response error -> null");
  eq(await upd.fetchServerVersion({ port: 1, token: "t", httpImpl: fakeReq((req, cb) => {
       const res = new EventEmitter(); res.statusCode = 200;
       cb(res); res.emit("data", Buffer.from("not json")); res.emit("end");
     }) }), null, "server version irregular: non-JSON body -> null");
  eq(await upd.fetchServerVersion({ port: 1, token: "t", httpImpl: fakeReq((req, cb) => {
       const res = new EventEmitter(); res.statusCode = 200;
       cb(res); res.emit("data", Buffer.from('{"version": 42}')); res.emit("end");
     }) }), null, "server version irregular: non-string version -> null");
}

(async () => {
  await httpTests();
  fs.rmSync(tmp, { recursive: true, force: true });
  // --- applyOutcomeRecorded (Issue #32) ---------------------------------------------
{
  const started = Date.parse("2026-12-03T09:00:00.000Z");
  eq(upd.applyOutcomeRecorded(null, started), false, "applyOutcome: no result yet");
  eq(upd.applyOutcomeRecorded({ at: "2026-12-03T08:59:00.000Z", outcome: "failed" }, started), false,
     "applyOutcome: an older result is not this apply's outcome");
  eq(upd.applyOutcomeRecorded({ at: "2026-12-03T09:00:30.000Z", outcome: "failed" }, started), true,
     "applyOutcome: a failure recorded after launch counts");
  eq(upd.applyOutcomeRecorded({ at: "2026-12-03T09:01:00.000Z", outcome: "updated" }, started), true,
     "applyOutcome: a success recorded after launch counts");
  eq(upd.applyOutcomeRecorded({ at: "2026-12-03T08:59:57.000Z", outcome: "failed" }, started), true,
     "applyOutcome: small clock skew before launch is tolerated");
  eq(upd.applyOutcomeRecorded({ at: "not-a-date", outcome: "failed" }, started), false,
     "applyOutcome: unparseable timestamp ignored");
  eq(upd.applyOutcomeRecorded({ outcome: "failed" }, started), false,
     "applyOutcome: missing timestamp ignored");
  // Issue #48: the worker now writes in-progress records at each
  // phase boundary; those must NOT clear the tray's "Updating..."
  // state — only a terminal outcome does.
  eq(upd.applyOutcomeRecorded({ at: "2026-12-03T09:00:30.000Z", outcome: "in-progress", phase: "downloading" }, started), false,
     "applyOutcome: an in-progress record is not an outcome (Issue #48)");
}

console.log(failures === 0 ? "\nALL UPDATE-CORE TESTS PASSED" : "\n" + failures + " UPDATE-CORE TEST(S) FAILED");
  process.exit(failures === 0 ? 0 : 1);
})();

// --- Apply result record (Issue #14) ---------------------------------------
{
  const cfg = path.join("/cfg", "config.toml");
  eq(upd.updateResultPath(cfg), path.join("/cfg", "update-result.json"), "result: path next to config");
  eq(upd.updateLogPath(cfg), path.join("/cfg", "update.log"), "result: log path next to config");
  const okResult = { at: "2026-12-03T02:16:00.000Z", fromVersion: "0.3.2", toVersion: "0.3.3", outcome: "updated", message: null };
  deepEq(upd.parseUpdateResult(JSON.stringify(okResult)), okResult, "result: parse round-trip");
  eq(upd.parseUpdateResult("not json"), null, "result: bad json -> null");
  eq(upd.parseUpdateResult(JSON.stringify({ at: 1 })), null, "result: missing fields -> null");
  ok(upd.formatUpdateResult(okResult).includes("v0.3.2 -> v0.3.3 succeeded"), "result: format updated");
  const failResult = { at: "2026-12-03T02:16:00.000Z", fromVersion: "0.3.2", toVersion: null, outcome: "failed", message: "boom" };
  ok(upd.formatUpdateResult(failResult).includes("failed: boom"), "result: format failed includes message");
  eq(upd.formatUpdateResult(null), null, "result: format null -> null");

  // Issue #48: in-progress records (phase + heartbeat) written at
  // each phase boundary, so a worker that vanishes mid-apply still
  // leaves a diagnosable trace and status can call it stalled.
  const progResult = {
    at: "2026-12-03T09:00:00.000Z", fromVersion: "0.3.2", toVersion: "0.3.3",
    outcome: "in-progress", phase: "downloading", heartbeatAt: "2026-12-03T09:00:20.000Z", message: null,
  };
  deepEq(upd.parseUpdateResult(JSON.stringify(progResult)), progResult, "result: in-progress record round-trips (Issue #48)");
  deepEq(upd.parseUpdateResult(JSON.stringify(okResult)), okResult, "result: records without phase/heartbeat keep the old shape (Issue #48)");
  ok(upd.formatUpdateResult(progResult).includes("in progress"), "result: format in-progress names the state (Issue #48)");
  ok(upd.formatUpdateResult(progResult).includes("downloading"), "result: format in-progress names the phase (Issue #48)");
  const justNow = Date.parse("2026-12-03T09:00:30.000Z");
  eq(upd.applyStalled(progResult, justNow), false, "stalled: a fresh heartbeat is not stalled (Issue #48)");
  eq(upd.applyStalled(progResult, justNow + 11 * 60 * 1000), true, "stalled: no heartbeat for >10min is stalled (Issue #48)");
  eq(upd.applyStalled(okResult, justNow + 60 * 60 * 1000), false, "stalled: a terminal outcome is never stalled (Issue #48)");
  eq(upd.applyStalled(null, justNow), false, "stalled: no record -> not stalled (Issue #48)");
  const noHeartbeat = { ...progResult };
  delete noHeartbeat.heartbeatAt;
  eq(upd.applyStalled(noHeartbeat, justNow + 11 * 60 * 1000), true, "stalled: heartbeat falls back to the start time (Issue #48)");
  ok(upd.formatUpdateResult(progResult, justNow + 11 * 60 * 1000).includes("stalled"), "result: format flags a stalled apply when now is given (Issue #48)");
  ok(!upd.formatUpdateResult(progResult).includes("stalled"), "result: format without now never claims stalled (Issue #48)");
  const mem = {};
  const fsImpl = { readFileSync: (p) => { if (!(p in mem)) throw new Error("nf"); return mem[p]; }, writeFileSync: (p, s) => { mem[p] = s; } };
  upd.writeUpdateResult(cfg, okResult, fsImpl);
  deepEq(upd.readUpdateResult(cfg, fsImpl), okResult, "result: write/read round-trip");
  eq(upd.readUpdateResult(path.join("/none", "config.toml"), fsImpl), null, "result: missing file -> null");
}

// --- tree removal (Issue #48: recursive rmSync crashes on win32) -------------
{
  const tree = path.join(tmp, "tree");
  fs.mkdirSync(path.join(tree, "a", "b"), { recursive: true });
  fs.writeFileSync(path.join(tree, "top.txt"), "x");
  fs.writeFileSync(path.join(tree, "a", "b", "deep.txt"), "y");
  upd.removeTreeSync(tree);
  eq(fs.existsSync(tree), false, "removeTree: nested tree is gone");
  let threw = false;
  try { upd.removeTreeSync(path.join(tmp, "no-such-dir")); } catch (_) { threw = true; }
  eq(threw, false, "removeTree: a missing path is a no-op, not a throw");
  const lone = path.join(tmp, "lone.txt");
  fs.writeFileSync(lone, "z");
  upd.removeTreeSync(lone);
  eq(fs.existsSync(lone), false, "removeTree: a plain file is removed");
  const lone2 = path.join(tmp, "lone2.txt");
  fs.writeFileSync(lone2, "z");
  upd.removeFileSync(lone2);
  eq(fs.existsSync(lone2), false, "removeFile: a plain file is removed");
  threw = false;
  try { upd.removeFileSync(path.join(tmp, "no-such-file")); } catch (_) { threw = true; }
  eq(threw, false, "removeFile: a missing path is a no-op, not a throw");
}

// Unit tests for src/session-store.js: the on-disk persistence of
// sessions (Issue #44) and the user-name sanitizing shared with the
// rename endpoint (Issue #43).
const fs = require("fs");
const os = require("os");
const path = require("path");

const {
  PERSIST_SCROLLBACK_BYTES,
  MAX_USER_NAME_LENGTH,
  RESTORE_MARKER,
  restoreSuffix,
  sanitizeUserName,
  capPersistScrollback,
  serializeSessions,
  parseSessions,
  saveStore,
  loadStore,
  loadStoreDetailed,
  loadStoreRecovered,
  backupPath,
  quarantineStore,
} = require("../src/session-store");

let failures = 0;
function eq(actual, expected, name) {
  if (actual === expected) console.log("PASS: " + name);
  else { failures++; console.log("FAIL: " + name + "\n  expected: " + JSON.stringify(expected) + "\n  actual:   " + JSON.stringify(actual)); }
}
function ok(cond, name) { eq(!!cond, true, name); }

// --- sanitizeUserName ---------------------------------------------------------
{
  eq(sanitizeUserName("  my shell  "), "my shell", "name: trimmed");
  eq(sanitizeUserName(""), null, "name: empty -> null");
  eq(sanitizeUserName("   "), null, "name: blank -> null");
  eq(sanitizeUserName(null), null, "name: null -> null");
  eq(sanitizeUserName(undefined), null, "name: undefined -> null");
  eq(sanitizeUserName(42), null, "name: non-string -> null");
  eq(sanitizeUserName("x".repeat(200)).length, MAX_USER_NAME_LENGTH, "name: capped at max length");
  eq(sanitizeUserName("a\x07b\x1b[31mc"), "ab[31mc", "name: control chars stripped (escapes cannot form)");
  eq(sanitizeUserName("日本語 セッション"), "日本語 セッション", "name: unicode kept");
}

// --- capPersistScrollback -------------------------------------------------------
{
  const small = Buffer.from("hello\r\n", "utf8");
  eq(capPersistScrollback(small).toString("utf8"), "hello\r\n", "cap: small buffer untouched");
  const big = Buffer.alloc(PERSIST_SCROLLBACK_BYTES + 5000, 0x61); // 'a' * n
  const capped = capPersistScrollback(big);
  ok(capped.length <= PERSIST_SCROLLBACK_BYTES, "cap: oversized buffer trimmed to the cap");
  ok(capped.length > PERSIST_SCROLLBACK_BYTES - 100, "cap: keeps (nearly) a full cap of tail");
}

// --- serialize / parse round-trip ----------------------------------------------
{
  const records = [
    {
      id: "abcd1234", name: "shell-1", userName: "gwt work", cwd: "/home/u/gwt",
      created_at: "2026-12-03T00:00:00.000+09:00", alive: true,
      scrollback: Buffer.from("line one\r\nline two\r\n", "utf8"),
    },
    {
      id: "efgh5678", name: "shell-2", userName: null, cwd: "/home/u",
      created_at: "2026-12-03T01:00:00.000+09:00", alive: false,
      scrollback: Buffer.alloc(0),
    },
  ];
  const text = serializeSessions(records);
  eq(typeof text, "string", "serialize: returns a string");
  const back = parseSessions(text);
  eq(back.length, 2, "round-trip: both records survive");
  eq(back[0].id, "abcd1234", "round-trip: id");
  eq(back[0].name, "shell-1", "round-trip: label");
  eq(back[0].userName, "gwt work", "round-trip: user name");
  eq(back[0].cwd, "/home/u/gwt", "round-trip: cwd");
  eq(back[0].created_at, "2026-12-03T00:00:00.000+09:00", "round-trip: created_at");
  eq(back[0].alive, true, "round-trip: alive");
  eq(back[0].scrollback.toString("utf8"), "line one\r\nline two\r\n", "round-trip: scrollback bytes");
  eq(back[1].userName, null, "round-trip: null user name");
  eq(back[1].alive, false, "round-trip: exited stays exited");
  eq(back[1].scrollback.length, 0, "round-trip: empty scrollback");
}

// --- parseSessions: corrupt / hostile input --------------------------------------
{
  eq(parseSessions("not json {"), null, "parse: corrupt JSON -> null");
  eq(parseSessions(""), null, "parse: empty -> null");
  eq(parseSessions("[]"), null, "parse: bare array -> null");
  eq(parseSessions("{}"), null, "parse: no sessions field -> null");
  eq(parseSessions('{"sessions": "nope"}'), null, "parse: sessions not an array -> null");
  const mixed = parseSessions(JSON.stringify({
    version: 1,
    sessions: [
      { id: "ok123456", name: "shell-1", user_name: "  padded  ", cwd: "/tmp", created_at: "t", alive: true, scrollback: Buffer.from("hi").toString("base64") },
      { name: "shell-2" },                       // no id -> dropped
      { id: "noname99" },                        // no label -> dropped
      { id: "badb64!!", name: "shell-3", scrollback: 42 }, // bad scrollback -> dropped
      null,
      "junk",
    ],
  }));
  eq(mixed.length, 1, "parse: only the well-formed record survives");
  eq(mixed[0].userName, "padded", "parse: persisted names are re-sanitized");
  eq(mixed[0].scrollback.toString("utf8"), "hi", "parse: base64 scrollback decoded");
  // A record without cwd/alive still parses, with defaults.
  const sparse = parseSessions(JSON.stringify({
    version: 1,
    sessions: [{ id: "sparse01", name: "shell-9", scrollback: "" }],
  }));
  eq(sparse.length, 1, "parse: sparse record kept");
  eq(sparse[0].cwd, null, "parse: missing cwd -> null");
  eq(sparse[0].alive, true, "parse: missing alive -> true");
}

// --- saveStore / loadStore --------------------------------------------------------
{
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-store-"));
  const file = path.join(tmp, "sessions.json");
  eq(loadStore(file), null, "load: missing file -> null");

  const records = [{
    id: "zz999999", name: "shell-1", userName: "keep me", cwd: "/home/u",
    created_at: "t0", alive: true, scrollback: Buffer.from("saved bytes", "utf8"),
  }];
  saveStore(file, records);
  ok(fs.existsSync(file), "save: file exists after save");
  ok(!fs.existsSync(file + ".tmp"), "save: no tmp file left behind");
  const loaded = loadStore(file);
  eq(loaded.length, 1, "load: one record");
  eq(loaded[0].userName, "keep me", "load: user name survives the disk round-trip");
  eq(loaded[0].scrollback.toString("utf8"), "saved bytes", "load: scrollback survives");

  // Overwrite with an empty set (e.g. every session was killed).
  saveStore(file, []);
  eq(loadStore(file).length, 0, "save: empty set overwrites cleanly");

  // A corrupt file on disk loads as null, never throws.
  fs.writeFileSync(file, "{corrupt");
  eq(loadStore(file), null, "load: corrupt file -> null");

  fs.rmSync(tmp, { recursive: true, force: true });
}

// --- restore marker -----------------------------------------------------------------
{
  ok(RESTORE_MARKER.includes("session restored after restart"), "marker: names the restore");
  ok(RESTORE_MARKER.includes("previous shell and its programs ended"), "marker: honest about programs ending");
  // Issue #53: the persisted scrollback can end mid-sequence — a
  // shell killed while it was emitting leaves unterminated string
  // sequences (OSC titles, DCS), an open ?2026 frame, or the alt
  // screen active — and a marker appended raw is swallowed by the
  // dangling sequence when the replay is parsed. The marker must
  // therefore open by forcing the parser back to the ground state
  // on the main screen BEFORE its text.
  const textAt = RESTORE_MARKER.indexOf("session restored");
  const head = RESTORE_MARKER.slice(0, textAt);
  ok(head.startsWith("\x07\x1b\\"), "marker: opens with BEL + ST, terminating any dangling string sequence (Issue #53)");
  ok(head.includes("\x1b[?2026l"), "marker: closes any open ?2026 synchronized frame (Issue #53)");
  ok(head.includes("\x1b[?1049l"), "marker: leaves the alt screen the dead program owned (Issue #53)");
  ok(head.includes("\x1b[r"), "marker: resets any scroll region the dead program set (Issue #53)");
}

// --- restore suffix (Issue #59) -----------------------------------------------------
// The replay is assembled as persisted scrollback + restoreSuffix().
// RESTORE_MARKER opens with the boundary reset, which homes the
// cursor — so the marker's own leading CRLF never finishes a line
// the old shell left half-echoed, and the marker lands on that
// line's row instead of at a line head. When the persisted stream
// ends mid-line, a CRLF must be inserted BEFORE the boundary (while
// the parser is still in the old stream's state) to complete the
// dangling line first. A stream already ending in a newline gets
// the plain marker: no extra blank line.
{
  const midLine = Buffer.from("PS C:\\> Add-Content update-rc16.ps1 'Stop-Transcr", "utf8");
  eq(restoreSuffix(midLine).toString("utf8"), "\r\n" + RESTORE_MARKER,
    "suffix: mid-line tail gains a CRLF before the boundary (Issue #59)");
  const crlf = Buffer.from("echo done\r\n", "utf8");
  eq(restoreSuffix(crlf).toString("utf8"), RESTORE_MARKER,
    "suffix: CRLF-terminated tail gets the plain marker, no blank line (Issue #59)");
  const bareLf = Buffer.from("echo done\n", "utf8");
  eq(restoreSuffix(bareLf).toString("utf8"), RESTORE_MARKER,
    "suffix: LF-terminated tail gets the plain marker (Issue #59)");
  eq(restoreSuffix(Buffer.alloc(0)).toString("utf8"), RESTORE_MARKER,
    "suffix: empty scrollback gets the plain marker (Issue #59)");
}

// --- load failure preservation + backup recovery (Issue #61) ----------------------
// loadStore used to collapse every failure (missing, unreadable,
// corrupt) into null, restoreSessions then started empty in silence,
// and the first save overwrote the original file — a failed load WAS
// the data loss. The recovered load must (a) report WHY the load
// failed, (b) move an existing-but-unusable file aside BEFORE any
// save can replace it, and (c) fall back to the previous generation
// (sessions.json.bak) that saveStore now keeps.
{
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-store61-"));
  const file = path.join(tmp, "sessions.json");
  const rec = (id, name) => ({
    id, name, userName: null, cwd: "/home/u", created_at: "t0",
    alive: true, scrollback: Buffer.from("bytes-" + id, "utf8"),
  });

  // loadStoreDetailed keeps the failure modes apart.
  eq(loadStoreDetailed(file).error.kind, "missing", "detailed: missing file -> kind missing");
  eq(loadStoreDetailed(file).records, null, "detailed: missing file -> no records");
  const good = [rec("good0001", "shell-1")];
  saveStore(file, good);
  const okLoad = loadStoreDetailed(file);
  eq(okLoad.error, null, "detailed: healthy file -> no error");
  eq(okLoad.records.length, 1, "detailed: healthy file -> records");
  fs.writeFileSync(file, "{ torn json");
  eq(loadStoreDetailed(file).error.kind, "parse", "detailed: torn JSON -> kind parse");
  const denied = { ...fs, readFileSync(p, enc) {
    if (String(p) === file) { const e = new Error("permission denied"); e.code = "EACCES"; throw e; }
    return fs.readFileSync(p, enc);
  } };
  eq(loadStoreDetailed(file, denied).error.kind, "read", "detailed: read exception -> kind read");

  // saveStore keeps the previous generation as .bak.
  fs.rmSync(file, { force: true });
  saveStore(file, [rec("gen1aaaa", "shell-1")]);
  ok(!fs.existsSync(backupPath(file)), "backup: no .bak before a second generation exists");
  saveStore(file, [rec("gen2bbbb", "shell-1")]);
  const bakRecords = loadStore(backupPath(file));
  eq(bakRecords.length, 1, "backup: .bak holds one record");
  eq(bakRecords[0].id, "gen1aaaa", "backup: .bak is the previous generation");
  eq(loadStore(file)[0].id, "gen2bbbb", "backup: main is the new generation");

  // Healthy main: recovered load uses it and touches nothing.
  const healthy = loadStoreRecovered(file);
  eq(healthy.source, "main", "recovered: healthy main -> source main");
  eq(healthy.records[0].id, "gen2bbbb", "recovered: healthy main -> its records");
  eq(healthy.failure, null, "recovered: healthy main -> no failure");
  eq(fs.readdirSync(tmp).filter((n) => n.includes(".corrupt-")).length, 0,
    "recovered: healthy main -> nothing quarantined");

  // Corrupt main + healthy .bak: main is quarantined byte-for-byte
  // BEFORE recovery, and the backup's records are what comes back.
  const corruptBytes = Buffer.from('{"version":1,"sessions":[{"id":"lost', "utf8");
  fs.writeFileSync(file, corruptBytes);
  const fromBak = loadStoreRecovered(file);
  eq(fromBak.source, "backup", "recovered: corrupt main -> source backup");
  eq(fromBak.records.length, 1, "recovered: corrupt main -> backup records returned");
  eq(fromBak.records[0].id, "gen1aaaa", "recovered: corrupt main -> backup generation restored");
  eq(fromBak.failure.kind, "parse", "recovered: corrupt main -> failure kind reported");
  ok(!fs.existsSync(file), "recovered: corrupt main moved out of the save path");
  const q1 = fs.readdirSync(tmp).filter((n) => n.startsWith("sessions.json.corrupt-"));
  eq(q1.length, 1, "recovered: exactly one quarantine file");
  ok(fs.readFileSync(path.join(tmp, q1[0])).equals(corruptBytes),
    "recovered: quarantine preserves the original bytes exactly");
  eq(path.join(tmp, q1[0]), fromBak.quarantinedTo, "recovered: quarantine path reported");

  // Read exception (not just bad content) quarantines the same way.
  const deniedBytes = serializeSessions([rec("denied01", "shell-1")]);
  fs.writeFileSync(file, deniedBytes);
  const deniedOut = loadStoreRecovered(file, denied);
  eq(deniedOut.failure.kind, "read", "recovered: read exception -> failure kind read");
  ok(deniedOut.quarantinedTo && fs.readFileSync(deniedOut.quarantinedTo, "utf8") === deniedBytes,
    "recovered: read exception -> original bytes quarantined intact");

  // Corrupt main and NO usable backup: still quarantined, no records.
  const junkBytes = Buffer.from("total junk, not a store", "utf8");
  fs.writeFileSync(file, junkBytes);
  fs.rmSync(backupPath(file), { force: true });
  const noBak = loadStoreRecovered(file);
  eq(noBak.records, null, "recovered: corrupt main, no backup -> no records");
  eq(noBak.source, "none", "recovered: corrupt main, no backup -> source none");
  ok(noBak.quarantinedTo && fs.readFileSync(noBak.quarantinedTo).equals(junkBytes),
    "recovered: corrupt main, no backup -> bytes still preserved");

  // Missing main + healthy .bak (a crash mid-rotation): the backup
  // is used and nothing is quarantined (there is nothing to preserve).
  saveStore(file, [rec("onlybak1", "shell-1")]);
  saveStore(file, [rec("onlybak2", "shell-1")]); // .bak now holds onlybak1
  fs.rmSync(file);
  const bakOnly = loadStoreRecovered(file);
  eq(bakOnly.source, "backup", "recovered: missing main -> backup used");
  eq(bakOnly.records[0].id, "onlybak1", "recovered: missing main -> backup records");
  eq(bakOnly.quarantinedTo, null, "recovered: missing main -> nothing quarantined");

  // quarantineStore names its destination and reports failures.
  fs.writeFileSync(file, "x");
  const dest = quarantineStore(file, fs, new Date("2026-12-04T03:05:06.789Z"));
  ok(dest.endsWith("sessions.json.corrupt-2026-12-04T03-05-06-789Z"),
    "quarantine: timestamped sibling name");
  eq(quarantineStore(file), null, "quarantine: missing source -> null, no throw");

  fs.rmSync(tmp, { recursive: true, force: true });
}

console.log(failures === 0 ? "\nALL PASS" : `\n${failures} FAILURE(S)`);
process.exit(failures === 0 ? 0 : 1);

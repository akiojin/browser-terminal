// Integration tests for session user names (Issue #43) and session
// persistence across restarts (Issue #44): the real server as a child
// process, restarted against the same config dir, exercised over HTTP
// and WebSocket.
const fs = require("fs");
const http = require("http");
const os = require("os");
const path = require("path");
const { spawn } = require("child_process");
const WebSocket = require("ws");

let failures = 0;
function eq(actual, expected, name) {
  if (actual === expected) console.log("PASS: " + name);
  else { failures++; console.log("FAIL: " + name + "\n  expected: " + JSON.stringify(expected) + "\n  actual:   " + JSON.stringify(actual)); }
}
function ok(cond, name) { eq(!!cond, true, name); }

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function freePort() {
  return new Promise((resolve) => {
    const s = http.createServer();
    s.listen(0, "127.0.0.1", () => { const p = s.address().port; s.close(() => resolve(p)); });
  });
}

async function waitFor(fn, timeoutMs = 10000, step = 100) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const v = await fn();
    if (v) return v;
    await sleep(step);
  }
  return null;
}

// One config dir, reused across server generations.
async function makeConfigDir({ persist = true, machineLabel } = {}) {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-persist-"));
  const port = await freePort();
  const token = "persist-token";
  const cfgPath = path.join(tmp, "config.toml");
  const lines = [
    `port = ${port}`,
    `token = "${token}"`,
    `bind = "127.0.0.1"`,
    `api_enabled = true`,
    `tray_enabled = false`,
    `shell = "/bin/sh"`,
  ];
  if (!persist) lines.push("persist_sessions = false");
  if (machineLabel !== undefined) lines.push(`machine_label = "${machineLabel}"`);
  fs.writeFileSync(cfgPath, lines.join("\n") + "\n");
  return { tmp, port, token, cfgPath, storePath: path.join(tmp, "sessions.json") };
}

async function startWithConfig(d) {
  const env = { ...process.env, HOME: d.tmp, BT_NO_TRAY: "1" };
  delete env.DISPLAY;
  const child = spawn(process.execPath,
    [path.join(__dirname, "..", "src", "server.js"), "--config", d.cfgPath],
    { env, cwd: d.tmp, stdio: ["ignore", "pipe", "pipe"] });
  let out = "";
  child.stdout.on("data", (x) => { out += x; });
  child.stderr.on("data", (x) => { out += x; });
  const exited = new Promise((r) => child.on("exit", (code, signal) => r({ code, signal })));
  const deadline = Date.now() + 15000;
  while (!out.includes("listening") && child.exitCode === null && Date.now() < deadline) {
    await sleep(50);
  }
  return { child, exited, output: () => out };
}

async function stopChild(h) {
  // SIGTERM: the server exits through its shutdown handler, which is
  // what takes the final persistence snapshot.
  try { h.child.kill("SIGTERM"); } catch (_) {}
  const done = await Promise.race([h.exited, sleep(4000)]);
  if (!done) {
    try { h.child.kill("SIGKILL"); } catch (_) {}
    await Promise.race([h.exited, sleep(2000)]);
  }
}

async function hardStopChild(h) {
  // SIGKILL: no shutdown handler, no final snapshot — the store is
  // whatever the debounce saves last wrote. This is the Windows
  // update path (Stop-Process -Force via the tray stop plan).
  try { h.child.kill("SIGKILL"); } catch (_) {}
  await Promise.race([h.exited, sleep(3000)]);
}

function req(d, method, p, { token, body } = {}) {
  return fetch(`http://127.0.0.1:${d.port}${p}`, {
    method,
    headers: {
      ...(token !== undefined ? { Authorization: `Bearer ${token}` } : {}),
      ...(body !== undefined ? { "Content-Type": "application/json" } : {}),
    },
    body: body !== undefined ? (typeof body === "string" ? body : JSON.stringify(body)) : undefined,
  });
}

function wsConnect(d, query) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(`ws://127.0.0.1:${d.port}/ws?${query}`);
    const client = { ws, messages: [], output: "", closed: false, sessionMsg: null };
    ws.on("message", (data, isBinary) => {
      if (isBinary) { client.output += data.toString("utf8"); return; }
      let msg = null;
      try { msg = JSON.parse(data.toString("utf8")); } catch (_) {}
      if (msg) {
        client.messages.push(msg);
        if (msg.type === "session") client.sessionMsg = msg;
      }
    });
    ws.on("close", () => { client.closed = true; });
    ws.on("error", () => {});
    const deadline = setTimeout(() => reject(new Error("ws connect timeout")), 10000);
    const iv = setInterval(() => {
      if (client.sessionMsg || client.messages.some((m) => m.type === "error")) {
        clearTimeout(deadline); clearInterval(iv); resolve(client);
      }
      if (client.closed) { clearTimeout(deadline); clearInterval(iv); resolve(client); }
    }, 20);
  });
}

function sendInput(client, data) {
  client.ws.send(JSON.stringify({ type: "input", data }));
}

async function listSessions(d) {
  const res = await req(d, "GET", "/sessions", { token: d.token });
  return res.json();
}

// --- Rename API (Issue #43) ------------------------------------------------------
async function renameSuite() {
  const d = await makeConfigDir();
  const h = await startWithConfig(d);
  try {
    ok(h.output().includes("listening"), "rename: server listening");
    const c = await wsConnect(d, `token=${d.token}&session=new`);
    const id = c.sessionMsg.id;
    eq(c.sessionMsg.user_name, null, "rename: hello starts unnamed");
    eq(c.sessionMsg.name, "shell-1", "rename: hello carries the shell label");

    let res = await req(d, "PATCH", `/sessions/${id}`, { token: d.token, body: { name: "  gwt work  " } });
    eq(res.status, 200, "rename: PATCH -> 200");
    let info = await res.json();
    eq(info.user_name, "gwt work", "rename: name trimmed and stored");
    eq(info.name, "shell-1", "rename: label unchanged");

    const list = await listSessions(d);
    eq(list[0].user_name, "gwt work", "rename: list shows the user name");

    // A fresh attach sees the name in the hello.
    const c2 = await wsConnect(d, `token=${d.token}&session=${id}`);
    eq(c2.sessionMsg.user_name, "gwt work", "rename: reattach hello carries the name");
    c2.ws.close();

    // Cap + clear.
    res = await req(d, "PATCH", `/sessions/${id}`, { token: d.token, body: { name: "n".repeat(200) } });
    info = await res.json();
    eq(info.user_name.length, 64, "rename: name capped at 64 chars");
    res = await req(d, "PATCH", `/sessions/${id}`, { token: d.token, body: { name: "" } });
    info = await res.json();
    eq(info.user_name, null, "rename: empty name clears to null");
    res = await req(d, "PATCH", `/sessions/${id}`, { token: d.token, body: { name: null } });
    eq(res.status, 200, "rename: null name accepted (clears)");

    // Irregular inputs.
    res = await req(d, "PATCH", "/sessions/deadbeef", { token: d.token, body: { name: "x" } });
    eq(res.status, 404, "rename: unknown id -> 404");
    res = await req(d, "PATCH", `/sessions/${id}`, { body: { name: "x" } });
    eq(res.status, 401, "rename: no token -> 401");
    res = await req(d, "PATCH", `/sessions/${id}`, { token: d.token, body: { name: 42 } });
    eq(res.status, 400, "rename: non-string name -> 400");
    res = await req(d, "PATCH", `/sessions/${id}`, { token: d.token, body: "{not json" });
    eq(res.status, 400, "rename: malformed JSON -> 400");
    res = await req(d, "PATCH", `/sessions/${id}`, { token: d.token, body: [1, 2] });
    eq(res.status, 400, "rename: array body -> 400");

    c.ws.close();
  } finally {
    await stopChild(h);
    fs.rmSync(d.tmp, { recursive: true, force: true });
  }
}

// --- Persistence across restarts (Issue #44) --------------------------------------
async function persistenceSuite() {
  const d = await makeConfigDir();
  let id;
  // Generation 1: create, produce output, rename, stop.
  {
    const h = await startWithConfig(d);
    const c = await wsConnect(d, `token=${d.token}&session=new`);
    id = c.sessionMsg.id;
    sendInput(c, "echo BT_PERSIST_MARKER_12345\r");
    const heard = await waitFor(async () => {
      const res = await req(d, "GET", `/api/transcript?session=${id}`, { token: d.token });
      const j = await res.json();
      return j.text && j.text.includes("BT_PERSIST_MARKER_12345") ? j : null;
    });
    ok(!!heard, "persist: shell output reached the transcript");
    const res = await req(d, "PATCH", `/sessions/${id}`, { token: d.token, body: { name: "persisted name" } });
    eq(res.status, 200, "persist: rename before restart ok");
    c.ws.close();
    await stopChild(h);
    ok(fs.existsSync(d.storePath), "persist: sessions.json written on shutdown");
    const stored = JSON.parse(fs.readFileSync(d.storePath, "utf8"));
    eq(stored.sessions.length, 1, "persist: one record stored");
    eq(stored.sessions[0].id, id, "persist: stored id matches");
    eq(stored.sessions[0].user_name, "persisted name", "persist: stored user name");
  }
  // Generation 2: the session is back — same id, name, history, fresh shell.
  {
    const h = await startWithConfig(d);
    ok(h.output().includes("restored 1 session(s)"), "persist: restore logged");
    const list = await listSessions(d);
    eq(list.length, 1, "persist: session restored in the list");
    eq(list[0].id, id, "persist: same id after restart");
    eq(list[0].user_name, "persisted name", "persist: user name restored");
    eq(list[0].alive, true, "persist: fresh shell is alive");

    const c = await wsConnect(d, `token=${d.token}&session=${id}`);
    eq(c.sessionMsg.user_name, "persisted name", "persist: hello carries restored name");
    const replayed = await waitFor(() => (c.output.includes("BT_PERSIST_MARKER_12345") ? c.output : null), 5000);
    ok(!!replayed, "persist: scrollback replayed on attach");
    ok(c.output.includes("session restored after restart"), "persist: restore marker replayed");

    // The restored shell actually works.
    sendInput(c, "echo BT_AFTER_RESTORE_678\r");
    const heard = await waitFor(async () => {
      const res = await req(d, "GET", `/api/transcript?session=${id}`, { token: d.token });
      const j = await res.json();
      return j.text && j.text.includes("BT_AFTER_RESTORE_678") ? j : null;
    });
    ok(!!heard, "persist: restored shell executes commands");

    // Kill it: no resurrection in generation 3.
    const res = await req(d, "DELETE", `/sessions/${id}`, { token: d.token });
    eq(res.status, 200, "persist: kill ok");
    c.ws.close();
    await stopChild(h);
  }
  // Generation 3: killed stays killed.
  {
    const h = await startWithConfig(d);
    const list = await listSessions(d);
    eq(list.length, 0, "persist: killed session is not resurrected");
    await stopChild(h);
    fs.rmSync(d.tmp, { recursive: true, force: true });
  }
}

// --- Exited sessions restore as exited ---------------------------------------------
async function exitedSuite() {
  const d = await makeConfigDir();
  let id;
  {
    const h = await startWithConfig(d);
    const c = await wsConnect(d, `token=${d.token}&session=new`);
    id = c.sessionMsg.id;
    sendInput(c, "echo BT_EXITED_42\r");
    await waitFor(async () => {
      const res = await req(d, "GET", `/api/transcript?session=${id}`, { token: d.token });
      const j = await res.json();
      return j.text && j.text.includes("BT_EXITED_42") ? j : null;
    });
    sendInput(c, "exit\r");
    const gone = await waitFor(async () => {
      const list = await listSessions(d);
      return list.length === 1 && list[0].alive === false ? list : null;
    });
    ok(!!gone, "exited: shell exit recorded before restart");
    c.ws.close();
    await stopChild(h);
  }
  {
    const h = await startWithConfig(d);
    const list = await listSessions(d);
    eq(list.length, 1, "exited: entry restored");
    eq(list[0].alive, false, "exited: restores as exited (no live shell)");
    const c = await wsConnect(d, `token=${d.token}&session=${id}`);
    const replayed = await waitFor(() => (c.output.includes("BT_EXITED_42") ? c.output : null), 5000);
    ok(!!replayed, "exited: scrollback still replayed");
    c.ws.close();
    await stopChild(h);
    fs.rmSync(d.tmp, { recursive: true, force: true });
  }
}

// --- Toggle off + corrupt file -------------------------------------------------------
async function toggleAndCorruptSuite() {
  // persist_sessions = false: nothing is written, nothing restored.
  const d = await makeConfigDir({ persist: false });
  {
    const h = await startWithConfig(d);
    const c = await wsConnect(d, `token=${d.token}&session=new`);
    ok(!!c.sessionMsg, "toggle: session created with persistence off");
    c.ws.close();
    await stopChild(h);
    ok(!fs.existsSync(d.storePath), "toggle: no sessions.json when disabled");
  }
  fs.rmSync(d.tmp, { recursive: true, force: true });

  // A corrupt sessions.json must not prevent startup.
  const d2 = await makeConfigDir();
  fs.writeFileSync(d2.storePath, "{ this is not json");
  {
    const h = await startWithConfig(d2);
    ok(h.output().includes("listening"), "corrupt: server starts despite a corrupt store");
    const list = await listSessions(d2);
    eq(list.length, 0, "corrupt: starts fresh with no sessions");
    await stopChild(h);
  }
  fs.rmSync(d2.tmp, { recursive: true, force: true });
}

// --- Corrupt store preservation + backup recovery (Issue #61) ------------------------
// A store that exists but cannot be loaded must survive the restart:
// the original bytes are quarantined BEFORE the first save can
// replace them, the previous generation (.bak) is restored instead,
// and the outcome is written to the persistent audit log — the only
// record a detached Windows start leaves behind.
async function corruptPreserveSuite() {
  // 1) Corrupt main, no backup: quarantined intact, server starts
  //    fresh, and creating a session does not destroy the evidence.
  const d = await makeConfigDir();
  const corruptBytes = Buffer.from('{"version":1,"sessions":[{"id":"deadbeef","name":"shell-1","scrollback":"QUJD', "utf8");
  fs.writeFileSync(d.storePath, corruptBytes);
  {
    const h = await startWithConfig(d);
    ok(h.output().includes("listening"), "preserve: server starts despite a corrupt store");
    const list = await listSessions(d);
    eq(list.length, 0, "preserve: no backup -> starts fresh");
    const q = fs.readdirSync(d.tmp).filter((n) => n.startsWith("sessions.json.corrupt-"));
    eq(q.length, 1, "preserve: corrupt store quarantined at startup");
    ok(fs.readFileSync(path.join(d.tmp, q[0])).equals(corruptBytes),
      "preserve: quarantine holds the original bytes");
    const c = await wsConnect(d, "token=" + d.token + "&session=new");
    ok(!!c.sessionMsg, "preserve: session created after quarantine");
    const saved = await waitFor(() => {
      try {
        const j = JSON.parse(fs.readFileSync(d.storePath, "utf8"));
        return j.sessions && j.sessions.length === 1 ? j : null;
      } catch (_) { return null; }
    });
    ok(!!saved, "preserve: new state saved to a fresh sessions.json");
    ok(fs.readFileSync(path.join(d.tmp, q[0])).equals(corruptBytes),
      "preserve: original bytes still intact after the first save (Issue #61)");
    const auditText = await waitFor(() => {
      try {
        const t = fs.readFileSync(path.join(d.tmp, "audit.log"), "utf8");
        return t.includes("session persistence") ? t : null;
      } catch (_) { return null; }
    });
    ok(!!auditText, "preserve: restore outcome written to audit.log");
    ok(auditText && auditText.includes("corrupt-"), "preserve: audit.log names the quarantine file");
    c.ws.close();
    await stopChild(h);
  }
  fs.rmSync(d.tmp, { recursive: true, force: true });

  // 2) Corrupt main WITH a healthy previous generation: the backup
  //    generation is restored, the corrupt bytes are quarantined.
  const d2 = await makeConfigDir();
  let gen1Id;
  {
    const h = await startWithConfig(d2);
    const c = await wsConnect(d2, "token=" + d2.token + "&session=new");
    gen1Id = c.sessionMsg.id;
    sendInput(c, "echo BT_BAK_61\r");
    await waitFor(async () => {
      const res = await req(d2, "GET", `/api/transcript?session=${gen1Id}`, { token: d2.token });
      const j = await res.json();
      return j.text && j.text.includes("BT_BAK_61") ? j : null;
    });
    c.ws.close();
    await stopChild(h);
    ok(fs.existsSync(d2.storePath + ".bak"), "preserve: generation 1 left a .bak behind");
  }
  const junk = Buffer.from("junk written over the store by something else", "utf8");
  fs.writeFileSync(d2.storePath, junk);
  {
    const h = await startWithConfig(d2);
    const list = await listSessions(d2);
    eq(list.length, 1, "preserve: backup generation restored when main is corrupt");
    eq(list[0] && list[0].id, gen1Id, "preserve: restored session keeps its id");
    const q = fs.readdirSync(d2.tmp).filter((n) => n.startsWith("sessions.json.corrupt-"));
    eq(q.length, 1, "preserve: corrupt main quarantined on the backup path too");
    ok(fs.readFileSync(path.join(d2.tmp, q[0])).equals(junk),
      "preserve: overwritten bytes preserved in quarantine");
    const auditText = await waitFor(() => {
      try {
        const t = fs.readFileSync(path.join(d2.tmp, "audit.log"), "utf8");
        return t.includes("sessions.json.bak") ? t : null;
      } catch (_) { return null; }
    });
    ok(!!auditText, "preserve: audit.log records the backup restore");
    await stopChild(h);
  }
  fs.rmSync(d2.tmp, { recursive: true, force: true });
}

// --- Restore marker after a dangling stream tail (Issue #53) -------------------------
// The persisted scrollback can end mid-sequence: a shell that was
// emitting an OSC title when the old server stopped leaves the
// stream inside an unterminated string sequence, and the fresh
// shell's prompt (plain text) is swallowed into it as well. The
// restore marker appended after such a tail must still RENDER for
// a client that attaches after the restart — being present in the
// raw replay bytes is not enough if the parser eats it.
async function danglingTailSuite() {
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const begin = html.indexOf("/* === TERM-CORE-BEGIN === */");
  const end = html.indexOf("/* === TERM-CORE-END === */");
  const TermCore = new Function(html.slice(begin, end) + "\nreturn TermCore;")();

  const d = await makeConfigDir();
  let id;
  {
    const h = await startWithConfig(d);
    const c = await wsConnect(d, `token=${d.token}&session=new`);
    id = c.sessionMsg.id;
    sendInput(c, "echo BT_DANGLING_53\r");
    const heard = await waitFor(async () => {
      const res = await req(d, "GET", `/api/transcript?session=${id}`, { token: d.token });
      const j = await res.json();
      return j.text && j.text.includes("BT_DANGLING_53") ? j : null;
    });
    ok(!!heard, "dangling: shell output reached the transcript");
    // Emit an OSC title sequence and never terminate it: the byte
    // stream the server persists now ends inside the sequence.
    sendInput(c, "printf '\\033]0;bt dangling title'\r");
    // The printf produces no transcript text; give the output a
    // moment to land in the scrollback before the stop snapshot.
    await sleep(1200);
    c.ws.close();
    await stopChild(h);
    const stored = JSON.parse(fs.readFileSync(d.storePath, "utf8"));
    const raw = Buffer.from(stored.sessions[0].scrollback, "base64").toString("utf8");
    ok(raw.includes("\x1b]0;bt dangling title"), "dangling: persisted stream ends inside the OSC");
    ok(!raw.includes("session restored after restart"), "dangling: no marker in the pre-restart stream");
  }
  {
    const h = await startWithConfig(d);
    const c = await wsConnect(d, `token=${d.token}&session=${id}`);
    const replayed = await waitFor(() => (c.output.includes("BT_DANGLING_53") ? c.output : null), 5000);
    ok(!!replayed, "dangling: scrollback replayed on attach");
    ok(c.output.includes("session restored after restart"), "dangling: marker present in the raw replay");
    // The acceptance that matters: rendered by the real terminal
    // core, the marker line is visible at the end of the restored
    // history — not swallowed by the dangling OSC.
    const t = new TermCore(80, 24);
    t.feed(c.output);
    const rendered = t.scrollbackText() + "\n" + t.screenText();
    ok(rendered.includes("session restored after restart"), "dangling: marker line renders for a late client (Issue #53)");
    c.ws.close();
    await stopChild(h);
    fs.rmSync(d.tmp, { recursive: true, force: true });
  }
}

// --- Restore marker vs the ConPTY resize repaint (Issue #53, recurrence) ------------
// PR #54 proved the marker RENDERS when a late client feeds the
// replay — but on the real Windows machine it still never appeared.
// The missing ingredients: the persisted history exceeds the 256KB
// cap, the stop is a hard kill (Stop-Process -Force: debounce saves
// only), and after the restart the attaching tab resizes the fresh
// shell's PTY from its 80x24 spawn size to the tab's real size.
// ConPTY answers a resize with a full-viewport repaint of the
// console's own screen, which overwrites whatever the replay left
// ON THE GRID — the history tail and the marker — while everything
// already in the client's scrollback survives. The fix: the server
// follows the replay of a restored session with a replay_end
// control message, and the client seals the replay into scrollback
// before live output (the repaint) lands. This suite pins the
// server half (hard-kill snapshot completeness + replay_end) and
// the client behavior end to end at the TermCore level.
async function repaintSuite() {
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const begin = html.indexOf("/* === TERM-CORE-BEGIN === */");
  const end = html.indexOf("/* === TERM-CORE-END === */");
  const TermCore = new Function(html.slice(begin, end) + "\nreturn TermCore;")();

  const d = await makeConfigDir();
  // A PS-flavored stream past the persist cap: an OSC title per
  // prompt block, sentinel lines, then the final commands.
  const blocks = [];
  for (let i = 0; i < 3200; i++) {
    blocks.push(`\x1b]0;powershell\x07line ${i} aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n`);
  }
  blocks.push("echo FINAL_CMD_A\r\nFINAL_CMD_A\r\n");
  blocks.push("echo FINAL_CMD_B\r\nFINAL_CMD_B\r\n");
  blocks.push("PS C:\\Users\\test> ");
  fs.writeFileSync(path.join(d.tmp, "stream.bin"), Buffer.from(blocks.join(""), "utf8"));
  fs.writeFileSync(path.join(d.tmp, "emit.js"), `
const fs = require("fs");
const buf = fs.readFileSync(process.argv[2]);
let i = 0;
const t = setInterval(() => {
  const slice = buf.subarray(i, i + 8192);
  i += slice.length;
  process.stdout.write(slice);
  if (i >= buf.length) clearInterval(t);
}, 20);
`);
  let id;
  {
    const h = await startWithConfig(d);
    const c = await wsConnect(d, `token=${d.token}&session=new`);
    id = c.sessionMsg.id;
    sendInput(c, `${process.execPath} emit.js stream.bin\r`);
    const heard = await waitFor(async () => {
      const res = await req(d, "GET", `/api/transcript?session=${id}`, { token: d.token });
      const j = await res.json();
      return j.text && j.text.includes("FINAL_CMD_B") ? j : null;
    }, 30000);
    ok(!!heard, "repaint: final commands reached the transcript");
    await sleep(1800); // let the 1s debounce save land
    c.ws.close();
    await hardStopChild(h);
    const stored = JSON.parse(fs.readFileSync(d.storePath, "utf8"));
    const raw = Buffer.from(stored.sessions[0].scrollback, "base64").toString("utf8");
    ok(raw.includes("FINAL_CMD_B"), "repaint: hard-kill snapshot keeps the final output (debounce save)");
    ok(raw.length > 200 * 1024, "repaint: persisted scrollback is at the cap scale");
  }
  {
    const h = await startWithConfig(d);
    // Attach with an event-recording client: the replay_end control
    // message must arrive, after the binary replay.
    const events = await new Promise((resolve) => {
      const ws = new WebSocket(`ws://127.0.0.1:${d.port}/ws?token=${d.token}&session=${id}`);
      const ev = [];
      ws.on("message", (data, isBinary) => {
        if (isBinary) { ev.push({ kind: "bin", text: data.toString("utf8") }); return; }
        try { ev.push({ kind: "msg", msg: JSON.parse(data.toString("utf8")) }); } catch (_) {}
      });
      ws.on("error", () => {});
      const deadline = setTimeout(() => { ws.close(); resolve(ev); }, 6000);
      const iv = setInterval(() => {
        if (ev.some((e) => e.kind === "msg" && e.msg.type === "replay_end")) {
          clearTimeout(deadline); clearInterval(iv);
          setTimeout(() => { ws.close(); resolve(ev); }, 300);
        }
      }, 25);
    });
    const binIdx = events.findIndex((e) => e.kind === "bin");
    const endIdx = events.findIndex((e) => e.kind === "msg" && e.msg.type === "replay_end");
    ok(binIdx >= 0, "repaint: replay binary sent on attach");
    ok(endIdx > binIdx, "repaint: replay_end follows the replay (Issue #53)");
    const endMsg = endIdx >= 0 ? events[endIdx].msg : {};
    eq(endMsg.restored, true, "repaint: replay_end marks the session restored");
    const replay = events.filter((e) => e.kind === "bin").map((e) => e.text).join("");
    ok(replay.includes("session restored after restart"), "repaint: marker present in the raw replay");

    // The client behavior, end to end at the TermCore level: feed
    // the replay, seal on replay_end, then the ConPTY repaint of
    // the fresh console (prompt + blanks over the whole viewport).
    const t = new TermCore(120, 40);
    t.feed(replay);
    eq(typeof t.sealScrollback, "function", "repaint: TermCore exposes sealScrollback");
    if (typeof t.sealScrollback === "function") {
      t.sealScrollback();
      let rp = "\x1b[?25l\x1b[H";
      for (let r = 0; r < 40; r++) {
        if (r === 0) rp += "PS C:\\Users\\test> ";
        rp += "\x1b[K";
        if (r < 39) rp += "\r\n";
      }
      rp += "\x1b[1;17H\x1b[?25h";
      t.feed(rp);
      const rendered = t.scrollbackText() + "\n" + t.screenText();
      ok(rendered.includes("session restored after restart"), "repaint: marker visible after seal + repaint (Issue #53)");
      ok(rendered.includes("FINAL_CMD_B"), "repaint: history tail visible after seal + repaint (Issue #53)");
    }

    // A fresh (non-restored) session gets no replay_end.
    const c2 = await wsConnect(d, `token=${d.token}&session=new`);
    await sleep(400);
    ok(!c2.messages.some((m) => m.type === "replay_end"), "repaint: no replay_end for a fresh session");
    c2.ws.close();
    await stopChild(h);
    fs.rmSync(d.tmp, { recursive: true, force: true });
  }
}

// --- Restore marker vs the fresh shell's startup clear (Issue #53, third round) ---
// The real machine's sessions.json (read directly, 2026-12-04)
// proved the save side complete — markers and every command ARE in
// the persisted stream. Its shape is the problem:
//   …history → boundary reset + marker → ESC[2J → fresh prompt…
// The [2J is the fresh shell's startup clear, captured into the
// stream at the PREVIOUS restore. A later replay feeds it mid-stream
// and TermCore erases the grid in place, vaporizing the screenful
// that holds the history tail and the previous marker — before the
// replay_end seal (rc.15) can run. This suite builds that exact
// shape with real server bytes across two hard-killed generations:
// era 1 runs PS-flavored history, era 2 (the restored shell) starts
// with a startup clear and runs more commands, era 3 attaches and
// its replay — driven through the client's queue path with the
// replay guard bracketed around it — must keep both markers and
// both eras' final commands.
async function markerClearSuite() {
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const tcBegin = html.indexOf("/* === TERM-CORE-BEGIN === */");
  const tcEnd = html.indexOf("/* === TERM-CORE-END === */");
  const TermCore = new Function(html.slice(tcBegin, tcEnd) + "\nreturn TermCore;")();
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const { SyncScan, planOutFeed } = new Function(html.slice(hBegin, hEnd) +
    "\nreturn { SyncScan, planOutFeed };")();

  // The client's flush loop, mirrored synchronously (as in
  // term-core §39): actions in stream order, text scanned / planned
  // / fed in slices.
  function driveQueue(t, chunks) {
    const scan = new SyncScan();
    const queue = [];
    let len = 0;
    for (const c of chunks) {
      if (typeof c === "string") { queue.push(c); len += c.length; scan.scan(c); }
      else queue.push(c);
    }
    const take = (n) => {
      let s = "";
      while (n > 0 && queue.length && typeof queue[0] === "string") {
        const h = queue[0];
        if (h.length <= n) { s += h; n -= h.length; queue.shift(); }
        else { s += h.slice(0, n); queue[0] = h.slice(n); n = 0; }
      }
      len -= s.length;
      return s;
    };
    for (;;) {
      while (queue.length && typeof queue[0] !== "string") {
        const a = queue.shift();
        if (a && typeof a.action === "function") a.action();
      }
      if (!len) break;
      let n = planOutFeed(len, scan.blocks, 64 * 1024, 64 * 1024);
      if (n <= 0) n = Math.min(len, 64 * 1024);
      const s = take(n);
      scan.consume(s.length);
      t.feed(s);
      if (!len && !queue.length) break;
    }
  }
  const markerCount = (s) => s.split("session restored after restart").length - 1;

  const d = await makeConfigDir();
  const era1 = [];
  for (let i = 0; i < 40; i++)
    era1.push(`\x1b]0;powershell\x07PS C:\\Users\\test> echo line-${i}\r\nline-${i} output\r\n`);
  era1.push("PS C:\\Users\\test> echo PREV_FINAL\r\nPREV_FINAL_CMD\r\nPS C:\\Users\\test> ");
  const era2 = [];
  era2.push("\x1b[2J\x1b[HPS C:\\Users\\test> echo POST\r\nPOST_RESTORE_CMD\r\n");
  for (let i = 0; i < 4; i++)
    era2.push(`PS C:\\Users\\test> echo post-${i}\r\npost-${i} output\r\n`);
  era2.push("PS C:\\Users\\test> echo POST_FINAL\r\nPOST_FINAL_CMD\r\nPS C:\\Users\\test> ");
  fs.writeFileSync(path.join(d.tmp, "era1.bin"), Buffer.from(era1.join(""), "utf8"));
  fs.writeFileSync(path.join(d.tmp, "era2.bin"), Buffer.from(era2.join(""), "utf8"));
  fs.writeFileSync(path.join(d.tmp, "emit.js"), `
const fs = require("fs");
const buf = fs.readFileSync(process.argv[2]);
let i = 0;
const t = setInterval(() => {
  const slice = buf.subarray(i, i + 8192);
  i += slice.length;
  process.stdout.write(slice);
  if (i >= buf.length) clearInterval(t);
}, 20);
`);
  const heardFrom = async (id, needle) => waitFor(async () => {
    const res = await req(d, "GET", `/api/transcript?session=${id}`, { token: d.token });
    const j = await res.json();
    return j.text && j.text.includes(needle) ? j : null;
  }, 30000);

  let id;
  { // Era 1: a fresh session runs the PS-flavored history.
    const h = await startWithConfig(d);
    const c = await wsConnect(d, `token=${d.token}&session=new`);
    id = c.sessionMsg.id;
    ok(!c.sessionMsg.restored, "clear: a fresh session's hello is not marked restored");
    sendInput(c, `${process.execPath} emit.js era1.bin\r`);
    ok(!!(await heardFrom(id, "PREV_FINAL_CMD")), "clear: era-1 final command reached the transcript");
    await sleep(1800); // debounce save
    c.ws.close();
    await hardStopChild(h);
  }
  { // Era 2: the restored shell starts with a startup clear.
    const h = await startWithConfig(d);
    const c = await wsConnect(d, `token=${d.token}&session=${id}`);
    eq(c.sessionMsg.restored, true, "clear: a restored session's hello marks the replay restored (Issue #53)");
    const sealed = await waitFor(() => c.messages.some((m) => m.type === "replay_end") || null, 5000);
    ok(!!sealed, "clear: first attach of the restore still gets replay_end");
    sendInput(c, `${process.execPath} emit.js era2.bin\r`);
    ok(!!(await heardFrom(id, "POST_FINAL_CMD")), "clear: era-2 final command reached the transcript");
    await sleep(1800);
    c.ws.close();
    await hardStopChild(h);
    // The persisted stream now has the real machine's shape: a
    // restore marker with the fresh shell's startup clear behind it.
    const stored = JSON.parse(fs.readFileSync(d.storePath, "utf8"));
    const raw = Buffer.from(stored.sessions[0].scrollback, "base64").toString("utf8");
    const mIdx = raw.indexOf("session restored after restart");
    ok(mIdx >= 0, "clear: persisted stream holds the era-1 restore marker");
    ok(raw.indexOf("\x1b[2J", mIdx) > mIdx, "clear: persisted stream holds a startup clear behind the marker");
    ok(raw.includes("POST_FINAL_CMD"), "clear: persisted stream holds era-2's final command");
  }
  { // Era 3: attach and drive the real replay through the queue.
    const h = await startWithConfig(d);
    const events = await new Promise((resolve) => {
      const ws = new WebSocket(`ws://127.0.0.1:${d.port}/ws?token=${d.token}&session=${id}`);
      const ev = [];
      ws.on("message", (data, isBinary) => {
        if (isBinary) { ev.push({ kind: "bin", text: data.toString("utf8") }); return; }
        try { ev.push({ kind: "msg", msg: JSON.parse(data.toString("utf8")) }); } catch (_) {}
      });
      ws.on("error", () => {});
      const deadline = setTimeout(() => { ws.close(); resolve(ev); }, 6000);
      const iv = setInterval(() => {
        if (ev.some((e) => e.kind === "bin")) {
          clearTimeout(deadline); clearInterval(iv);
          setTimeout(() => { ws.close(); resolve(ev); }, 300);
        }
      }, 25);
    });
    const hello = events.find((e) => e.kind === "msg" && e.msg.type === "session");
    ok(!!hello, "clear: era-3 attach got a session hello");
    eq(hello && hello.msg.restored, true, "clear: later attaches also mark the replay restored (Issue #53)");
    const replay = events.filter((e) => e.kind === "bin").map((e) => e.text).join("");
    eq(markerCount(replay), 2, "clear: the era-3 replay carries both restore markers");

    // rc.15 behavior on the real bytes (seal only): the mid-stream
    // clear takes the first marker and era 1's tail with it.
    {
      const t = new TermCore(80, 24);
      driveQueue(t, [replay, { action: () => t.sealScrollback() }]);
      const all = t.scrollbackText() + "\n" + t.screenText();
      eq(markerCount(all), 1, "clear: unguarded real replay keeps only the tail marker (Issue #53 bug)");
      ok(!all.includes("PREV_FINAL_CMD"), "clear: unguarded real replay loses era 1's tail (Issue #53 bug)");
    }
    // The fix: guard bracketed around the replay, seal at the end,
    // then the ConPTY repaint — everything survives.
    {
      const t = new TermCore(80, 24);
      driveQueue(t, [
        { action: () => { t.replayGuard = true; } },
        replay,
        { action: () => { t.replayGuard = false; } },
        { action: () => t.sealScrollback() },
      ]);
      let rp = "\x1b[?25l\x1b[H";
      for (let r = 0; r < 24; r++) {
        if (r === 0) rp += "PS C:\\Users\\test> ";
        rp += "\x1b[K";
        if (r < 23) rp += "\r\n";
      }
      rp += "\x1b[1;17H\x1b[?25h";
      t.feed(rp);
      const all = t.scrollbackText() + "\n" + t.screenText();
      eq(markerCount(all), 2, "clear: guarded real replay keeps both markers (Issue #53)");
      ok(all.includes("PREV_FINAL_CMD"), "clear: guarded real replay keeps era 1's tail (Issue #53)");
      ok(all.includes("POST_FINAL_CMD"), "clear: guarded real replay keeps era 2's tail (Issue #53)");
    }
    await stopChild(h);
    fs.rmSync(d.tmp, { recursive: true, force: true });
  }
}

// --- Machine label in the session hello (Issue #57) ------------------------------
async function machineLabelSuite() {
  // Configured label: the hello carries it verbatim.
  {
    const d = await makeConfigDir({ machineLabel: "test-box" });
    const h = await startWithConfig(d);
    try {
      const c = await wsConnect(d, "token=" + d.token + "&session=new");
      eq(c.sessionMsg.machine, "test-box", "machine: hello carries the configured machine_label");
      c.ws.close();
    } finally {
      await stopChild(h);
      fs.rmSync(d.tmp, { recursive: true, force: true });
    }
  }
  // No label configured: the hello falls back to the OS hostname.
  {
    const d = await makeConfigDir();
    const h = await startWithConfig(d);
    try {
      const c = await wsConnect(d, "token=" + d.token + "&session=new");
      eq(c.sessionMsg.machine, os.hostname(), "machine: hello defaults to the hostname");
      c.ws.close();
    } finally {
      await stopChild(h);
      fs.rmSync(d.tmp, { recursive: true, force: true });
    }
  }
}

// --- Restore marker starts on its own line (Issue #59) ------------------------------
// A snapshot can catch the shell mid-echo: the persisted stream
// ends on a half-typed input line, with no trailing newline. The
// restore marker opens with the boundary reset, which homes the
// cursor, so without help the marker is written over that line's
// row and its leftover tail stays glued behind the marker text
// (observed on the real machine, rc.16:
// "--- session restored ... ended ---6.ps1'Stop-Transcript'").
// The assembly must insert a CRLF BEFORE the boundary when the
// saved stream does not end in a newline — and must NOT add one
// when it does (no extra blank line). Both fixtures drive the real
// server: an emitter process writes exact bytes into the session
// and stays in the foreground, so the persisted tail is exact.
async function markerOwnLineSuite() {
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const begin = html.indexOf("/* === TERM-CORE-BEGIN === */");
  const end = html.indexOf("/* === TERM-CORE-END === */");
  const TermCore = new Function(html.slice(begin, end) + "\nreturn TermCore;")();

  const emitSrc = `
const fs = require("fs");
process.stdout.write(fs.readFileSync(process.argv[2]));
setInterval(() => {}, 1000);
setTimeout(() => process.exit(0), 15000);
`;

  async function era1(d, streamFile, sentinel) {
    const h = await startWithConfig(d);
    const c = await wsConnect(d, "token=" + d.token + "&session=new");
    const id = c.sessionMsg.id;
    sendInput(c, `${process.execPath} emit.js ${streamFile}\r`);
    const heard = await waitFor(async () => {
      const res = await req(d, "GET", `/api/transcript?session=${id}`, { token: d.token });
      const j = await res.json();
      return j.text && j.text.includes(sentinel) ? j : null;
    });
    ok(!!heard, `ownline: era-1 stream reached the transcript (${sentinel})`);
    await sleep(1200); // let the debounce save land
    c.ws.close();
    await stopChild(h);
    const stored = JSON.parse(fs.readFileSync(d.storePath, "utf8"));
    return { id, raw: Buffer.from(stored.sessions[0].scrollback, "base64").toString("utf8") };
  }

  // Fixture A: the saved stream ends mid-line (input echo cut off).
  {
    const d = await makeConfigDir();
    fs.writeFileSync(path.join(d.tmp, "emit.js"), emitSrc);
    const partial = "PS C:\\Users\\test> Add-Content update-rc16.ps1 'Stop-Transcr";
    // The emitter writes bare \n, like a real program; the PTY's
    // ONLCR turns it into \r\n on the wire.
    fs.writeFileSync(path.join(d.tmp, "streamA.bin"),
      Buffer.from("BT_MIDLINE_HEAD\n" + partial, "utf8"));
    const { id, raw } = await era1(d, "streamA.bin", "Stop-Transcr");
    ok(raw.endsWith(partial), "ownline: persisted stream ends on the half-typed line (Issue #59)");
    ok(raw.charCodeAt(raw.length - 1) !== 0x0a, "ownline: persisted tail is not newline-terminated (Issue #59)");

    const h = await startWithConfig(d);
    const c = await wsConnect(d, `token=${d.token}&session=${id}`);
    const replayed = await waitFor(() => (c.output.includes("session restored after restart") ? c.output : null), 5000);
    ok(!!replayed, "ownline: marker present in the raw replay (Issue #59)");
    // The assembly-level guarantee: a CRLF sits between the saved
    // tail and the boundary reset (BEL + ST open the boundary).
    ok(c.output.includes(partial + "\r\n\x07\x1b\\"),
      "ownline: CRLF inserted before the boundary for a mid-line tail (Issue #59)");
    // And it renders as its own line: the marker line holds nothing
    // else, and the half-typed line survives on a line of its own.
    const t = new TermCore(120, 24);
    t.feed(c.output);
    const lines = (t.scrollbackText() + "\n" + t.screenText()).split("\n");
    const markerLine = lines.find((l) => l.includes("session restored after restart"));
    ok(!!markerLine, "ownline: marker renders (Issue #59)");
    eq(markerLine && markerLine.trim(),
      "--- session restored after restart; the previous shell and its programs ended ---",
      "ownline: marker is a line of its own, nothing glued to it (Issue #59)");
    ok(!lines.some((l) => l.includes("session restored") && l.includes("Stop-Transcr")),
      "ownline: no line glues the marker to the input tail (Issue #59)");
    ok(lines.some((l) => l.includes("Stop-Transcr") && !l.includes("session restored")),
      "ownline: the half-typed line survives on its own line (Issue #59)");
    c.ws.close();
    await stopChild(h);
    fs.rmSync(d.tmp, { recursive: true, force: true });
  }

  // Fixture B: the saved stream ends with a newline — the assembly
  // must add nothing, so no extra blank line appears.
  {
    const d = await makeConfigDir();
    fs.writeFileSync(path.join(d.tmp, "emit.js"), emitSrc);
    fs.writeFileSync(path.join(d.tmp, "streamB.bin"),
      Buffer.from("BT_CLEAN_HEAD\nBT_CLEAN_TAIL\n", "utf8"));
    const { id, raw } = await era1(d, "streamB.bin", "BT_CLEAN_TAIL");
    ok(raw.endsWith("BT_CLEAN_TAIL\r\n"), "ownline: persisted stream ends with a newline (Issue #59)");

    const h = await startWithConfig(d);
    const c = await wsConnect(d, `token=${d.token}&session=${id}`);
    const replayed = await waitFor(() => (c.output.includes("session restored after restart") ? c.output : null), 5000);
    ok(!!replayed, "ownline: marker present in the raw replay for a clean tail (Issue #59)");
    ok(c.output.includes("BT_CLEAN_TAIL\r\n\x07\x1b\\"),
      "ownline: boundary follows the saved newline directly (Issue #59)");
    ok(!c.output.includes("BT_CLEAN_TAIL\r\n\r\n\x07"),
      "ownline: no extra CRLF inserted for a newline-terminated tail (Issue #59)");
    const t = new TermCore(120, 24);
    t.feed(c.output);
    const rendered = t.scrollbackText() + "\n" + t.screenText();
    ok(rendered.includes("session restored after restart"),
      "ownline: marker renders for a clean tail (Issue #59)");
    c.ws.close();
    await stopChild(h);
    fs.rmSync(d.tmp, { recursive: true, force: true });
  }
}

(async () => {
  // These suites spawn real POSIX shells (/bin/sh) in a child server —
  // same convention as the other integration suites (server-api,
  // session-features): POSIX only. The store unit tests in
  // session-store.test.js cover the cross-platform logic.
  if (process.platform === "win32") {
    console.log("SKIP: session persistence integration (posix only)");
    console.log("\nALL PASS");
    return;
  }
  await renameSuite();
  await machineLabelSuite();
  await persistenceSuite();
  await exitedSuite();
  await danglingTailSuite();
  await repaintSuite();
  await markerClearSuite();
  await markerOwnLineSuite();
  await toggleAndCorruptSuite();
  await corruptPreserveSuite();
  console.log(failures === 0 ? "\nALL PASS" : `\n${failures} FAILURE(S)`);
  process.exit(failures === 0 ? 0 : 1);
})().catch((e) => {
  console.error("SUITE ERROR:", e && e.stack ? e.stack : e);
  process.exit(1);
});

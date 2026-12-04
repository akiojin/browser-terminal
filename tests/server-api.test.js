// Integration tests for src/server.js: the real server as a child
// process, exercised over HTTP and WebSocket. Covers the routes and
// the WS protocol end to end, with an emphasis on the irregular
// inputs the handlers defend against (bad tokens, unknown sessions,
// malformed JSON, invalid resizes, oversized bodies, double kills,
// operations on exited sessions).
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

async function startServer({ config = {}, configText = null, env = {}, args = null } = {}) {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-server-api-"));
  const port = await freePort();
  const token = "server-api-token";
  const cfgPath = path.join(tmp, "config.toml");
  if (configText !== null) {
    fs.writeFileSync(cfgPath, configText);
  } else if (config !== null) {
    const lines = [
      `port = ${port}`,
      `token = "${token}"`,
      `bind = "127.0.0.1"`,
      `api_enabled = ${config.api !== false}`,
      `tray_enabled = false`,
      `shell = "/bin/sh"`,
    ];
    if (config.scrollback) lines.push(`scrollback_bytes = ${config.scrollback}`);
    if (config.auditLog) lines.push(`audit_log = "${config.auditLog}"`);
    fs.writeFileSync(cfgPath, lines.join("\n") + "\n");
  }
  const childEnv = { ...process.env, HOME: tmp, BT_NO_TRAY: "1", ...env };
  delete childEnv.DISPLAY;
  const child = spawn(process.execPath,
    [path.join(__dirname, "..", "src", "server.js"), ...(args || ["--config", cfgPath])],
    { env: childEnv, cwd: tmp, stdio: ["ignore", "pipe", "pipe"] });
  let out = "";
  child.stdout.on("data", (d) => { out += d; });
  child.stderr.on("data", (d) => { out += d; });
  const exited = new Promise((r) => child.on("exit", (code, signal) => r({ code, signal })));
  const deadline = Date.now() + 15000;
  while (!out.includes("listening") && child.exitCode === null && Date.now() < deadline) {
    await sleep(50);
  }
  return { tmp, port, token, cfgPath, child, exited, output: () => out };
}

async function stopServer(s, signal = "SIGTERM") {
  // SIGTERM, not SIGKILL: the server exits 0 through its handler,
  // which is also what lets V8 write the child's coverage data.
  try { s.child.kill(signal); } catch (_) {}
  const done = await Promise.race([s.exited, sleep(3000)]);
  if (!done) {
    try { s.child.kill("SIGKILL"); } catch (_) {}
    await Promise.race([s.exited, sleep(2000)]);
  }
  fs.rmSync(s.tmp, { recursive: true, force: true });
}

function req(s, method, p, { token, body, headers = {} } = {}) {
  return fetch(`http://127.0.0.1:${s.port}${p}`, {
    method,
    headers: {
      ...(token !== undefined ? { Authorization: `Bearer ${token}` } : {}),
      ...(body !== undefined ? { "Content-Type": "application/json" } : {}),
      ...headers,
    },
    body: body !== undefined ? (typeof body === "string" ? body : JSON.stringify(body)) : undefined,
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

// Minimal WS client harness: collects text messages (parsed) and
// binary output into one growing string.
function wsConnect(s, query) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(`ws://127.0.0.1:${s.port}/ws?${query}`);
    const client = {
      ws,
      messages: [],
      output: "",
      closed: false,
      sessionMsg: null,
    };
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

async function mainSuite() {
  const s = await startServer();
  try {
    ok(s.output().includes("listening"), "main: server listening");
    ok(s.output().includes("pty spawn self-check: ok"), "main: pty self-check passed");
    ok(s.output().includes("agent API: enabled"), "main: api enabled announced");

    // --- HTTP gate and UI ------------------------------------------------
    let res = await req(s, "GET", "/");
    eq(res.status, 401, "http: / without token -> 401");
    const gate = await res.text();
    ok(gate.includes("Access token required."), "http: gate form shown without token");
    ok(!gate.includes('name="perf"'), "http: gate without perf has no hidden perf field");
    res = await req(s, "GET", "/?perf=1");
    eq(res.status, 401, "http: /?perf=1 without token -> 401");
    ok((await res.text()).includes('<input type="hidden" name="perf" value="1">'),
       "http: gate carries perf=1 as a hidden field");
    res = await req(s, "GET", "/", { token: "wrong-token" });
    eq(res.status, 401, "http: / with wrong token -> 401");
    res = await req(s, "GET", "/", { token: s.token });
    eq(res.status, 200, "http: / with Bearer token -> 200");
    ok((await res.text()).includes("browser-terminal"), "http: UI html served");
    res = await fetch(`http://127.0.0.1:${s.port}/`, { headers: { Authorization: s.token } });
    eq(res.status, 200, "http: raw Authorization token (no Bearer) accepted");
    res = await fetch(`http://127.0.0.1:${s.port}/?token=${s.token}`);
    eq(res.status, 200, "http: query token accepted");

    // --- /sessions and /version -------------------------------------------
    res = await req(s, "GET", "/sessions");
    eq(res.status, 401, "http: /sessions without token -> 401");
    res = await req(s, "GET", "/sessions", { token: s.token });
    eq(res.status, 200, "http: /sessions with token -> 200");
    deepEqSafe(await res.json(), [], "http: no sessions yet");
    res = await req(s, "GET", "/version");
    eq(res.status, 401, "http: /version without token -> 401");
    res = await req(s, "GET", "/version", { token: s.token });
    eq(res.status, 200, "http: /version with token -> 200");
    const versionBody = await res.json();
    eq(versionBody.version, JSON.parse(fs.readFileSync(path.join(__dirname, "..", "package.json"), "utf8")).version,
       "http: /version reports the package version");
    // Issue #68: the update worker's restart checks compare the
    // answering PID across two checks, so /version carries it.
    eq(versionBody.pid, s.child.pid, "http: /version reports the serving process's pid (Issue #68)");

    // --- Unknown routes / wrong methods ------------------------------------
    res = await req(s, "GET", "/no-such-path", { token: s.token });
    eq(res.status, 404, "http: unknown path -> 404");
    res = await req(s, "POST", "/sessions", { token: s.token, body: {} });
    eq(res.status, 404, "http: POST /sessions (wrong method) -> 404");
    res = await req(s, "PUT", "/", { token: s.token });
    eq(res.status, 404, "http: PUT / -> 404");

    // --- DELETE /sessions/:id irregulars ------------------------------------
    res = await req(s, "DELETE", "/sessions/deadbeef");
    eq(res.status, 401, "kill: without token -> 401");
    res = await req(s, "DELETE", "/sessions/deadbeef", { token: s.token });
    eq(res.status, 404, "kill: unknown id -> 404");

    // --- /perf irregulars -----------------------------------------------------
    res = await req(s, "POST", "/perf", { token: s.token, body: "x".repeat(70 * 1024) });
    eq(res.status, 413, "perf: declared body over 64KiB -> 413");
    res = await req(s, "POST", "/perf", { token: s.token, body: "[1,2,3]" });
    eq(res.status, 400, "perf: array body -> 400");
    res = await req(s, "POST", "/perf", { token: s.token, body: "42" });
    eq(res.status, 400, "perf: scalar body -> 400");
    res = await req(s, "POST", "/perf", { token: s.token, body: { kind: "bt-perf", n: 1 } });
    eq(res.status, 200, "perf: object body -> 200");
    const perfLog = fs.readFileSync(path.join(s.tmp, "perf.log"), "utf8").trim().split("\n");
    eq(perfLog.length, 1, "perf: exactly one line appended");
    eq(JSON.parse(perfLog[0]).kind, "bt-perf", "perf: line preserves the body");

    // --- Agent API ------------------------------------------------------------
    res = await req(s, "GET", "/api/sessions");
    eq(res.status, 401, "api: list without token -> 401");
    res = await req(s, "POST", "/api/sessions", { body: "{broken json" });
    eq(res.status, 400, "api: create with invalid JSON -> 400 (before auth)");
    res = await req(s, "POST", "/api/sessions", { body: { token: "nope" } });
    eq(res.status, 401, "api: create with wrong token -> 401");
    res = await req(s, "POST", "/api/sessions", { body: { token: s.token, name: "api-one" } });
    eq(res.status, 200, "api: create -> 200");
    const created = await res.json();
    eq(created.name, "api-one", "api: created session carries the name");
    eq(created.alive, true, "api: created session is alive");
    const sid = created.id;

    res = await req(s, "POST", "/api/sessions", { body: { token: s.token } });
    eq(res.status, 200, "api: create without name -> 200");
    const created2 = await res.json();
    ok(/^shell-\d+$/.test(created2.name), "api: default name is shell-N");

    res = await req(s, "GET", "/api/sessions", { token: s.token });
    eq(res.status, 200, "api: list with token -> 200");
    const apiList = await res.json();
    ok(apiList.some((x) => x.id === sid) && apiList.some((x) => x.id === created2.id),
       "api: list contains the created sessions");

    res = await req(s, "POST", "/api/exec", { body: { token: s.token, session: "deadbeef", command: "true" } });
    eq(res.status, 404, "api: exec on unknown session -> 404");
    res = await req(s, "POST", "/api/exec", { body: { token: s.token, command: "true" } });
    eq(res.status, 404, "api: exec without session id -> 404");
    res = await req(s, "POST", "/api/exec", { body: "{broken" });
    eq(res.status, 400, "api: exec with invalid JSON -> 400");
    res = await req(s, "POST", "/api/exec", { body: { token: s.token, session: sid, command: "echo hello-bt-exec" } });
    eq(res.status, 200, "api: exec -> 200");
    eq((await res.json()).ok, true, "api: exec ok flag");

    const transcript = async (qs) => {
      const r = await req(s, "GET", `/api/transcript?${qs}`, {});
      return r;
    };
    res = await transcript(`session=${sid}&token=${s.token}`);
    eq(res.status, 200, "api: transcript -> 200");
    let t = await res.json();
    ok(await waitFor(async () => {
      const r = await transcript(`session=${sid}&token=${s.token}`);
      const j = await r.json();
      return j.text.includes("hello-bt-exec") ? j : null;
    }), "api: transcript eventually contains the exec output");
    res = await transcript(`session=${sid}&token=${s.token}&since=999999`);
    eq((await res.json()).text, "", "api: transcript since beyond seq -> empty text");
    res = await transcript(`session=deadbeef&token=${s.token}`);
    eq(res.status, 404, "api: transcript unknown session -> 404");
    res = await transcript(`token=${s.token}`);
    eq(res.status, 404, "api: transcript without session -> 404");
    res = await transcript(`session=${sid}`);
    eq(res.status, 401, "api: transcript without token -> 401");

    // ANSI sequences are stripped from the transcript.
    await req(s, "POST", "/api/exec", { body: { token: s.token, session: sid, command: "printf '\\033[31mREDWORD\\033[0m\\n'" } });
    const stripped = await waitFor(async () => {
      const r = await transcript(`session=${sid}&token=${s.token}`);
      const j = await r.json();
      return j.text.includes("REDWORD") ? j : null;
    });
    ok(stripped && !stripped.text.includes("\x1b"), "api: transcript strips ANSI escapes");

    // stripAnsi: OSC with ST terminator, charset designations and a
    // bare ESC+char all vanish; the plain letters survive in order.
    await req(s, "POST", "/api/exec", { body: { token: s.token, session: sid, command: "printf 'X\\033]0;title\\033\\\\Y\\033(BZ\\033cW\\n'" } });
    const families = await waitFor(async () => {
      const r = await transcript(`session=${sid}&token=${s.token}`);
      const j = await r.json();
      return j.text.includes("XYZW") ? j : null;
    });
    ok(families, "api: transcript strips OSC-ST, charset and ESC-char sequences");

    // cwd follows the shell (Linux /proc readback; macOS lsof, where
    // /tmp resolves to /private/tmp).
    const expectedCwd = process.platform === "darwin" ? "/private/tmp" : "/tmp";
    await req(s, "POST", "/api/exec", { body: { token: s.token, session: sid, command: "cd /tmp" } });
    const cwdSeen = await waitFor(async () => {
      const r = await req(s, "GET", "/sessions", { token: s.token });
      const list = await r.json();
      const mine = list.find((x) => x.id === sid);
      return mine && mine.cwd === expectedCwd ? mine : null;
    });
    ok(cwdSeen, "sessions: cwd follows cd via OS readback");

    // OSC 7 in the output updates the cwd and notifies WS clients.
    // (On Linux the /sessions list shows the /proc cwd, which wins on
    // the next read; the OSC 7 update itself is observed as the cwd
    // control message pushed to attached clients.)
    const cOsc = await wsConnect(s, `token=${s.token}&session=${sid}`);
    await req(s, "POST", "/api/exec", { body: { token: s.token, session: sid, command: "printf '\\033]7;file://localhost/usr\\007'" } });
    const oscSeen = await waitFor(() => cOsc.messages.find((m) => m.type === "cwd" && m.cwd === "/usr") || null);
    ok(oscSeen, "sessions: OSC 7 pushes a cwd update to attached clients");
    cOsc.ws.close();

    // Exited session: exec -> 410, kill still works once, then 404.
    res = await req(s, "POST", "/api/sessions", { body: { token: s.token, name: "short-lived" } });
    const shortId = (await res.json()).id;
    await req(s, "POST", "/api/exec", { body: { token: s.token, session: shortId, command: "exit" } });
    const exitedSeen = await waitFor(async () => {
      const r = await req(s, "GET", "/sessions", { token: s.token });
      const list = await r.json();
      const mine = list.find((x) => x.id === shortId);
      return mine && mine.alive === false ? mine : null;
    });
    ok(exitedSeen, "sessions: exited shell reported alive=false");
    res = await req(s, "POST", "/api/exec", { body: { token: s.token, session: shortId, command: "true" } });
    eq(res.status, 410, "api: exec on exited session -> 410");
    res = await req(s, "DELETE", `/sessions/${shortId}`, { token: s.token });
    eq(res.status, 200, "kill: exited session can be destroyed");
    res = await req(s, "DELETE", `/sessions/${shortId}`, { token: s.token });
    eq(res.status, 404, "kill: second kill of the same id -> 404");

    // --- WebSocket --------------------------------------------------------------
    // Upgrade to a non-/ws path is destroyed.
    {
      const bad = new WebSocket(`ws://127.0.0.1:${s.port}/nope?token=${s.token}`);
      const outcome = await new Promise((resolve) => {
        bad.on("open", () => resolve("open"));
        bad.on("error", () => resolve("error"));
        setTimeout(() => resolve("timeout"), 3000);
      });
      ok(outcome !== "open", "ws: upgrade to unknown path never opens");
      try { bad.terminate(); } catch (_) {}
    }
    // Upgrade without a token gets a 401 and no socket.
    {
      const noAuth = new WebSocket(`ws://127.0.0.1:${s.port}/ws?session=new`);
      const outcome = await new Promise((resolve) => {
        noAuth.on("open", () => resolve("open"));
        noAuth.on("error", (e) => resolve(/401/.test(e.message) ? "401" : "error"));
        setTimeout(() => resolve("timeout"), 3000);
      });
      eq(outcome, "401", "ws: upgrade without token -> 401");
      try { noAuth.terminate(); } catch (_) {}
    }

    const c1 = await wsConnect(s, `token=${s.token}&session=new`);
    ok(c1.sessionMsg, "ws: new session announced");
    ok(/^shell-\d+$/.test(c1.sessionMsg.name), "ws: new session gets a shell-N name");
    const wsId = c1.sessionMsg.id;

    c1.ws.send(JSON.stringify({ type: "input", data: "echo ws-json-input\r" }));
    ok(await waitFor(() => c1.output.includes("ws-json-input") || null), "ws: JSON input reaches the shell");
    c1.ws.send("echo ws-plain-text\r");
    ok(await waitFor(() => c1.output.includes("ws-plain-text") || null), "ws: plain text frame is raw input");
    c1.ws.send(Buffer.from("echo ws-binary\r"));
    ok(await waitFor(() => c1.output.includes("ws-binary") || null), "ws: binary frame is raw input");

    // Malformed JSON and typeless JSON are treated as plain input;
    // the connection must survive both.
    c1.ws.send("{not json at all");
    c1.ws.send(JSON.stringify({ nope: true }));
    c1.ws.send(JSON.stringify({ type: "input", data: 42 }));
    c1.ws.send(JSON.stringify({ type: "input" }));
    c1.ws.send(JSON.stringify({ type: "mystery", data: "x" }));
    c1.ws.send("echo ws-after-garbage\r");
    ok(await waitFor(() => c1.output.includes("ws-after-garbage") || null), "ws: connection survives malformed frames");

    // Resize: a valid resize applies; irregular ones are ignored.
    c1.ws.send(JSON.stringify({ type: "resize", rows: 40, cols: 120 }));
    await sleep(300);
    c1.ws.send("stty size\r");
    ok(await waitFor(() => /40 120/.test(c1.output) || null), "ws: valid resize applies (stty size 40 120)");
    c1.ws.send(JSON.stringify({ type: "resize", rows: -5, cols: 0 }));
    c1.ws.send(JSON.stringify({ type: "resize", rows: "abc", cols: null }));
    c1.ws.send(JSON.stringify({ type: "resize" }));
    c1.ws.send("stty size\r");
    await sleep(500);
    const sizeLines = c1.output.match(/40 120/g) || [];
    ok(sizeLines.length >= 2, "ws: irregular resizes ignored, size unchanged");

    // Backspace editing is reflected in the audit line buffer; the
    // completed line lands in audit.log.
    c1.ws.send("echo audit-me-now\r");
    ok(await waitFor(() => c1.output.includes("audit-me-now") || null), "ws: line for audit produced output");

    // Backspace edits the pending line before it runs: typed as
    // "echo abc<DEL><DEL>Z", the executed command is "echo aZ" and its
    // stdout is the clean "aZ" on any shell (the raw echo-back of the
    // editing itself is line-editor specific, so assert on stdout).
    c1.ws.send("echo abc\x7f\x7fZ\r");
    ok(await waitFor(() => c1.output.includes("\naZ") || c1.output.includes("aZ\r") || null), "ws: backspace-edited line reaches the shell");

    // An abruptly terminated client exercises the server-side
    // error/close cleanup without disturbing other sessions.
    const cErr = await wsConnect(s, `token=${s.token}&session=new`);
    cErr.ws.terminate();
    await sleep(300);
    res = await req(s, "GET", "/version", { token: s.token });
    eq(res.status, 200, "ws: server unaffected by abrupt client termination");

    // Attach a second client to the same session: same id, and it
    // receives the scrollback replay plus live output.
    const c2 = await wsConnect(s, `token=${s.token}&session=${wsId}`);
    ok(c2.sessionMsg && c2.sessionMsg.id === wsId, "ws: second client attaches to the same session");
    ok(await waitFor(() => c2.output.includes("ws-json-input") || null, 5000), "ws: attach replays scrollback");
    c1.ws.send("echo both-clients\r");
    ok(await waitFor(() => c2.output.includes("both-clients") || null), "ws: live output fans out to both clients");

    // Attaching to an unknown session id is a coded error + close.
    const cBad = await wsConnect(s, `token=${s.token}&session=deadbeef`);
    const errMsg = cBad.messages.find((m) => m.type === "error");
    ok(errMsg && errMsg.code === "no_such_session", "ws: unknown session -> no_such_session error");
    ok(await waitFor(() => cBad.closed || null, 3000), "ws: unknown session socket closes");

    // Named session via WS, and an empty session param creates fresh.
    const cNamed = await wsConnect(s, `token=${s.token}&session=new&name=ws-named`);
    eq(cNamed.sessionMsg && cNamed.sessionMsg.name, "ws-named", "ws: name param honoured");
    const cEmpty = await wsConnect(s, `token=${s.token}&session=`);
    ok(cEmpty.sessionMsg && cEmpty.sessionMsg.id !== wsId, "ws: empty session param creates a new session");
    cNamed.ws.close(); cEmpty.ws.close();

    // A very large input frame does not wedge the server.
    c1.ws.send("echo " + "y".repeat(20000) + "\r");
    ok(await waitFor(() => c1.output.includes("yyyy") || null), "ws: 20KB input frame processed");
    res = await req(s, "GET", "/version", { token: s.token });
    eq(res.status, 200, "ws: server still responsive after large input");

    // Killing a session closes its attached sockets.
    res = await req(s, "DELETE", `/sessions/${wsId}`, { token: s.token });
    eq(res.status, 200, "kill: live session destroyed");
    ok(await waitFor(() => c1.closed || null, 5000), "ws: attached socket closed on kill");
    c2.ws.close();

    // Input sent to a session whose shell just exited is dropped
    // quietly; the server stays responsive throughout.
    const cExit = await wsConnect(s, `token=${s.token}&session=new`);
    const exitId = cExit.sessionMsg.id;
    cExit.ws.send("exit\r");
    const gone = await waitFor(async () => {
      const r = await req(s, "GET", "/sessions", { token: s.token });
      const list = await r.json();
      const mine = list.find((x) => x.id === exitId);
      return mine && mine.alive === false ? mine : null;
    });
    ok(gone, "ws: shell exit observed");
    cExit.ws.send(JSON.stringify({ type: "input", data: "echo too-late\r" }));
    cExit.ws.send(JSON.stringify({ type: "resize", rows: 10, cols: 10 }));
    cExit.ws.send(Buffer.from("echo too-late-bin\r"));
    await sleep(400);
    res = await req(s, "GET", "/version", { token: s.token });
    eq(res.status, 200, "ws: post-exit input barrage leaves the server responsive");
    cExit.ws.close();

    // Audit log captured both API and WS lines.
    const auditText = await waitFor(() => {
      try {
        const text = fs.readFileSync(path.join(s.tmp, "audit.log"), "utf8");
        return text.includes("hello-bt-exec") && text.includes("audit-me-now") ? text : null;
      } catch (_) { return null; }
    });
    ok(auditText, "audit: api and ws lines recorded in audit.log");
  } finally {
    await stopServer(s);
  }
}

function deepEqSafe(actual, expected, name) { eq(JSON.stringify(actual), JSON.stringify(expected), name); }

async function apiDisabledSuite() {
  const s = await startServer({ config: { api: false } });
  try {
    let res = await req(s, "GET", "/api/sessions", { token: s.token });
    eq(res.status, 404, "api disabled: list -> 404 even with token");
    res = await req(s, "POST", "/api/sessions", { body: { token: s.token } });
    eq(res.status, 404, "api disabled: create -> 404");
    res = await req(s, "POST", "/api/exec", { body: { token: s.token, session: "x", command: "true" } });
    eq(res.status, 404, "api disabled: exec -> 404");
    res = await req(s, "GET", "/sessions", { token: s.token });
    eq(res.status, 200, "api disabled: UI sessions route still works");
  } finally {
    await stopServer(s);
  }
}

async function configSuites() {
  // Fresh start with no config file: one is created with a generated
  // token, mode 0600, and the server serves with it.
  {
    const s = await startServer({ config: null });
    try {
      ok(s.output().includes("created config at"), "config: missing config is created");
      const text = fs.readFileSync(s.cfgPath, "utf8");
      const token = /token = "([0-9a-f]+)"/.exec(text)[1];
      ok(token.length >= 32, "config: generated token present");
      eq(fs.statSync(s.cfgPath).mode & 0o777, 0o600, "config: created with mode 0600");
      // The created config uses the default port; take it from the
      // startup log line.
      const m = /127\.0\.0\.1:(\d+)/.exec(s.output());
      const res = await fetch(`http://127.0.0.1:${m[1]}/version?token=${token}`);
      eq(res.status, 200, "config: created config's token authorizes");
    } finally {
      await stopServer(s);
    }
  }
  // Invalid TOML -> exit 1 with a diagnosable message.
  {
    const s = await startServer({ configText: "this is = = not toml =\n" });
    const r = await Promise.race([s.exited, sleep(8000)]);
    ok(r && r.code === 1, "config: invalid TOML exits 1");
    ok(s.output().includes("failed to load config"), "config: invalid TOML is named in the log");
    fs.rmSync(s.tmp, { recursive: true, force: true });
  }
  // Empty token -> exit 1.
  {
    const s = await startServer({ configText: 'port = 1\ntoken = ""\n' });
    const r = await Promise.race([s.exited, sleep(8000)]);
    ok(r && r.code === 1, "config: empty token exits 1");
    ok(s.output().includes("empty token"), "config: empty token is named in the log");
    fs.rmSync(s.tmp, { recursive: true, force: true });
  }
  // Bind conflict -> exit 1.
  {
    const a = await startServer();
    try {
      const b = await startServer({ configText: fs.readFileSync(a.cfgPath, "utf8") });
      const r = await Promise.race([b.exited, sleep(8000)]);
      ok(r && r.code === 1, "bind: second server on the same port exits 1");
      ok(b.output().includes("failed to bind"), "bind: failure is named in the log");
      fs.rmSync(b.tmp, { recursive: true, force: true });
    } finally {
      await stopServer(a);
    }
  }
  // SIGINT exits 0.
  {
    const s = await startServer();
    s.child.kill("SIGINT");
    const r = await Promise.race([s.exited, sleep(8000)]);
    ok(r && r.code === 0, "signal: SIGINT exits 0");
    fs.rmSync(s.tmp, { recursive: true, force: true });
  }
  // Custom audit_log path (relative to the config dir) is honoured.
  {
    const s = await startServer({ config: { auditLog: "custom-audit.log" } });
    try {
      const res = await req(s, "POST", "/api/sessions", { body: { token: s.token, name: "audit-custom" } });
      const id = (await res.json()).id;
      await req(s, "POST", "/api/exec", { body: { token: s.token, session: id, command: "echo custom-audit-line" } });
      const seen = await waitFor(() => {
        try {
          return fs.readFileSync(path.join(s.tmp, "custom-audit.log"), "utf8").includes("custom-audit-line") || null;
        } catch (_) { return null; }
      });
      ok(seen, "audit: custom relative audit_log path honoured");
    } finally {
      await stopServer(s);
    }
  }
}

async function badShellSuite() {
  const s = null;
  // Built by hand: startServer only writes well-formed configs.
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-badshell-"));
  const port = await freePort();
  const cfgPath = path.join(tmp, "config.toml");
  fs.writeFileSync(cfgPath, `port = ${port}\ntoken = "bad-shell-token"\nbind = "127.0.0.1"\napi_enabled = true\ntray_enabled = false\nshell = "/nonexistent/bt-shell"\n`);
  const child = spawn(process.execPath, [path.join(__dirname, "..", "src", "server.js"), "--config", cfgPath],
    { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: ["ignore", "pipe", "pipe"] });
  let out = "";
  child.stdout.on("data", (d) => { out += d; });
  child.stderr.on("data", (d) => { out += d; });
  const exited = new Promise((r) => child.on("exit", (code, signal) => r({ code, signal })));
  const srv = { tmp, port, token: "bad-shell-token", cfgPath, child, exited, output: () => out };
  try {
    ok(await waitFor(() => out.includes("listening") || null, 10000), "badshell: server still starts");
    // node-pty does not throw for a missing shell binary: the spawn
    // "succeeds" and the process exits immediately, so the session
    // is created already dying and flips to alive=false at once.
    const res = await req(srv, "POST", "/api/sessions", { body: { token: srv.token, name: "nope" } });
    eq(res.status, 200, "badshell: create accepted (pty spawn is async-fatal, not sync)");
    const deadId = (await res.json()).id;
    const dead = await waitFor(async () => {
      const r = await req(srv, "GET", "/sessions", { token: srv.token });
      const list = await r.json();
      const mine = list.find((x) => x.id === deadId);
      return mine && mine.alive === false ? mine : null;
    });
    ok(dead, "badshell: session with a missing shell binary exits immediately");
    const execRes = await req(srv, "POST", "/api/exec", { body: { token: srv.token, session: deadId, command: "true" } });
    eq(execRes.status, 410, "badshell: exec on the dead session -> 410");
  } finally {
    await stopServer(srv);
    if (s) fs.rmSync(s.tmp, { recursive: true, force: true });
  }
}

async function perfUnwritableSuite() {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-perf500-"));
  fs.mkdirSync(path.join(tmp, "perf.log")); // a directory: appends fail
  const port = await freePort();
  const cfgPath = path.join(tmp, "config.toml");
  fs.writeFileSync(cfgPath, `port = ${port}\ntoken = "perf-token"\nbind = "127.0.0.1"\napi_enabled = false\ntray_enabled = false\nshell = "/bin/sh"\n`);
  const child = spawn(process.execPath, [path.join(__dirname, "..", "src", "server.js"), "--config", cfgPath],
    { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: ["ignore", "pipe", "pipe"] });
  let out = "";
  child.stdout.on("data", (d) => { out += d; });
  child.stderr.on("data", (d) => { out += d; });
  const exited = new Promise((r) => child.on("exit", (code, signal) => r({ code, signal })));
  const srv = { tmp, port, token: "perf-token", cfgPath, child, exited, output: () => out };
  try {
    ok(await waitFor(() => out.includes("listening") || null, 10000), "perf500: server started");
    const res = await req(srv, "POST", "/perf", { token: srv.token, body: { kind: "bt-perf" } });
    eq(res.status, 500, "perf500: unwritable perf.log -> 500");
  } finally {
    await stopServer(srv);
  }
}

async function transcriptTrimSuite() {
  const s = await startServer({ config: { scrollback: 200 } });
  try {
    const res = await req(s, "POST", "/api/sessions", { body: { token: s.token, name: "chatty" } });
    const id = (await res.json()).id;
    await req(s, "POST", "/api/exec", {
      body: { token: s.token, session: id, command: "for i in $(seq 1 30); do printf 'line-%02d-aaaaaaaaaaaaaaaaaaaa\\n' $i; sleep 0.05; done" },
    });
    const trimmed = await waitFor(async () => {
      const r = await req(s, "GET", `/api/transcript?session=${id}`, { token: s.token });
      const j = await r.json();
      // Cap is 200 bytes of scrollback -> ~800 of transcript. The
      // full burst is ~1000 bytes, so a trimmed transcript is both
      // shorter than the burst and missing its first lines.
      return j.seq >= 20 && j.text.length <= 900 && !j.text.includes("line-01-") ? j : null;
    }, 15000);
    ok(trimmed, "transcript: old entries are trimmed past 4x the scrollback cap");
  } finally {
    await stopServer(s);
  }
}

async function scrollbackCapSuite() {
  const s = await startServer({ config: { scrollback: 300 } });
  try {
    const c = await wsConnect(s, `token=${s.token}&session=new`);
    const id = c.sessionMsg.id;
    c.ws.send("for i in $(seq 1 40); do echo line-$i-abcdefghij; done\r");
    ok(await waitFor(() => c.output.includes("line-40") || null), "scrollback: burst output produced");
    await sleep(300);
    const before = c.output.length;
    const c2 = await wsConnect(s, `token=${s.token}&session=${id}`);
    await sleep(700);
    ok(c2.output.length > 0 && c2.output.length <= 300, "scrollback: replay is trimmed to the cap");
    ok(before > 300, "scrollback: live client saw more than the cap");
    c.ws.close(); c2.ws.close();
  } finally {
    await stopServer(s);
  }
}

(async () => {
  if (process.platform === "win32") {
    console.log("SKIP: server-api tests (posix only)");
  } else {
    await mainSuite();
    await apiDisabledSuite();
    await configSuites();
    await scrollbackCapSuite();
    await badShellSuite();
    await perfUnwritableSuite();
    await transcriptTrimSuite();
  }
  console.log(failures === 0 ? "\nALL SERVER-API TESTS PASSED" : "\n" + failures + " SERVER-API TEST(S) FAILED");
  process.exit(failures === 0 ? 0 : 1);
})();

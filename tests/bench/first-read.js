// How long the first read takes, stage by stage (Issue #124).
//
//   node tests/bench/first-read.js startup [--sizes 1,10,100] [--runs 3]
//   node tests/bench/first-read.js replay  [--plain-sizes 0.25,1,10] [--alt-sizes 0.25,1,10,30] [--redraw] [--runs 3]
//   node tests/bench/first-read.js all     [--out result.json]
//   node tests/bench/first-read.js acceptance [--print-sizes 30,100] [--restore-alt 30] [--runs 3]
//
// It measures the product built in rust/ (`cargo build --release` first;
// `--server <path>` or BT_BENCH_SERVER names another), started for the
// measurement only: its own config directory under the system's temporary
// directory (`--work <dir>` to put it elsewhere), a free port, a token of
// its own. Nothing of an installed product is read or written. The data is
// made up here (see `plainText` and `altFrames`): no real session's output
// is used. The work directory is removed at the end.
//
// startup — a synthetic sessions.json is written, the product is started
//   on it with BT_PERF_STAGES=1, and the clock runs from the spawn to: the
//   port accepting a connection, `GET /sessions` answering 200 (the
//   restore has been executed), and the first save of the store. The
//   product's own stage lines (perf.log: bt-startup, bt-snapshot, bt-save)
//   are taken as they are.
//
// replay — a program in a session of the started product prints until the
//   session holds the wanted amount; then a fresh page (the Chrome on this
//   machine, headless) is opened on that session and the clock runs from
//   the navigation to: the socket open, the hello, the replay received,
//   the replay read into the screen, and the screen painted. The server's
//   bt-replay line says how long cutting and copying the replay took.
//
// acceptance — what Issue #124's table of targets asks for and the two
//   parts above do not measure:
//   * printing: a full-screen program prints into a session of a product
//     that SAVES (the replay part has saving off). While it prints: how
//     long `GET /sessions` takes, how fast the output comes, and every
//     save — what it brought and how long the write took. When it has
//     stopped: saves that have nothing new to bring (a rename), with the
//     whole history in the store.
//   * restore: a store of eight tabs — seven of ordinary lines, one that
//     ended inside a full-screen program — is started as after an update
//     (the split store, written by the start before): the time to the
//     list, and for each tab, opened in a fresh page, the time to its
//     screen painted.
//
// Every number is kept as it was measured (`runs`), in milliseconds unless
// the name says otherwise; the summary printed at the end is the median.

"use strict";
const { spawn, execFileSync } = require("child_process");
const crypto = require("crypto");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const MB = 1024 * 1024;
const PERSIST_CAP = 256 * 1024; // what the product keeps of a main-screen history when it saves

function args() {
  const a = process.argv.slice(2);
  const out = { what: a[0] || "all", runs: 3, sizes: null, out: null, server: process.env.BT_BENCH_SERVER || null, work: null, keep: false, headed: false, altSizes: null, plainSizes: null, printMinutes: 20 };
  for (let i = 1; i < a.length; i++) {
    const v = () => a[++i];
    if (a[i] === "--runs") out.runs = Number(v());
    else if (a[i] === "--sizes") out.sizes = v().split(",").map(Number);
    else if (a[i] === "--alt-sizes") out.altSizes = v().split(",").filter(Boolean).map(Number);
    else if (a[i] === "--plain-sizes") out.plainSizes = v().split(",").filter(Boolean).map(Number);
    else if (a[i] === "--print-minutes") out.printMinutes = Number(v());
    else if (a[i] === "--print-sizes") out.printSizes = v().split(",").filter(Boolean).map(Number);
    else if (a[i] === "--restore-alt") out.restoreAlt = Number(v());
    else if (a[i] === "--out") out.out = v();
    else if (a[i] === "--redraw") out.redraw = true;
    else if (a[i] === "--server") out.server = v();
    else if (a[i] === "--work") out.work = v();
    else if (a[i] === "--keep") out.keep = true;
    else if (a[i] === "--headed") out.headed = true;
    else throw new Error("unknown argument: " + a[i]);
  }
  if (!["startup", "replay", "all", "acceptance", "whole"].includes(out.what)) throw new Error("say startup, replay, all, acceptance or whole");
  return out;
}

// --- made-up output ---------------------------------------------------------

// Lines a build or a test run would print: a number, a little colour, text
// of varying length. `bytes` of it, ending at a line's end.
function plainText(bytes, seed = 1) {
  const words = ["compiling", "checking", "running", "ok", "warning: unused", "test result", "finished", "updating", "resolving", "linking"];
  const parts = [];
  let n = 0, len = 0, s = seed;
  while (len < bytes) {
    s = (s * 1103515245 + 12345) & 0x7fffffff;
    const w = words[s % words.length];
    const line = `\x1b[32m${String(++n).padStart(7, "0")}\x1b[0m ${w} ${"module::path::item_".repeat(1 + (s >> 8) % 4)}${s.toString(36)}\r\n`;
    parts.push(line);
    len += line.length;
  }
  return Buffer.from(parts.join(""), "latin1");
}

// What a full-screen program writes: the alt screen entered, then frame
// after frame of positioned, coloured lines. Never left: the history ends
// inside the alt screen (the store of Issue #110).
function altFrames(bytes, seed = 1) {
  const parts = ["\x1b[?1049h\x1b[H\x1b[2J"];
  let len = parts[0].length, s = seed, frame = 0;
  while (len < bytes) {
    frame++;
    let f = "\x1b[H";
    for (let row = 1; row <= 30; row++) {
      s = (s * 1103515245 + 12345) & 0x7fffffff;
      f += `\x1b[${row};1H\x1b[2K\x1b[36m${String(frame).padStart(6, "0")}\x1b[0m working on step ${s.toString(36)} ${"-".repeat((s >> 6) % 40)}`;
    }
    parts.push(f);
    len += f.length;
  }
  return Buffer.from(parts.join(""), "latin1");
}

// A sessions.json, written piece by piece (one piece per session: a store
// of hundreds of megabytes never has to be one string).
function writeStore(file, sessions, past) {
  const fd = fs.openSync(file, "w");
  const rec = (r, extra) => JSON.stringify({ id: r.id, name: r.name, user_name: null, cwd: null, created_at: "2026-12-01T00:00:00.000+09:00", ...extra, scrollback: r.data.toString("base64") }, null, 2);
  fs.writeSync(fd, '{\n"version": 1,\n"sessions": [\n');
  sessions.forEach((r, i) => fs.writeSync(fd, rec(r, { alive: true }) + (i + 1 < sessions.length ? ",\n" : "\n")));
  fs.writeSync(fd, '],\n"past_sessions": [\n');
  past.forEach((r, i) => fs.writeSync(fd, rec(r, { last_active_at: "2026-12-02T00:00:00.000+09:00", closed_at: new Date(Date.now() - 86400000).toISOString() }) + (i + 1 < past.length ? ",\n" : "\n")));
  fs.writeSync(fd, "]\n}\n");
  fs.closeSync(fd);
  return fs.statSync(file).size;
}

const id8 = (n) => crypto.createHash("sha1").update("bench-" + n).digest("hex").slice(0, 8);

// What the startup is measured on. `mb` is the history's size in the
// product's memory (the file is a third larger: base64).
function startupScenarios(sizes) {
  const list = [
    { name: "empty x1", make: () => ({ sessions: [{ data: plainText(2000) }], past: [] }) },
    { name: "empty x8", make: () => ({ sessions: Array.from({ length: 8 }, (_, i) => ({ data: plainText(2000, i + 1) })), past: [] }) },
  ];
  for (const mb of sizes) {
    // One tab that ended inside a full-screen program: kept whole.
    list.push({ name: `alt ${mb} MB x1`, mb, make: () => ({ sessions: [{ data: altFrames(mb * MB) }], past: [] }) });
    // The same total over eight tabs.
    list.push({ name: `alt ${mb} MB x8`, mb, make: () => ({ sessions: Array.from({ length: 8 }, (_, i) => ({ data: altFrames(mb * MB / 8, i + 1) })), past: [] }) });
    // One small tab, and closed tabs of 256 KiB each (what a closed tab
    // holds at most, unless it ended in a full-screen program).
    list.push({ name: `past ${mb} MB`, mb, make: () => ({ sessions: [{ data: plainText(2000) }], past: Array.from({ length: Math.ceil(mb * MB / PERSIST_CAP) }, (_, i) => ({ data: plainText(PERSIST_CAP, i + 1) })) }) });
    // One tab of plain lines, longer than the product keeps: cut at the restore.
    list.push({ name: `plain ${mb} MB x1`, mb, make: () => ({ sessions: [{ data: plainText(mb * MB) }], past: [] }) });
  }
  return list;
}

// --- the product, started for the measurement --------------------------------

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

function serverProgram(given) {
  const exe = process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal";
  const program = given || path.join(__dirname, "..", "..", "rust", "target", "release", exe);
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build --release\` in rust/, or give --server)`);
  return program;
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const now = () => performance.now();

function canConnect(port) {
  return new Promise((resolve) => {
    const s = net.connect({ port, host: "127.0.0.1" });
    s.once("connect", () => { s.destroy(); resolve(true); });
    s.once("error", () => resolve(false));
  });
}

function perfLines(dir) {
  try {
    return fs.readFileSync(path.join(dir, "perf.log"), "utf8").split("\n").filter(Boolean).map((l) => { try { return JSON.parse(l); } catch (e) { return null; } }).filter(Boolean);
  } catch (e) { return []; }
}

function peakMemoryMb(pid) {
  // The most memory the process has held (Windows: the peak working set).
  try {
    if (process.platform === "win32") {
      const out = execFileSync("powershell", ["-NoProfile", "-Command", `(Get-Process -Id ${pid}).PeakWorkingSet64`], { encoding: "utf8" });
      return Math.round(Number(out.trim()) / MB);
    }
    const status = fs.readFileSync(`/proc/${pid}/status`, "utf8");
    const m = /VmHWM:\s+(\d+) kB/.exec(status);
    return m ? Math.round(Number(m[1]) / 1024) : null;
  } catch (e) { return null; }
}

async function startServer(program, dir, { port, token, persist, scrollbackBytes }) {
  fs.writeFileSync(path.join(dir, "config.toml"),
    `port = ${port}\ntoken = "${token}"\nbind = "127.0.0.1"\ntray_enabled = false\npersist_sessions = ${persist}\n` +
    (scrollbackBytes ? `scrollback_bytes = ${scrollbackBytes}\n` : ""));
  const t0 = now();
  const child = spawn(program, ["--config", path.join(dir, "config.toml")], { env: { ...process.env, HOME: dir, USERPROFILE: dir, BT_NO_TRAY: "1", BT_PERF_STAGES: "1" }, cwd: dir, stdio: "ignore" });
  const exited = new Promise((r) => child.once("exit", r));
  const headers = { Authorization: `Bearer ${token}` };
  const base = `http://127.0.0.1:${port}`;
  let listening = null, ready = null;
  const deadline = Date.now() + 600000;
  while (ready === null) {
    if (child.exitCode !== null) throw new Error("the server ended while starting");
    if (Date.now() > deadline) { child.kill(); throw new Error("the server did not start within 10 minutes"); }
    if (listening === null) {
      if (await canConnect(port)) listening = now() - t0; else { await sleep(2); continue; }
    }
    try {
      const res = await fetch(`${base}/sessions`, { headers });
      if (res.status === 200) { await res.arrayBuffer(); ready = now() - t0; break; }
      await res.arrayBuffer();
    } catch (e) { /* between the bind and the first accept */ }
    await sleep(2);
  }
  return { child, exited, base, headers, t0, listening, ready, stop: async () => { child.kill(); await exited; await sleep(200); } };
}

async function measureStartup(program, work, scenario, runs) {
  const master = path.join(work, "master.json");
  const made = scenario.make();
  const total = (list) => list.reduce((n, r) => n + r.data.length, 0);
  const sessions = made.sessions.map((r, i) => ({ ...r, id: id8("s" + i), name: `shell-${i + 1}` }));
  const past = made.past.map((r, i) => ({ ...r, id: id8("p" + i), name: `shell-${1000 + i}` }));
  const shape = { sessions: sessions.length, past_sessions: past.length, history_bytes: total(sessions) + total(past) };
  const fileBytes = writeStore(master, sessions, past);
  made.sessions = made.past = null;
  const results = [];
  for (let run = 0; run < runs; run++) {
    const dir = path.join(work, "cfg");
    fs.rmSync(dir, { recursive: true, force: true });
    fs.mkdirSync(dir, { recursive: true });
    fs.copyFileSync(master, path.join(dir, "sessions.json"));
    // (The copy is in the file cache now, as a store is that the previous
    // run of the product has just written.)
    const token = "bench-" + crypto.randomBytes(16).toString("hex");
    const r = {};
    // A product that keeps its store as an index and history files reads
    // sessions.json once and writes it out in that layout: that start is
    // measured by itself (`migration`), and the start that follows — the
    // one every later start is like — is the measurement.
    {
      const first = await startServer(program, dir, { port: await freePort(), token, persist: true });
      const until = Date.now() + 120000;
      let lines = [];
      while (Date.now() < until) {
        lines = perfLines(dir);
        if (lines.some((l) => l.kind === "bt-save")) break;
        await sleep(100);
      }
      await sleep(1500); // the save of the new shells' prompts
      const split = fs.existsSync(path.join(dir, "sessions.index.json"));
      if (split) {
        r.migration = { spawn_to_ready_ms: round(first.ready), startup: strip(lines.find((l) => l.kind === "bt-startup")), first_save: strip(lines.find((l) => l.kind === "bt-save")), peak_memory_mb: peakMemoryMb(first.child.pid) };
      }
      await first.stop();
      if (split) {
        fs.rmSync(path.join(dir, "perf.log"), { force: true });
      } else {
        // A product with the one-file store: every start is the same.
        fs.copyFileSync(master, path.join(dir, "sessions.json"));
        fs.rmSync(path.join(dir, "sessions.json.bak"), { force: true });
        fs.rmSync(path.join(dir, "perf.log"), { force: true });
      }
    }
    const server = await startServer(program, dir, { port: await freePort(), token, persist: true });
    Object.assign(r, { spawn_to_listening_ms: round(server.listening), spawn_to_ready_ms: round(server.ready) });
    const listed = now();
    const list = await (await fetch(`${server.base}/sessions`, { headers: server.headers })).json();
    r.sessions_listed = list.length;
    r.list_request_ms = round(now() - listed);
    // The first save: the new shells print their prompts, and the store is
    // written a moment later.
    const until = Date.now() + 60000;
    let lines = [];
    while (Date.now() < until) {
      lines = perfLines(dir);
      if (lines.some((l) => l.kind === "bt-save")) break;
      await sleep(100);
    }
    r.startup = strip(lines.find((l) => l.kind === "bt-startup"));
    r.first_snapshot = strip(lines.find((l) => l.kind === "bt-snapshot"));
    r.first_save = strip(lines.find((l) => l.kind === "bt-save"));
    r.peak_memory_mb = peakMemoryMb(server.child.pid);
    await server.stop();
    r.store_after_bytes = storeBytes(dir);
    results.push(r);
    fs.rmSync(dir, { recursive: true, force: true });
  }
  fs.rmSync(master, { force: true });
  return { scenario: scenario.name, ...shape, store_file_bytes: fileBytes, runs: results };
}

// What the store takes on disk: the index and the history files, or
// sessions.json where there is no index.
function storeBytes(dir) {
  const size = (f) => (fs.existsSync(f) ? fs.statSync(f).size : 0);
  const index = path.join(dir, "sessions.index.json");
  if (!fs.existsSync(index)) return fs.existsSync(path.join(dir, "sessions.json")) ? size(path.join(dir, "sessions.json")) : null;
  const history = path.join(dir, "history");
  const files = fs.existsSync(history) ? fs.readdirSync(history) : [];
  return size(index) + files.reduce((n, f) => n + size(path.join(history, f)), 0);
}

const round = (n) => Math.round(n * 10) / 10;
function strip(line) {
  if (!line) return null;
  const { server_ts, kind, ...rest } = line;
  return rest;
}

// --- the replay ---------------------------------------------------------------

// The program run in the session: prints until a key is pressed, then says
// PRINTED and stays (inside the alt screen, for `alt`).
const PRINTER = `
const kind = process.argv[2];
let stop = false, n = 0, s = 7;
try { process.stdin.setRawMode(true); } catch (e) {}
process.stdin.resume();
process.stdin.on("data", () => { stop = true; });
const next = () => { s = (s * 1103515245 + 12345) & 0x7fffffff; return s; };
function chunk() {
  let out = "";
  if (kind === "alt") {
    for (let f = 0; f < 20; f++) {
      n++;
      if (process.argv[3] === "redraw" && n % 50 === 0) out += "\\x1b[0m\\x1b[H\\x1b[2J";
      for (let row = 1; row <= 30; row++) out += "\\x1b[" + row + ";1H\\x1b[2K\\x1b[36m" + String(n).padStart(6, "0") + "\\x1b[0m working on step " + next().toString(36) + " " + "-".repeat((next() >> 6) % 40);
    }
  } else {
    for (let i = 0; i < 500; i++) out += "\\x1b[32m" + String(++n).padStart(7, "0") + "\\x1b[0m compiling " + "module::path::item_".repeat(1 + (next() >> 8) % 4) + next().toString(36) + "\\r\\n";
  }
  return out;
}
function pump() {
  if (stop) { process.stdout.write((kind === "alt" ? "\\x1b[31;1H" : "\\r\\n") + "PRINTED-DONE"); setInterval(() => {}, 1000); return; }
  if (process.stdout.write(chunk())) setImmediate(pump); else process.stdout.once("drain", pump);
}
if (kind === "alt") process.stdout.write("\\x1b[?1049h\\x1b[H\\x1b[2J");
pump();
`;

// Fill a new session until it has put out `bytes`; answers its id and how
// long the printing took.
async function fillSession(server, token, printer, kind, bytes, limitMs) {
  const url = server.base.replace("http", "ws") + `/ws?token=${token}&session=new`;
  const ws = new WebSocket(url);
  ws.binaryType = "arraybuffer";
  let id = null, got = 0, counting = false, done = null, tail = "";
  const finished = new Promise((r) => { done = r; });
  let stopSent = false, t0 = 0;
  ws.onmessage = (ev) => {
    if (typeof ev.data === "string") {
      const m = JSON.parse(ev.data);
      if (m.type === "session") id = m.id;
      return;
    }
    if (!counting) return;
    got += ev.data.byteLength;
    if (!stopSent && got >= bytes) { stopSent = true; ws.send(JSON.stringify({ type: "input", data: "q" })); }
    if (stopSent) {
      tail = (tail + Buffer.from(ev.data).toString("latin1")).slice(-4096);
      if (tail.includes("PRINTED-DONE")) done();
    }
  };
  await new Promise((r, j) => { ws.onopen = r; ws.onerror = () => j(new Error("the bench's socket failed")); });
  ws.send(JSON.stringify({ type: "resize", cols: 120, rows: 32 }));
  while (!id) await sleep(20);
  await sleep(2500); // the shell's line editor is up
  counting = true;
  t0 = now();
  ws.send(JSON.stringify({ type: "input", data: `node "${printer}" ${kind}\r` }));
  // While it prints: how long the product takes to answer `GET /sessions`
  // (asked again 100 ms after each answer), and how fast the output comes
  // at each tenth of the way.
  const answers = [];
  const pace = [];
  let printing = true, timedOut = false, gaveUp = false, unanswered = 0;
  const asking = (async () => {
    while (printing) {
      const a = now();
      // (Given up on after 30 s, and counted as that: a product that is
      // behind on its output does not answer at all.)
      try { await (await fetch(`${server.base}/sessions`, { headers: server.headers, signal: AbortSignal.timeout(30000) })).arrayBuffer(); } catch (e) { unanswered++; }
      answers.push(now() - a);
      await sleep(100);
    }
  })();
  const pacing = (async () => {
    let next = 1, lastAt = t0, lastGot = 0;
    while (printing) {
      if (got >= bytes * next / 10 && next <= 10) {
        const at = now();
        pace.push({ upto_bytes: got, bytes_per_s: Math.round((got - lastGot) / ((at - lastAt) / 1000)) });
        lastAt = at; lastGot = got; next++;
      }
      await sleep(20);
    }
  })();
  // At the time limit the printer is told to stop; a product that has not
  // shown the end of the printing a minute later is behind on its output
  // (the key itself waits in its queue): the scenario is given up on.
  let giveUp = null;
  const limit = setTimeout(() => {
    timedOut = true;
    if (!stopSent) { stopSent = true; ws.send(JSON.stringify({ type: "input", data: "q" })); }
    giveUp = setTimeout(() => { gaveUp = true; done(); }, 60000);
  }, limitMs);
  await finished;
  clearTimeout(limit); clearTimeout(giveUp);
  const took = now() - t0;
  printing = false;
  await asking; await pacing;
  await sleep(500);
  ws.close();
  await sleep(300);
  const sorted = answers.slice().sort((a, b) => a - b);
  return {
    id, printed_bytes: got, print_ms: round(took), print_stopped_at_the_time_limit: timedOut, print_did_not_end: gaveUp, pace,
    list_answers_while_printing: { asked: answers.length, unanswered_in_30s: unanswered, median_ms: median(answers), p95_ms: sorted.length ? round(sorted[Math.floor(sorted.length * 0.95)]) : null, max_ms: sorted.length ? round(sorted[sorted.length - 1]) : null },
  };
}

// Runs in the page before its own script: stamps what the socket brings.
function pageProbe() {
  const marks = { ws_created: null, ws_open: null, hello: null, replay_received: null, replay_bytes: 0, loaded: null, painted: null, long_tasks_ms: 0, long_tasks: 0 };
  window.__bench = marks;
  const Native = window.WebSocket;
  window.WebSocket = function (url, protocols) {
    const sock = protocols === undefined ? new Native(url) : new Native(url, protocols);
    if (marks.ws_created === null) marks.ws_created = performance.now();
    sock.addEventListener("open", () => { if (marks.ws_open === null) marks.ws_open = performance.now(); });
    sock.addEventListener("message", (ev) => {
      if (typeof ev.data === "string") { if (marks.hello === null && ev.data.includes('"type":"session"')) marks.hello = performance.now(); return; }
      if (marks.replay_received === null) { marks.replay_received = performance.now(); marks.replay_bytes = ev.data.byteLength; }
    });
    return sock;
  };
  window.WebSocket.prototype = Native.prototype;
  for (const k of ["CONNECTING", "OPEN", "CLOSING", "CLOSED"]) window.WebSocket[k] = Native[k];
  try {
    new PerformanceObserver((list) => { for (const e of list.getEntries()) { marks.long_tasks++; marks.long_tasks_ms += e.duration; } }).observe({ entryTypes: ["longtask"] });
  } catch (e) { /* not supported */ }
  // The screen has read its replay (`term.loaded`, the page's own flag);
  // the frame after that is the one that shows it.
  const watch = () => {
    let loaded = false;
    try { loaded = marks.replay_received !== null && term.loaded === true; } catch (e) { /* the page's script has not run yet */ }
    if (loaded && marks.loaded === null) {
      marks.loaded = performance.now();
      requestAnimationFrame(() => requestAnimationFrame(() => { marks.painted = performance.now(); }));
      return;
    }
    setTimeout(watch, 1);
  };
  watch();
}

async function measureReplay(program, work, browser, scenario, runs, printLimitMs) {
  const dir = path.join(work, "cfg");
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(dir, { recursive: true });
  const printer = path.join(work, "printer.js").replace(/\\/g, "/");
  fs.writeFileSync(printer, PRINTER);
  const token = "bench-" + crypto.randomBytes(16).toString("hex");
  // (Saving is off: a save of a long history while it is printed would be
  // measured into the printing. What a save costs is in the startup part.)
  const server = await startServer(program, dir, { port: await freePort(), token, persist: false, scrollbackBytes: scenario.scrollbackBytes });
  const out = { scenario: scenario.name, kind: scenario.kind, wanted_bytes: scenario.bytes, scrollback_bytes: scenario.scrollbackBytes || PERSIST_CAP, runs: [] };
  try {
    const filled = await fillSession(server, token, printer, scenario.redraw ? "alt redraw" : scenario.kind, scenario.bytes, printLimitMs);
    const { id: _id, ...printing } = filled;
    Object.assign(out, printing);
    // (A product that is still behind on the printing is not asked for a
    // replay: the attach would wait in the same queue.)
    for (let run = 0; run < (filled.print_did_not_end ? 0 : runs); run++) {
      const before = perfLines(dir).filter((l) => l.kind === "bt-replay").length;
      const context = await browser.newContext({ viewport: { width: 1100, height: 720 } });
      const page = await context.newPage();
      await page.addInitScript(pageProbe);
      const t0 = now();
      await page.goto(`${server.base}/?token=${token}&session=${filled.id}`);
      await page.waitForFunction(() => window.__bench && window.__bench.painted !== null, null, { timeout: 600000, polling: 50 });
      const wall = now() - t0;
      const r = await page.evaluate(() => {
        const m = window.__bench;
        const nav = performance.getEntriesByType("navigation")[0];
        return {
          page_ready_ms: nav ? nav.domContentLoadedEventEnd : null,
          ws_open_ms: m.ws_open, hello_ms: m.hello, replay_received_ms: m.replay_received, loaded_ms: m.loaded, painted_ms: m.painted,
          replay_bytes: m.replay_bytes, long_tasks: m.long_tasks, long_tasks_ms: m.long_tasks_ms,
          history_lines: term.scrollback.length, alt_screen: !!term.altActive,
          js_heap_mb: performance.memory ? performance.memory.usedJSHeapSize / 1048576 : null,
          loading_hidden: document.getElementById("loading").hidden,
        };
      });
      for (const k of Object.keys(r)) if (typeof r[k] === "number") r[k] = round(r[k]);
      // The stages, as differences.
      r.receive_ms = round(r.replay_received_ms - r.hello_ms);   // hello -> the replay is in the page
      r.read_ms = round(r.loaded_ms - r.replay_received_ms);     // decoding and the terminal emulator
      r.paint_ms = round(r.painted_ms - r.loaded_ms);
      r.wall_ms = round(wall);
      const lines = perfLines(dir).filter((l) => l.kind === "bt-replay");
      r.server = strip(lines[before] || null);
      out.runs.push(r);
      await context.close();
    }
    out.server_peak_memory_mb = peakMemoryMb(server.child.pid);
  } finally {
    await server.stop();
    fs.rmSync(dir, { recursive: true, force: true });
  }
  return out;
}

// --- the acceptance measurements ------------------------------------------------

// A fresh page on a session: the marks of `pageProbe`, as numbers.
async function openPage(browser, server, token, id) {
  const context = await browser.newContext({ viewport: { width: 1100, height: 720 } });
  const page = await context.newPage();
  await page.addInitScript(pageProbe);
  const t0 = now();
  await page.goto(`${server.base}/?token=${token}&session=${id}`);
  await page.waitForFunction(() => window.__bench && window.__bench.painted !== null, null, { timeout: 600000, polling: 20 });
  const wall = now() - t0;
  const r = await page.evaluate(() => {
    const m = window.__bench;
    return { ws_created_ms: m.ws_created, hello_ms: m.hello, replay_received_ms: m.replay_received, painted_ms: m.painted, replay_bytes: m.replay_bytes, history_lines: term.scrollback.length };
  });
  for (const k of Object.keys(r)) if (typeof r[k] === "number") r[k] = round(r[k]);
  r.wall_ms = round(wall);
  // From the page asking for the session (its socket) to the screen painted.
  r.attach_to_painted_ms = round(r.painted_ms - r.ws_created_ms);
  await context.close();
  return r;
}

const saves = (dir) => perfLines(dir).filter((l) => l.kind === "bt-save");

// A full-screen program prints `mb` MB into a session of a product that saves.
async function measurePrinting(program, work, mb, printLimitMs) {
  const dir = path.join(work, "cfg");
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(dir, { recursive: true });
  const printer = path.join(work, "printer.js").replace(/\\/g, "/");
  fs.writeFileSync(printer, PRINTER);
  const token = "bench-" + crypto.randomBytes(16).toString("hex");
  const server = await startServer(program, dir, { port: await freePort(), token, persist: true });
  const out = { scenario: `alt (open) ${mb} MB, saving`, wanted_bytes: mb * MB };
  try {
    const filled = await fillSession(server, token, printer, "alt", mb * MB, printLimitMs);
    const { id, ...printing } = filled;
    Object.assign(out, printing);
    await sleep(3000); // the save that follows the end of the printing
    const during = saves(dir);
    out.saves_while_printing = during.map((l) => ({ brought_bytes: l.brought_bytes, appended_bytes: l.appended_bytes, rewritten_bytes: l.rewritten_bytes, write_ms: l.write_ms }));
    const brought = during.reduce((n, l) => n + l.brought_bytes, 0);
    const wrote = during.reduce((n, l) => n + l.write_ms, 0);
    out.saves_summary = {
      saves: during.length, brought_bytes: brought, write_ms_total: round(wrote),
      write_ms_per_mb: brought ? round(wrote / (brought / MB)) : null,
      write_ms_max: during.length ? Math.max(...during.map((l) => l.write_ms)) : null,
      brought_bytes_max: during.length ? Math.max(...during.map((l) => l.brought_bytes)) : null,
      rewritten_bytes: during.reduce((n, l) => n + l.rewritten_bytes, 0),
    };
    // With the whole history in the store: saves that bring nothing new.
    out.saves_of_a_rename = [];
    for (let i = 0; i < 5; i++) {
      const before = saves(dir).length;
      const res = await fetch(`${server.base}/sessions/${id}`, { method: "PATCH", headers: { ...server.headers, "Content-Type": "application/json" }, body: JSON.stringify({ name: `renamed-${i}` }) });
      await res.arrayBuffer();
      const until = Date.now() + 10000;
      while (saves(dir).length === before && Date.now() < until) await sleep(20);
      const line = saves(dir)[before];
      if (line) out.saves_of_a_rename.push({ brought_bytes: line.brought_bytes, appended_bytes: line.appended_bytes, rewritten_bytes: line.rewritten_bytes, index_bytes: line.index_bytes, write_ms: line.write_ms });
      await sleep(300);
    }
    out.store_bytes = storeBytes(dir);
    out.server_peak_memory_mb = peakMemoryMb(server.child.pid);
  } finally {
    await server.stop();
    fs.rmSync(dir, { recursive: true, force: true });
  }
  return out;
}

// Eight tabs, one of them `altMb` MB of a full-screen program: started as
// after an update, and each tab opened in a page.
async function measureRestore(program, work, browser, altMb, runs) {
  const master = path.join(work, "master.json");
  const sessions = Array.from({ length: 7 }, (_, i) => ({ id: id8("r" + i), name: `shell-${i + 1}`, data: plainText(200 * 1024, i + 1) }));
  sessions.push({ id: id8("r-alt"), name: "full screen", data: altFrames(altMb * MB, 9) });
  const history = sessions.reduce((n, r) => n + r.data.length, 0);
  writeStore(master, sessions, []);
  const ids = sessions.map((r) => ({ id: r.id, name: r.name, bytes: r.data.length }));
  sessions.length = 0;
  const out = { scenario: `8 tabs, one of ${altMb} MB in a full-screen program`, history_bytes: history, runs: [] };
  for (let run = 0; run < runs; run++) {
    const dir = path.join(work, "cfg");
    fs.rmSync(dir, { recursive: true, force: true });
    fs.mkdirSync(dir, { recursive: true });
    fs.copyFileSync(master, path.join(dir, "sessions.json"));
    const token = "bench-" + crypto.randomBytes(16).toString("hex");
    // The start that reads sessions.json and writes the split store…
    const first = await startServer(program, dir, { port: await freePort(), token, persist: true });
    const until = Date.now() + 120000;
    while (Date.now() < until && !saves(dir).length) await sleep(100);
    await sleep(2000);
    await first.stop();
    fs.rmSync(path.join(dir, "perf.log"), { force: true });
    // …and the one that is measured: as the new version starts after an update.
    const server = await startServer(program, dir, { port: await freePort(), token, persist: true });
    const r = { spawn_to_listening_ms: round(server.listening), spawn_to_list_ms: round(server.ready), tabs: [] };
    try {
      const list = await (await fetch(`${server.base}/sessions`, { headers: server.headers })).json();
      r.sessions_listed = list.length;
      r.startup = strip(perfLines(dir).find((l) => l.kind === "bt-startup"));
      for (const s of ids) r.tabs.push({ name: s.name, history_bytes: s.bytes, ...(await openPage(browser, server, token, s.id)) });
      r.peak_memory_mb = peakMemoryMb(server.child.pid);
    } finally {
      await server.stop();
    }
    out.runs.push(r);
    fs.rmSync(dir, { recursive: true, force: true });
  }
  fs.rmSync(master, { force: true });
  return out;
}

// Issue #140: a history file that holds everything a tab ever put out
// (`mb` of lines), of which a start reads the end that memory kept
// (256 KiB). The start, the save after it, a rename's save, and what the
// product's memory came to — none of which is to depend on `mb`.
async function measureWhole(program, work, mb, runs) {
  const dir = path.join(work, "cfg-whole");
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(path.join(dir, "history"), { recursive: true });
  const id = id8("whole");
  const file = path.join(dir, "history", `open-${id}.log`);
  const head = Buffer.alloc(16);
  head.write("BTHIST1\n", 0, "latin1");
  const fd = fs.openSync(file, "w");
  fs.writeSync(fd, head);
  let end = 0, start = 0;
  const kept = 256 * 1024;
  for (let i = 0; end < mb * MB; i++) {
    const piece = plainText(Math.min(8 * MB, mb * MB - end), i + 1);
    fs.writeSync(fd, piece);
    end += piece.length;
    // (Where memory's history begins: a line's start, 256 KiB from the end.)
    if (end >= mb * MB) start = end - piece.length + piece.indexOf("\n", piece.length - kept) + 1;
  }
  fs.closeSync(fd);
  const index = { version: 3, migrated_from: null, sessions: [{ id, name: "shell-1", user_name: null, cwd: null, created_at: null, alive: true, history: { file: `open-${id}.log`, from: 0, start, end } }], past_sessions: [] };
  const results = [];
  for (let run = 0; run < runs; run++) {
    fs.writeFileSync(path.join(dir, "sessions.index.json"), JSON.stringify(index, null, 2) + "\n");
    fs.rmSync(path.join(dir, "sessions.index.json.bak"), { force: true });
    fs.rmSync(path.join(dir, "perf.log"), { force: true });
    fs.truncateSync(file, 16 + end);
    const token = "bench-" + crypto.randomBytes(16).toString("hex");
    const server = await startServer(program, dir, { port: await freePort(), token, persist: true });
    const r = { spawn_to_listening_ms: round(server.listening), spawn_to_ready_ms: round(server.ready) };
    const saves = () => perfLines(dir).filter((l) => l.kind === "bt-save");
    const until = Date.now() + 60000;
    while (Date.now() < until && !saves().length) await sleep(100);
    await sleep(1500);
    const lines = perfLines(dir);
    r.startup = strip(lines.find((l) => l.kind === "bt-startup"));
    r.first_save = strip(saves()[0]);
    const before = saves().length;
    await fetch(`${server.base}/sessions/${id}`, { method: "PATCH", headers: { ...server.headers, "Content-Type": "application/json" }, body: JSON.stringify({ name: `run-${run}` }) });
    while (Date.now() < until && saves().length <= before) await sleep(50);
    r.rename_save = strip(saves()[before]);
    r.peak_memory_mb = peakMemoryMb(server.child.pid);
    await server.stop();
    r.file_grew_bytes = fs.statSync(file).size - 16 - end;
    const after = JSON.parse(fs.readFileSync(path.join(dir, "sessions.index.json"), "utf8")).sessions[0].history;
    r.index_after = { from: after.from, start: after.start, end: after.end };
    results.push(r);
  }
  fs.rmSync(dir, { recursive: true, force: true });
  return { scenario: `whole history ${mb} MB`, history_file_bytes: end, read_at_start_bytes: end - start, runs: results };
}

function replayScenarios(plainSizes, altSizes) {
  const list = [];
  for (const mb of plainSizes) {
    // Plain lines, all of them kept: `scrollback_bytes` set to the size.
    list.push({ name: `plain ${mb} MB`, kind: "plain", bytes: Math.round(mb * MB * 1.05), scrollbackBytes: Math.round(mb * MB) });
  }
  for (const mb of altSizes) {
    // A full-screen program that is still running, with the default
    // `scrollback_bytes`: its span is kept from the entry, however long.
    list.push({ name: `alt (open) ${mb} MB`, kind: "alt", bytes: Math.round(mb * MB), scrollbackBytes: null });
  }
  return list;
}

// --- the report ---------------------------------------------------------------

const median = (xs) => { const s = xs.filter((x) => typeof x === "number").sort((a, b) => a - b); return s.length ? round(s.length % 2 ? s[(s.length - 1) / 2] : (s[s.length / 2 - 1] + s[s.length / 2]) / 2) : null; };
const get = (o, p) => p.split(".").reduce((v, k) => (v == null ? v : v[k]), o);
const med = (runs, p) => median(runs.map((r) => get(r, p)));
const cell = (v) => (v === null || v === undefined ? "–" : String(v));

function table(head, rows) {
  return [`| ${head.join(" | ")} |`, `|${head.map((_, i) => (i ? "---:" : "---")).join("|")}|`, ...rows.map((r) => `| ${r.map(cell).join(" | ")} |`)].join("\n");
}

function report(result) {
  const parts = [];
  if (result.startup.length) {
    parts.push("startup (median of " + result.runs + " runs, ms)\n" + table(
      ["scenario", "file MB", "sessions", "past", "migration: ready", "listening", "ready", "read", "utf8", "json", "plan", "split read", "restore", "(shells)", "(cut)", "(transcript)", "peak MB", "1st save: copy", "brought B", "write", "file after MB"],
      result.startup.map((s) => [s.scenario, round(s.store_file_bytes / MB), s.sessions, s.past_sessions,
        med(s.runs, "migration.spawn_to_ready_ms"), med(s.runs, "spawn_to_listening_ms"), med(s.runs, "spawn_to_ready_ms"),
        med(s.runs, "startup.store_read_ms"), med(s.runs, "startup.store_utf8_ms"), med(s.runs, "startup.store_json_ms"), med(s.runs, "startup.store_plan_ms"),
        med(s.runs, "startup.store_split_read_ms"), med(s.runs, "startup.restore_ms"), med(s.runs, "startup.restore_shells_ms"), med(s.runs, "startup.restore_cut_ms"), med(s.runs, "startup.restore_transcript_ms"),
        med(s.runs, "peak_memory_mb"), med(s.runs, "first_snapshot.copy_ms"), med(s.runs, "first_save.brought_bytes"), med(s.runs, "first_save.write_ms"),
        round(med(s.runs, "store_after_bytes") / MB)])));
  }
  if (result.replay.length) {
    parts.push("replay (median of " + result.runs + " runs, ms)\n" + table(
      ["scenario", "replay MB", "lines", "server cut", "page ready", "hello", "receive", "read", "paint", "painted at", "long tasks", "heap MB", "print s", "printed MB", "list answer while printing: median", "max"],
      result.replay.map((s) => [s.scenario, round(med(s.runs, "replay_bytes") / MB), med(s.runs, "history_lines"), med(s.runs, "server.cut_ms"),
        med(s.runs, "page_ready_ms"), med(s.runs, "hello_ms"), med(s.runs, "receive_ms"), med(s.runs, "read_ms"), med(s.runs, "paint_ms"), med(s.runs, "painted_ms"),
        med(s.runs, "long_tasks_ms"), med(s.runs, "js_heap_mb"), round(s.print_ms / 1000), round(s.printed_bytes / MB),
        get(s, "list_answers_while_printing.median_ms"), get(s, "list_answers_while_printing.max_ms")])));
  }
  for (const s of result.printing || []) {
    const l = s.list_answers_while_printing, sum = s.saves_summary;
    parts.push(`printing with saving on: ${s.scenario}\n` + table(
      ["printed MB", "print s", "pace: first tenth MB/s", "last tenth MB/s", "slowest tenth MB/s", "list: asked", "median", "p95", "max", "saves", "brought MB", "largest save MB", "its write ms (max)", "write ms per MB", "rewritten MB", "rename save: write ms (median)", "(max)", "store MB", "peak MB"],
      [[round(s.printed_bytes / MB), round(s.print_ms / 1000),
        s.pace.length ? round(s.pace[0].bytes_per_s / MB) : null, s.pace.length ? round(s.pace[s.pace.length - 1].bytes_per_s / MB) : null, s.pace.length ? round(Math.min(...s.pace.map((p) => p.bytes_per_s)) / MB) : null,
        l.asked, l.median_ms, l.p95_ms, l.max_ms, sum.saves, round(sum.brought_bytes / MB), round(sum.brought_bytes_max / MB), sum.write_ms_max, sum.write_ms_per_mb, round(sum.rewritten_bytes / MB),
        median(s.saves_of_a_rename.map((r) => r.write_ms)), s.saves_of_a_rename.length ? Math.max(...s.saves_of_a_rename.map((r) => r.write_ms)) : null,
        round(s.store_bytes / MB), s.server_peak_memory_mb]]));
  }
  if ((result.whole || []).length) {
    parts.push("a history file that holds everything (median of " + result.runs + " runs, ms)\n" + table(
      ["scenario", "file MB", "read at start KiB", "listening", "ready", "split read", "restore", "peak MB", "first save: brought bytes", "write", "rewritten", "rename save: write", "file grew bytes"],
      result.whole.map((s) => [s.scenario, round(s.history_file_bytes / MB), round(s.read_at_start_bytes / 1024), med(s.runs, "spawn_to_listening_ms"), med(s.runs, "spawn_to_ready_ms"),
        med(s.runs, "startup.store_split_read_ms"), med(s.runs, "startup.restore_ms"), med(s.runs, "peak_memory_mb"), med(s.runs, "first_save.brought_bytes"), med(s.runs, "first_save.write_ms"),
        med(s.runs, "first_save.rewritten"), med(s.runs, "rename_save.write_ms"), med(s.runs, "file_grew_bytes")])));
  }
  for (const s of result.restore || []) {
    const tabs = (pick) => s.runs.flatMap((r) => r.tabs.filter(pick).map((t) => t.attach_to_painted_ms));
    const big = (t) => t.name === "full screen";
    parts.push(`restore: ${s.scenario} (${s.runs.length} runs)\n` + table(
      ["history MB", "spawn to list: median", "max", "(restore)", "tab of lines, attach to painted: median", "max", "full-screen tab: median", "max", "its replay KiB", "peak MB"],
      [[round(s.history_bytes / MB), med(s.runs, "spawn_to_list_ms"), Math.max(...s.runs.map((r) => r.spawn_to_list_ms)), med(s.runs, "startup.restore_ms"),
        median(tabs((t) => !big(t))), Math.max(...tabs((t) => !big(t))), median(tabs(big)), Math.max(...tabs(big)),
        round(median(s.runs.flatMap((r) => r.tabs.filter(big).map((t) => t.replay_bytes))) / 1024), med(s.runs, "peak_memory_mb")]]));
  }
  return parts.join("\n\n");
}

function freeBytes(dir) {
  try { const s = fs.statfsSync(dir); return s.bavail * s.bsize; } catch (e) { return null; }
}

async function main() {
  const opt = args();
  const program = serverProgram(opt.server);
  const work = fs.mkdtempSync(path.join(opt.work || os.tmpdir(), "bt-bench-first-read-"));
  const version = execFileSync(program, ["--version"], { encoding: "utf8" }).trim();
  const result = {
    measured_at: new Date().toISOString(), runs: opt.runs,
    environment: { os: `${os.type()} ${os.release()} ${os.arch()}`, cpu: os.cpus()[0].model.trim(), cores: os.cpus().length, memory_gb: Math.round(os.totalmem() / 1073741824), node: process.version, server: version, server_program: path.basename(path.dirname(program)) },
    startup: [], replay: [], printing: [], restore: [], whole: [],
  };
  // Kept after every scenario: a run that is cut short leaves what it took.
  const save = () => { if (opt.out) fs.writeFileSync(opt.out, JSON.stringify(result, null, 2) + "\n"); };
  try {
    const sizes = opt.sizes || (opt.what === "replay" ? [0.25, 1, 10, 100] : [1, 10, 100]);
    // A scenario's store is on disk three times at most (the master, the
    // copy, the product's save beside its backup), a third larger than the
    // history each.
    const need = opt.what === "whole" ? Math.max(...sizes) * MB + 2 * 1024 * MB : Math.max(...sizes) * MB * 1.4 * 5 + 2 * 1024 * MB;
    const free = freeBytes(work);
    if (free !== null && free < need) throw new Error(`not enough free space in ${work}: ${Math.round(free / MB)} MB, and about ${Math.round(need / MB)} MB may be needed`);
    if (opt.what === "whole") {
      for (const mb of sizes) {
        process.stderr.write(`whole history: ${mb} MB\n`);
        result.whole.push(await measureWhole(program, work, mb, opt.runs));
        save();
      }
    } else if (opt.what === "acceptance") {
      const { chromium } = require("@playwright/test");
      const browser = await chromium.launch({ channel: process.env.PW_CHANNEL || "chrome", headless: !opt.headed });
      result.environment.browser = `${browser.browserType().name()} ${browser.version()}${opt.headed ? "" : " (headless)"}`;
      try {
        for (const mb of opt.printSizes || [30, 100]) {
          process.stderr.write(`printing: ${mb} MB\n`);
          result.printing.push(await measurePrinting(program, work, mb, opt.printMinutes * 60000));
          save();
        }
        if (opt.restoreAlt !== 0) {
          process.stderr.write("restore: 8 tabs\n");
          result.restore.push(await measureRestore(program, work, browser, opt.restoreAlt || 30, opt.runs));
          save();
        }
      } finally {
        await browser.close();
      }
    } else {
    if (opt.what !== "replay") {
      for (const scenario of startupScenarios(sizes)) {
        process.stderr.write(`startup: ${scenario.name}\n`);
        result.startup.push(await measureStartup(program, work, scenario, opt.runs));
        save();
      }
    }
    if (opt.what !== "startup") {
      const { chromium } = require("@playwright/test");
      const browser = await chromium.launch({ channel: process.env.PW_CHANNEL || "chrome", headless: !opt.headed });
      result.environment.browser = `${browser.browserType().name()} ${browser.version()}${opt.headed ? "" : " (headless)"}`;
      try {
        // (Plain lines beyond the default `scrollback_bytes` need the
        // setting raised to be kept at all; a full-screen program's span
        // is kept whole with the default.)
        const plain = opt.plainSizes || opt.sizes || [0.25, 1, 10];
        const alt = opt.altSizes || opt.sizes || [0.25, 1, 10, 30];
        for (const scenario of replayScenarios(plain, alt)) {
          if (opt.redraw && scenario.kind === "alt") {
            scenario.redraw = true;
            scenario.name += ", clear every 50 frames";
          }
          process.stderr.write(`replay: ${scenario.name}\n`);
          result.replay.push(await measureReplay(program, work, browser, scenario, opt.runs, opt.printMinutes * 60000));
          save();
        }
      } finally {
        await browser.close();
      }
    }
    }
  } finally {
    if (!opt.keep) fs.rmSync(work, { recursive: true, force: true });
    save();
  }
  console.log(JSON.stringify(result.environment));
  console.log(report(result));
}

if (require.main === module) {
  main().catch((e) => { console.error(e); process.exit(1); });
}

module.exports = { plainText, altFrames, writeStore, startupScenarios, replayScenarios, report, median };

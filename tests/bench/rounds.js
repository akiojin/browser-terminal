// What the server costs while it runs: processor and memory in rounds of
// three conditions (Issue #214). No packages needed: Node 22 or newer.
//
//   node tests/bench/rounds.js --server <binary>   a server of its own
//   node tests/bench/rounds.js --live              the installed one, as it runs
//     [--out result.json] [--seconds 30]
//
// --server starts that binary with an empty store, a free port and a token
// of its own, and removes it all at the end. --live reads the port and the
// token of the installed product's config (`--config <file>` names another),
// restarts nothing, opens one session of its own and closes only that one.
// The other sessions go on; how many there are is in the report, not what
// is in them.
//
// The conditions are those of round R1 (2026-12-12), so that rounds compare:
//   idle   the session is connected and prints nothing
//   tests  `node tests/term-core.test.js` again and again, 25 ms per line:
//          stands for a tool at work
//   heavy  40 rows of 120 columns drawn anew every 1/30 s
// Each is sampled once a second for 30 s, in windows of 10 s. (R1 gave up on
// a sample that was late; here it counts over the time it really took.)
//
// `cpu` is the process's user + kernel time over the elapsed time and the
// number of logical processors: a share of the whole machine, in percent.
// Memory is in MiB: `ws` the working set (the resident set elsewhere than on
// Windows), `private` the private bytes (Windows only). The limits are the
// owner's, for the machine CCS-WIN-125 (#214, 2026-12-12): cpu 1 % over a
// condition and 5 % in its worst window, ws 300 MiB. A machine with fewer
// processors shows a larger share for the same work: compare `core`, the
// share of one processor.
//
// Where a session is held by a process of its own (BT-001 FR-14), those
// processes are counted with the server: `processes` says how many.

"use strict";
const { spawn, spawnSync, execFileSync } = require("child_process");
const crypto = require("crypto");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");
const readline = require("readline");

const WINDOW = 10;
const LIMITS = { cpu: 1, window: 5, ws: 300 };
const MIB = 1024 * 1024;
const pause = (ms) => new Promise((r) => setTimeout(r, ms));
// Ctrl+C: the round ends at its next step, by the same way out as an error,
// so that its session is closed and its server gone.
let interrupted = false;
async function sleep(ms) {
  for (const end = performance.now() + ms; ;) {
    if (interrupted) throw new Error("interrupted");
    const left = end - performance.now();
    if (left <= 0) return;
    await pause(Math.min(left, 200));
  }
}

function options() {
  const out = { seconds: 30 };
  const a = process.argv.slice(2);
  for (let i = 0; i < a.length; i++) {
    if (a[i] === "--live") out.live = true;
    else if (/^--(server|out|seconds|config|load)$/.test(a[i]) && i + 1 < a.length) out[a[i].slice(2)] = a[++i];
    else throw new Error(`not understood: ${a[i]}`);
  }
  out.seconds = Number(out.seconds);
  if (!out.load && !out.live === !out.server) throw new Error("give either --server <binary> or --live");
  if (!(out.seconds >= WINDOW && out.seconds % WINDOW === 0)) throw new Error(`--seconds is a multiple of ${WINDOW}`);
  return out;
}

// --- what runs in the session -----------------------------------------------
async function load(mode, seconds) {
  // (It ends by itself, also when nobody listens any more.)
  const end = Date.now() + (seconds + 5) * 1000;
  process.stdout.write("LOAD-" + "STARTED\r\n");
  if (mode === "tests") {
    while (Date.now() < end) {
      const { stdout } = spawnSync(process.execPath, [path.join(__dirname, "..", "term-core.test.js")], { encoding: "utf8" });
      for (const line of stdout.split("\n")) {
        if (Date.now() >= end) break;
        process.stdout.write(line + "\r\n");
        await pause(25);
      }
    }
  } else {
    const start = performance.now();
    for (let frame = 0; Date.now() < end; frame++) {
      const row = String(frame).padStart(8, "0") + " " + String.fromCharCode(65 + frame % 26).repeat(110);
      process.stdout.write("\x1b[H" + Array(40).fill(row).join("\r\n"));
      // (By the clock: a timer of Windows is up to 16 ms late each time.)
      await pause(Math.max(0, start + (frame + 1) * 1000 / 30 - performance.now()));
    }
  }
  process.stdout.write("\r\nLOAD-" + "DONE\r\n");
}

// --- the processes ----------------------------------------------------------
// The holders of the sessions, where there are any: each session's directory
// says which process was started for it. Only what is not there is "none":
// a holder that cannot be read would be missing from the sum unseen.
function holders(dir) {
  const absent = (e) => { if (e.code !== "ENOENT" && e.code !== "ENOTDIR") throw e; };
  const area = path.join(dir, "pty-supervisor");
  let seats = [];
  try { seats = fs.readdirSync(area); } catch (e) { absent(e); return []; }
  return seats.map((seat) => {
    if (fs.existsSync(path.join(area, seat, "finished"))) return null;
    let text;
    try { text = fs.readFileSync(path.join(area, seat, "result"), "utf8"); } catch (e) { absent(e); return null; }
    let said = {};
    try { said = JSON.parse(text) || {}; } catch (e) { /* said below */ }
    const pid = said.started && said.started.pid;
    if (!Number.isInteger(pid)) throw new Error(`which process holds the session ${seat} cannot be read: ${JSON.stringify(said.error) || "its record is damaged"}`);
    return pid;
  }).filter(Boolean);
}

// `read()` → { cpu: s of processor time so far, ws, private: bytes }, the sum
// over `pids`.
function watch(pids) {
  const sum = (rows) => {
    if (rows.length !== pids.length || rows.some((r) => !(r.cpu >= 0 && r.ws > 0))) throw new Error("the processes cannot be read (gone, or another user's)");
    return rows.reduce((a, r) => ({ cpu: a.cpu + r.cpu, ws: a.ws + r.ws, private: r.private === null ? null : a.private + r.private }));
  };
  if (process.platform === "linux") {
    const tick = Number(execFileSync("getconf", ["CLK_TCK"], { encoding: "utf8" }));
    const page = Number(execFileSync("getconf", ["PAGESIZE"], { encoding: "utf8" }));
    return { close() {}, async read() {
      return sum(pids.map((pid) => {
        const stat = fs.readFileSync(`/proc/${pid}/stat`, "utf8");
        const f = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
        return { cpu: (Number(f[11]) + Number(f[12])) / tick, ws: Number(f[21]) * page, private: null };
      }));
    } };
  }
  if (process.platform === "darwin") {
    return { close() {}, async read() {
      const lines = execFileSync("ps", ["-o", "time=,rss=", "-p", pids.join(",")], { encoding: "utf8" }).trim().split("\n");
      return sum(lines.map((line) => {
        const [time, rss] = line.trim().split(/\s+/);
        return { cpu: time.split(":").reduce((s, part) => s * 60 + Number(part), 0), ws: Number(rss) * 1024, private: null };
      }));
    } };
  }
  // Windows: one PowerShell for the whole condition; it answers line by line.
  const shell = spawn("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command",
    `$all = @(Get-Process -Id ${pids.join(",")}); while ($null -ne [Console]::In.ReadLine()) { ` +
    "[Console]::Out.WriteLine((@($all | ForEach-Object { $_.Refresh(); if (-not $_.HasExited) { '{0} {1} {2}' -f $_.TotalProcessorTime.Ticks, $_.WorkingSet64, $_.PrivateMemorySize64 } }) -join ';')) }"],
  { stdio: ["pipe", "pipe", "inherit"] });
  shell.on("error", () => {}); // (said by the read: no line comes)
  shell.stdin.on("error", () => {});
  const lines = readline.createInterface({ input: shell.stdout })[Symbol.asyncIterator]();
  return { close() { shell.stdin.end(); }, async read() {
    shell.stdin.write("\n");
    const { value, done } = await Promise.race([lines.next(), new Promise((_, no) => setTimeout(() => no(new Error("PowerShell does not answer")), 15000).unref())]);
    if (done) throw new Error("PowerShell ended");
    return sum(value.split(";").map((row) => {
      const [ticks, ws, own] = row.split(" ").map((n) => (n ? Number(n) : NaN));
      return { cpu: ticks / 1e7, ws, private: own };
    }));
  } };
}

async function sample(process_, ws, seconds) {
  const cores = os.cpus().length;
  const out = [];
  await process_.read(); // (the first answer waits for the sampler to be up)
  let was = await process_.read(), at = performance.now();
  const start = at;
  for (let i = 1; i <= seconds; i++) {
    const got = ws.received;
    await sleep(Math.max(0, start + i * 1000 - performance.now()));
    // (The time is taken after the read, as the first one was.)
    const is = await process_.read(), now = performance.now();
    const s = (now - at) / 1000;
    const core = 100 * (is.cpu - was.cpu) / s;
    out.push({ seconds: s, core, cpu: core / cores, ws: is.ws / MIB, private: is.private === null ? null : is.private / MIB, received: ws.received - got });
    at = now; was = is;
  }
  return out;
}

function summary(samples) {
  const out = { received: samples.reduce((n, s) => n + s.received, 0) };
  const time = samples.reduce((n, s) => n + s.seconds, 0);
  for (const key of ["core", "cpu", "ws", "private"]) {
    if (samples[0][key] === null) continue;
    out[key] = { mean: samples.reduce((n, s) => n + s[key] * s.seconds, 0) / time, peak: Math.max(...samples.map((s) => s[key])) };
  }
  return out;
}

// --- the server -------------------------------------------------------------
async function ownServer(binary) {
  const port = await new Promise((resolve, reject) => {
    const s = net.createServer().once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "bt-rounds-"));
  const config = path.join(dir, "config.toml"), token = crypto.randomBytes(24).toString("hex");
  fs.writeFileSync(config, `port = ${port}\ntoken = "${token}"\nbind = "127.0.0.1"\npersist_sessions = true\n`);
  const child = spawn(path.resolve(binary), ["--config", config], { cwd: dir, env: { ...process.env, BT_NO_TRAY: "1" }, stdio: "ignore" });
  let failed = null;
  const gone = new Promise((r) => { child.once("exit", r); child.once("error", (e) => { failed = e; r(); }); });
  return { port, token, dir, failed: () => failed, async close() {
    child.kill();
    await gone;
    await pause(500);
    try { fs.rmSync(dir, { recursive: true, force: true }); } catch (e) { /* a shell may still hold it */ }
  } };
}

function installed(file) {
  const base = process.platform === "win32" ? process.env.APPDATA
    : process.platform === "darwin" ? path.join(os.homedir(), "Library", "Application Support")
    : process.env.XDG_CONFIG_HOME || path.join(os.homedir(), ".config");
  const config = path.resolve(file || path.join(base, "browser-terminal", "config.toml"));
  const text = fs.readFileSync(config, "utf8");
  const value = (key) => (text.match(new RegExp(`^\\s*${key}\\s*=\\s*["']?([^"'#\\s]+)`, "m")) || [])[1];
  if (!value("token")) throw new Error("the config names no token");
  return { port: Number(value("port") || 17337), token: value("token"), dir: path.dirname(config), failed: () => null, async close() {} };
}

async function round(opt) {
  const server = opt.live ? installed(opt.config) : await ownServer(opt.server);
  let ws = null, id = null, proc = null, open = false, lost = false;
  const headers = { Authorization: `Bearer ${server.token}` };
  const api = async (where, method = "GET") => {
    const res = await fetch(`http://127.0.0.1:${server.port}${where}`, { method, headers, signal: AbortSignal.timeout(10000) });
    if (!res.ok) throw new Error(`${method} ${where}: ${res.status}`);
    return method === "GET" ? res.json() : null;
  };
  try {
    let version = null;
    for (const until = Date.now() + 30000; !version;) {
      try { version = await api("/version"); } catch (e) { if (server.failed()) throw server.failed(); if (opt.live || Date.now() > until) throw e; await sleep(200); }
    }
    const report = { version: version.version, live: !!opt.live, at: new Date().toISOString(), platform: `${process.platform} ${os.release()}`,
      processor: os.cpus()[0].model.trim(), cores: os.cpus().length, limits: LIMITS, conditions: {} };
    ws = new WebSocket(`ws://127.0.0.1:${server.port}/ws?token=${encodeURIComponent(server.token)}&session=new`);
    ws.binaryType = "arraybuffer";
    ws.received = 0;
    let heard = performance.now(); // when the last output came
    let tail = "", said = null; // the last of the load's marks: "STARTED" or "DONE"
    ws.onmessage = ({ data }) => {
      if (typeof data === "string") {
        const message = JSON.parse(data);
        if (message.type === "session" && !id) id = message.id;
        return;
      }
      ws.received += data.byteLength;
      heard = performance.now();
      tail += Buffer.from(data).toString("latin1");
      const marks = tail.match(/LOAD-(STARTED|DONE)/g);
      if (marks) said = marks[marks.length - 1].slice(5);
      tail = tail.slice(-11);
    };
    ws.onopen = () => { open = true; };
    ws.onclose = () => { lost = true; };
    const until = async (what, ready, seconds) => {
      for (const end = Date.now() + seconds * 1000; !ready();) {
        if (lost || Date.now() > end) throw new Error(`${what} did not come`);
        await sleep(50);
      }
    };
    await until("the session", () => id, 15);
    ws.send(JSON.stringify({ type: "resize", cols: 120, rows: 40 }));
    await sleep(5000);
    await until("a quiet shell", () => performance.now() - heard > 3000, 60);
    for (const mode of ["idle", "tests", "heavy"]) {
      if (mode !== "idle") {
        said = null;
        ws.send(JSON.stringify({ type: "input", data: `node "${__filename.replace(/\\/g, "/")}" --load ${mode} --seconds ${opt.seconds}\r` }));
        await until("the load", () => said === "STARTED", 30);
        await sleep(2000);
      }
      const others = (await api("/sessions")).length - 1;
      const pids = [version.pid, ...holders(server.dir)];
      proc = watch(pids);
      const samples = await sample(proc, ws, opt.seconds);
      if (said === "DONE") throw new Error(`${mode}: the load ended before the measurement`);
      proc.close();
      const windows = [];
      for (let i = 0; i < samples.length; i += WINDOW) windows.push(summary(samples.slice(i, i + WINDOW)));
      if (lost || windows.some((w) => (w.received > 0) !== (mode !== "idle"))) throw new Error(`${mode}: the output was not what it should be`);
      const all = summary(samples), worst = Math.max(...windows.map((w) => w.cpu.mean));
      report.conditions[mode] = { others, processes: pids.length, ...all, worst_window: worst, windows,
        within: all.cpu.mean <= LIMITS.cpu && worst <= LIMITS.window && all.ws.peak <= LIMITS.ws };
      if (mode !== "idle") { await until("the end of the load", () => said === "DONE", 30); await sleep(1000); }
    }
    return report;
  } finally {
    if (proc) proc.close();
    // (Stopped before the server has said which session is this round's: it
    // is made all the same, so its name is waited for.)
    for (const end = Date.now() + 5000; opt.live && ws && !id && !lost && Date.now() < end;) await pause(50);
    let left = open && !id ? "it is not known which" : null;
    for (let i = 0; id && i < 5; i++) {
      if (i) await pause(2000);
      left = await api(`/sessions/${id}`, "DELETE").then(() => null, (e) => (/: 404$/.test(e.message) ? null : e.message));
      if (!left || !opt.live) break;
    }
    if (left && opt.live) { console.error(`the session of this round may still be open, close its tab: ${left}`); process.exitCode = 1; }
    if (ws) ws.close();
    await server.close();
  }
}

function table(report) {
  const n = (x, d = 3) => (x === undefined ? "-" : x.toFixed(d));
  const lines = [`v${report.version}, ${report.live ? "live" : "a server of its own"}, ${report.processor}, ${report.cores} logical processors, ${report.at}`, "",
    "| condition | cpu % mean / worst window | one processor % | ws MiB mean / peak | private MiB peak | received | processes | others | within the limits |",
    "|---|---|---:|---|---:|---:|---:|---:|---|"];
  for (const [name, c] of Object.entries(report.conditions)) {
    lines.push(`| ${name} | ${n(c.cpu.mean)} / ${n(c.worst_window)} | ${n(c.core.mean, 2)} | ${n(c.ws.mean, 1)} / ${n(c.ws.peak, 1)} | ${n(c.private && c.private.peak, 1)} | ${c.received} | ${c.processes} | ${c.others} | ${c.within ? "yes" : "NO"} |`);
  }
  return lines.join("\n");
}

(async () => {
  const opt = options();
  if (opt.load) return load(opt.load, opt.seconds);
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) process.on(signal, () => { interrupted = true; });
  const report = await round(opt);
  if (opt.out) fs.writeFileSync(opt.out, JSON.stringify(report, null, 1) + "\n");
  console.log(table(report));
})().catch((e) => { console.error(String(e.message || e)); process.exitCode = 1; })
  // (A socket or a sampler that does not end keeps node here no longer than this.)
  .finally(() => setTimeout(() => process.exit(), 5000).unref());

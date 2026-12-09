// What a restored session shows (Issue #124, the second field note; BT-003
// FR-41, FR-42).
//
// The product is started on a store that was made up for the test: sessions
// whose history is plain lines, and sessions that were inside a full-screen
// program (the alt screen) when the product stopped. The history of the
// second kind is kept whole from the program's start, however long (FR-37).
// The restore marker asks the page to keep the program's last screen, and
// the page is sent what it needs for that:
//
// * a history of at most `scrollback_bytes` (256 KiB): everything;
// * a longer one: the entry of the alt screen, the last `scrollback_bytes`
//   of the program's output, and the marker — not the megabytes before.
//
// Before FR-42 the page of the second case showed the restore marker and
// a prompt, and nothing of what had been on the screen.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const KIB = 1024;
const CAP = 256 * KIB; // `scrollback_bytes`, the default
const MARKER = "session restored after restart";
let server, tmp, base, wsBase, cfg;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

// `line-1` … of plain output, about `bytes` long; the last line's text.
function plain(bytes) {
  let out = "", n = 0;
  while (out.length < bytes) out += `line-${++n} compiling module::path::item\r\n`;
  return { text: out, last: `line-${n} ` };
}

// A full-screen program that was still running: the entry of the alt
// screen and frames of 30 rows, about `bytes` long; the last frame's text.
function fullScreen(bytes) {
  let out = "\x1b[?1049h\x1b[H\x1b[2J", n = 0;
  while (out.length < bytes) {
    n++;
    for (let row = 1; row <= 30; row++) out += `\x1b[${row};1H\x1b[2Kframe-${n} row ${row} working`;
  }
  return { text: out, last: `frame-${n} row 7 ` };
}

const before = "before-the-program-1\r\nbefore-the-program-2\r\n";
const SESSIONS = {
  plain: { id: "aaaa0001", ...plain(250 * KIB) },
  // Under the cap, with two lines of the main screen before the program.
  under: { id: "aaaa0002", ...(() => { const f = fullScreen(100 * KIB); return { text: before + f.text, last: f.last }; })() },
  // Over the cap: as the product keeps such a history, from the entry on.
  over: { id: "aaaa0003", ...fullScreen(300 * KIB) },
  big: { id: "aaaa0004", ...fullScreen(2 * KIB * KIB) },
};

test.beforeAll(async () => {
  test.setTimeout(120000);
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-restore-"));
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\n`);
  const record = (s, i) => ({ id: s.id, name: `shell-${i + 1}`, user_name: null, cwd: null, created_at: null, alive: true, scrollback: Buffer.from(s.text, "latin1").toString("base64") });
  fs.writeFileSync(path.join(tmp, "sessions.json"), JSON.stringify({ version: 1, sessions: Object.values(SESSIONS).map(record), past_sessions: [] }));
  base = `http://127.0.0.1:${port}`;
  wsBase = `ws://127.0.0.1:${port}`;
  await start();
});

// Start the product on the store that is in `tmp`, and wait until it
// serves the four restored sessions.
async function start() {
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  server = spawn(program, ["--config", cfg], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore" });
  const deadline = Date.now() + 60000;
  for (;;) {
    try {
      const res = await fetch(`${base}/sessions`, { headers: { Authorization: `Bearer ${TOKEN}` } });
      if (res.ok && (await res.json()).length === 4) break;
    } catch (e) { /* not listening yet */ }
    if (Date.now() > deadline) throw new Error("the server did not restore its sessions");
    await new Promise((r) => setTimeout(r, 200));
  }
}

test.afterAll(async () => {
  if (server) server.kill();
  await new Promise((r) => setTimeout(r, 300));
  try { fs.rmSync(tmp, { recursive: true, force: true }); } catch (e) { /* a shell may still hold it */ }
});

// What the server says it holds of a session, and what it sends of it.
function attach(id) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(`${wsBase}/ws?token=${TOKEN}&session=${id}`);
    ws.binaryType = "arraybuffer";
    let held = null;
    const timer = setTimeout(() => { ws.close(); reject(new Error("no replay came")); }, 20000);
    ws.onmessage = (ev) => {
      if (typeof ev.data === "string") {
        const msg = JSON.parse(ev.data);
        if (msg.type === "session") held = msg.replay_bytes;
        return;
      }
      clearTimeout(timer);
      ws.close();
      resolve({ held, sent: ev.data.byteLength, text: Buffer.from(ev.data).toString("latin1") });
    };
    ws.onerror = () => { clearTimeout(timer); reject(new Error("the test's own connection failed")); };
  });
}

// Every line the page has: its history and its screen.
async function shown(page, id) {
  await page.goto(`${base}/?token=${TOKEN}&session=${id}`);
  await page.waitForFunction(() => { try { return term.loaded === true; } catch (e) { return false; } }, null, { timeout: 30000 });
  await expect.poll(() => page.evaluate(() => term.scrollbackText() + "\n" + term.screenText()), { timeout: 20000 }).toContain(MARKER);
  return page.evaluate(() => term.scrollbackText() + "\n" + term.screenText());
}

test("a restored history of plain lines is on the page up to its last line", async ({ page }) => {
  const text = await shown(page, SESSIONS.plain.id);
  expect(text).toContain(SESSIONS.plain.last);
  expect(text.indexOf(SESSIONS.plain.last)).toBeLessThan(text.indexOf(MARKER));
});

test("under the cap, what was on the main screen before a full-screen program is on the page", async ({ page }) => {
  const text = await shown(page, SESSIONS.under.id);
  expect(text).toContain("before-the-program-2");
  expect(await page.evaluate(() => !!term.altActive), "the marker left the alt screen").toBe(false);
});

test("over the cap, the page is sent the entry and the last of a full-screen program's output, not all of it", async () => {
  for (const s of [SESSIONS.over, SESSIONS.big]) {
    const got = await attach(s.id);
    // The hello says how much follows.
    expect(got.held, s.id).toBe(got.sent);
    // The alt screen's entry, a cap of the program's output at most, the
    // marker and the new shell's first lines.
    expect(got.text.startsWith("\x1b[?1049h"), s.id).toBe(true);
    expect(got.sent, s.id).toBeGreaterThan(CAP - KIB);
    expect(got.sent, s.id).toBeLessThan(CAP + 16 * KIB);
    expect(got.text, s.id).toContain(s.last.trim());
    expect(got.text, s.id).toContain(MARKER);
    // (The history itself is longer: the store has it.)
    expect(s.text.length, s.id).toBeGreaterThan(got.sent);
  }
  // Under the cap, everything is sent.
  const under = await attach(SESSIONS.under.id);
  expect(under.sent).toBeGreaterThan(SESSIONS.under.text.length);
  expect(under.text.startsWith("before-the-program-1")).toBe(true);
  expect(under.text).toContain(SESSIONS.under.last.trim());
});

for (const [name, s] of [["under the cap (100 KiB)", SESSIONS.under], ["just over the cap (300 KiB)", SESSIONS.over], ["2 MiB", SESSIONS.big]]) {
  test(`the last screen of a full-screen program is on the page after a restore: ${name}`, async ({ page }) => {
    const text = await shown(page, s.id);
    // Every row of the program's last frame, in order, above the marker.
    const frame = /frame-(\d+) /.exec(s.last)[1];
    const lines = text.split("\n").map((l) => l.trimEnd());
    const first = lines.indexOf(`frame-${frame} row 1 working`);
    expect(first, "the first row of the last frame").toBeGreaterThanOrEqual(0);
    for (let row = 1; row <= 30; row++) expect(lines[first + row - 1]).toBe(`frame-${frame} row ${row} working`);
    expect(lines.findIndex((l) => l.includes(MARKER))).toBeGreaterThan(first + 29);
    // No row of an older frame is left among them.
    expect(lines.filter((l) => /^frame-\d+ row \d+ working$/.test(l)).length).toBe(30);
    expect(await page.evaluate(() => !!term.altActive)).toBe(false);
    // The new shell has drawn its own screen by now (on Windows the
    // console paints the whole of it): the kept rows are in the history,
    // where that does not reach.
    await page.waitForTimeout(2500);
    const later = await page.evaluate(() => term.scrollbackText().split("\n").map((l) => l.trimEnd()));
    const at = later.indexOf(`frame-${frame} row 1 working`);
    expect(at, "still there after the new shell's first screen").toBeGreaterThanOrEqual(0);
    expect(later[at + 29]).toBe(`frame-${frame} row 30 working`);
  });
}

// The same, restored once more — this time from the store the product
// itself wrote (BT-003 FR-43: `sessions.index.json` and the history files),
// not from the `sessions.json` the test made up. The program's last screen
// is history by then (FR-41): it is on the page, whole, above the first
// restore marker, and the second marker is below it.
test.describe("restored again, from the index and the history files", () => {
  let one;

  test.beforeAll(async () => {
    test.setTimeout(120000);
    one = fs.readFileSync(path.join(tmp, "sessions.json"));
    // What the new shells printed is saved a moment after it was printed.
    await new Promise((r) => setTimeout(r, 2500));
    const gone = new Promise((resolve) => server.once("exit", resolve));
    server.kill();
    await gone;
    const index = JSON.parse(fs.readFileSync(path.join(tmp, "sessions.index.json"), "utf8"));
    expect(index.version).toBe(3);
    expect(index.sessions.map((s) => s.id).sort()).toEqual(Object.values(SESSIONS).map((s) => s.id).sort());
    for (const s of index.sessions) expect(fs.existsSync(path.join(tmp, "history", s.history.file)), s.history.file).toBe(true);
    await start();
    // `sessions.json` is the file it was: this start read the index.
    expect(fs.readFileSync(path.join(tmp, "sessions.json")).equals(one)).toBe(true);
  });

  for (const [name, s] of [["under the cap (100 KiB)", SESSIONS.under], ["just over the cap (300 KiB)", SESSIONS.over], ["2 MiB", SESSIONS.big]]) {
    test(`the last screen of a full-screen program is still on the page: ${name}`, async ({ page }) => {
      await page.goto(`${base}/?token=${TOKEN}&session=${s.id}`);
      await page.waitForFunction(() => { try { return term.loaded === true; } catch (e) { return false; } }, null, { timeout: 30000 });
      const all = () => page.evaluate(() => (term.scrollbackText() + "\n" + term.screenText()).split("\n").map((l) => l.trimEnd()));
      await expect.poll(async () => (await all()).filter((l) => l.includes(MARKER)).length, { timeout: 20000 }).toBe(2);
      const lines = await all();
      const frame = /frame-(\d+) /.exec(s.last)[1];
      const first = lines.indexOf(`frame-${frame} row 1 working`);
      expect(first, "the first row of the last frame").toBeGreaterThanOrEqual(0);
      for (let row = 1; row <= 30; row++) expect(lines[first + row - 1]).toBe(`frame-${frame} row ${row} working`);
      // Once, and no row of an older frame beside it.
      expect(lines.filter((l) => /^frame-\d+ row \d+ working$/.test(l)).length).toBe(30);
      const markers = lines.map((l, i) => (l.includes(MARKER) ? i : -1)).filter((i) => i >= 0);
      expect(markers[0]).toBeGreaterThan(first + 29);
      expect(await page.evaluate(() => !!term.altActive)).toBe(false);
    });
  }

  test("a history of plain lines is on the page up to its last line, with both markers", async ({ page }) => {
    await page.goto(`${base}/?token=${TOKEN}&session=${SESSIONS.plain.id}`);
    await page.waitForFunction(() => { try { return term.loaded === true; } catch (e) { return false; } }, null, { timeout: 30000 });
    const all = () => page.evaluate(() => term.scrollbackText() + "\n" + term.screenText());
    await expect.poll(async () => (await all()).split(MARKER).length - 1, { timeout: 20000 }).toBe(2);
    expect(await all()).toContain(SESSIONS.plain.last.trim());
  });
});

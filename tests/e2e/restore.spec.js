// What a restored session shows (Issue #124, the second field note; BT-003
// FR-41).
//
// The product is started on a store that was made up for the test: sessions
// whose history is plain lines, and sessions that were inside a full-screen
// program (the alt screen) when the product stopped. The history of the
// second kind is kept whole from the program's start, however long (FR-37)
// — and what the page is sent of it after the restore depends on its size:
//
// * at most `scrollback_bytes` (256 KiB): everything. The page plays the
//   program's frames, leaves the alt screen at the restore marker, and
//   shows what was on the main screen before the program started;
// * more: the restore marker and nothing before it. The history is in the
//   store and in the session, and none of it is on the page.
//
// The last test says what a user expects to see there, and is marked as
// failing: it is the reproduction of the field note.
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
let server, tmp, base, wsBase;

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
  const cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\n`);
  const record = (s, i) => ({ id: s.id, name: `shell-${i + 1}`, user_name: null, cwd: null, created_at: null, alive: true, scrollback: Buffer.from(s.text, "latin1").toString("base64") });
  fs.writeFileSync(path.join(tmp, "sessions.json"), JSON.stringify({ version: 1, sessions: Object.values(SESSIONS).map(record), past_sessions: [] }));
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  server = spawn(program, ["--config", cfg], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore" });
  base = `http://127.0.0.1:${port}`;
  wsBase = `ws://127.0.0.1:${port}`;
  const deadline = Date.now() + 60000;
  for (;;) {
    try {
      const res = await fetch(`${base}/sessions`, { headers: { Authorization: `Bearer ${TOKEN}` } });
      if (res.ok && (await res.json()).length === 4) break;
    } catch (e) { /* not listening yet */ }
    if (Date.now() > deadline) throw new Error("the server did not restore its sessions");
    await new Promise((r) => setTimeout(r, 200));
  }
});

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

test("over the cap, the history of a full-screen program is held by the session and not sent to the page", async () => {
  for (const s of [SESSIONS.over, SESSIONS.big]) {
    const got = await attach(s.id);
    // Held: the whole of what the store had, and the marker.
    expect(got.held, s.id).toBeGreaterThan(s.text.length);
    // Sent: from the marker's leaving of the alt screen on — no frame.
    expect(got.sent, s.id).toBeLessThan(4 * KIB);
    expect(got.text, s.id).toContain(MARKER);
    expect(got.text, s.id).not.toContain("frame-");
  }
  // (Under the cap, everything is sent.)
  const under = await attach(SESSIONS.under.id);
  expect(under.sent).toBe(under.held);
  expect(under.text).toContain(SESSIONS.under.last.trim());
});

for (const [name, s] of [["just over the cap (300 KiB)", SESSIONS.over], ["2 MiB", SESSIONS.big]]) {
  test(`the last screen of a full-screen program is on the page after a restore: ${name}`, async ({ page }) => {
    const text = await shown(page, s.id);
    // Issue #124: today the page has the marker and the new prompt, and
    // nothing of what the program had on show. What it should have is for
    // the owner to decide; this test asks for the least — the last frame.
    test.fail(true, "Issue #124: a restored full-screen history over the cap shows only the restore marker");
    expect(text).toContain(s.last.trim());
  });
}

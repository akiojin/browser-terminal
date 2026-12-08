// Opening the page never starts a session by itself (Issue #111), in a real
// browser against the Rust server (built in rust/: `cargo build`;
// BT_E2E_SERVER names another binary):
//  - the URL the tray's "Open in browser" opens — /?token=<token>, no
//    session named — shows a session that is open already, however often
//    it is opened, and the number of sessions stays what it was;
//  - it is the session this browser showed last;
//  - with no session open the page says so and starts none;
//  - a session starts when it is asked for: the + button, or session=new.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
let server, tmp, base;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-"));
  const port = await freePort();
  const cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = false\n`);
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  server = spawn(program, ["--config", cfg], {
    env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore",
  });
  base = `http://127.0.0.1:${port}`;
  const deadline = Date.now() + 20000;
  for (;;) {
    try {
      const res = await fetch(`${base}/version`, { headers: { Authorization: `Bearer ${TOKEN}` } });
      if (res.ok) break;
    } catch (e) { /* not listening yet */ }
    if (Date.now() > deadline) throw new Error("the server did not start");
    await new Promise((r) => setTimeout(r, 200));
  }
});

test.afterAll(async () => {
  if (server) server.kill();
  await new Promise((r) => setTimeout(r, 300));
  try { fs.rmSync(tmp, { recursive: true, force: true }); } catch (e) { /* a shell may still hold it */ }
});

const auth = { headers: { Authorization: `Bearer ${TOKEN}` } };
const sessions = async () => (await fetch(`${base}/sessions`, auth)).json();
const ids = async () => (await sessions()).map((s) => s.id).sort();
// What the tray's "Open in browser" opens (rust/src/tray/desktop.rs, `page_url`).
const trayUrl = () => `${base}/?token=${TOKEN}`;
const activeTab = (page) => page.locator("#tabs .tab.active");
const settle = () => new Promise((r) => setTimeout(r, 1000));
// The connection state: the dot's label ("connected — …", "no session — …").
const status = (page) => page.locator("#dot");

// The page as the tray opens it, in a tab of its own; resolves once the
// page has said what it shows (a session, or that none is open).
async function openFromTray(context) {
  const page = await context.newPage();
  const asked = [];
  page.on("websocket", (ws) => asked.push(new URL(ws.url()).searchParams.get("session")));
  await page.goto(trayUrl());
  await expect(status(page)).toHaveAttribute("aria-label", /^(connected|no session)/, { timeout: 20000 });
  return { page, asked };
}

test.afterEach(async () => {
  for (const s of await sessions()) await fetch(`${base}/sessions/${s.id}`, { method: "DELETE", ...auth });
});

test("with no session open, the page says so and starts none; + starts one", async ({ context }) => {
  expect(await ids()).toEqual([]);
  for (let i = 0; i < 3; i++) {
    const { page, asked } = await openFromTray(context);
    await expect(status(page)).toHaveAttribute("aria-label", /^no session/);
    await expect(page.locator("#term")).toContainText("No open session. Use + to start one");
    await expect(page.locator("#tabs .tab")).toHaveCount(0);
    await settle();
    // The page did not even ask for a session.
    expect(asked).toEqual([]);
    expect(await ids()).toEqual([]);
    if (i < 2) await page.close();
    else {
      // The explicit request: the + button.
      await page.locator("#new").click();
      await expect(page.locator("#tabs .tab")).toHaveCount(1);
      await expect.poll(async () => (await ids()).length).toBe(1);
      expect(asked).toEqual(["new"]);
    }
  }
});

test("opened again and again, the page shows an open session and the sessions stay as many", async ({ context }) => {
  // Two sessions, started by asking for them.
  const first = await context.newPage();
  await first.goto(`${trayUrl()}&session=new`);
  await expect(first.locator("#tabs .tab")).toHaveCount(1);
  await first.locator("#new").click();
  await expect(first.locator("#tabs .tab")).toHaveCount(2);
  await expect(status(first)).toHaveAttribute("aria-label", /^connected/);
  const before = await ids();
  expect(before.length).toBe(2);

  for (let i = 0; i < 4; i++) {
    const { page, asked } = await openFromTray(context);
    await expect(status(page)).toHaveAttribute("aria-label", /^connected/);
    await expect(page.locator("#tabs .tab")).toHaveCount(2);
    await expect(activeTab(page)).toHaveCount(1);
    await settle();
    // It asked for a session that was there, never for a new one.
    expect(asked.length).toBeGreaterThan(0);
    for (const id of asked) expect(before).toContain(id);
    expect(await ids()).toEqual(before);
    // The address names the session now, as after any attach.
    expect(before).toContain(new URL(page.url()).searchParams.get("session"));
    await page.close();
  }
  // The page opened by its session's own address starts nothing either.
  await first.goto(`${trayUrl()}&session=${new URL(first.url()).searchParams.get("session")}`);
  await expect(status(first)).toHaveAttribute("aria-label", /^connected/);
  await settle();
  expect(await ids()).toEqual(before);
});

test("the session shown is the one this browser showed last", async ({ context }) => {
  const first = await context.newPage();
  await first.goto(`${trayUrl()}&session=new`);
  await expect(first.locator("#tabs .tab")).toHaveCount(1);
  await first.locator("#new").click();
  await expect(first.locator("#tabs .tab")).toHaveCount(2);
  await expect(status(first)).toHaveAttribute("aria-label", /^connected/);
  const shown = (page) => new URL(page.url()).searchParams.get("session");
  const [older, newer] = (await sessions()).map((s) => s.id);
  await expect.poll(() => shown(first)).toBe(newer);

  // The newer one was shown last…
  let opened = await openFromTray(context);
  await expect.poll(() => shown(opened.page)).toBe(newer);
  await opened.page.close();

  // …and after going to the older tab, that one.
  await first.locator("#tabs .tab").first().click();
  await expect.poll(() => shown(first)).toBe(older);
  await expect(status(first)).toHaveAttribute("aria-label", /^connected/);
  opened = await openFromTray(context);
  await expect.poll(() => shown(opened.page)).toBe(older);
  await opened.page.close();

  // When that session is closed, an open one is shown — not a new one.
  await fetch(`${base}/sessions/${older}`, { method: "DELETE", ...auth });
  opened = await openFromTray(context);
  await expect.poll(() => shown(opened.page)).toBe(newer);
  await settle();
  expect(await ids()).toEqual([newer]);
});

test("session=new in the address is an explicit request and starts one session, once", async ({ context }) => {
  const page = await context.newPage();
  await page.goto(`${trayUrl()}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect(status(page)).toHaveAttribute("aria-label", /^connected/);
  const before = await ids();
  expect(before.length).toBe(1);
  // The address no longer says "new": opened again, it shows the same session.
  expect(new URL(page.url()).searchParams.get("session")).toBe(before[0]);
  await page.goto(`${trayUrl()}&session=${before[0]}`);
  await expect(status(page)).toHaveAttribute("aria-label", /^connected/);
  await settle();
  expect(await ids()).toEqual(before);
});

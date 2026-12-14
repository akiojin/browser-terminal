// A session nothing was typed into is not kept (Issue #248, BT-003 FR-82),
// in a real browser against the Rust server (built in rust/: `cargo build`;
// BT_E2E_SERVER names another binary):
//  - a new tab that is closed with nothing typed into it is not among the
//    past sessions — what the page says on its own to the shell (answers
//    to its queries, focus reports) is not typing;
//  - a tab into which one command was typed is kept as before, and can be
//    opened again with its history.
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
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-empty-"));
  const port = await freePort();
  const cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\n`);
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  server = spawn(program, ["--config", cfg], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore" });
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

const auth = { Authorization: `Bearer ${TOKEN}` };
const sessions = async () => (await fetch(`${base}/sessions`, { headers: auth })).json();
const past = async () => (await (await fetch(`${base}/past-sessions`, { headers: auth })).json()).sessions;
const screenText = (page) => page.locator("#term").innerText();

test.afterEach(async () => {
  for (const s of await sessions()) await fetch(`${base}/sessions/${s.id}`, { method: "DELETE", headers: auth });
});

// A page with two sessions; the second one is on show. Returns its id.
async function openTwo(page) {
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await screenText(page)).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.locator("#new").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  await expect(page.locator("#tabs .tab.active")).toHaveCount(1);
  await expect.poll(async () => (await screenText(page)).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.waitForTimeout(1500); // the shell's line editor is up
  return page.locator("#tabs .tab.active").getAttribute("data-id");
}

// Type a line that prints `word` (built from two pieces, so that the echo
// of the typed line is not taken for the output), and wait for it.
async function typeAndSee(page, word) {
  const cut = Math.ceil(word.length / 2);
  await page.locator("#termwrap").click();
  await page.keyboard.type(`echo ${word.slice(0, cut)}""${word.slice(cut)}`);
  await page.keyboard.press("Enter");
  await expect.poll(async () => (await screenText(page)).split("\n").some((l) => l.trim() === word), { timeout: 15000 }).toBe(true);
}

test("a new tab closed with nothing typed into it is not among the past sessions", async ({ page }) => {
  const before = (await past()).length;
  // What the page sends to its sessions.
  const sent = [];
  page.on("websocket", (ws) => ws.on("framesent", (f) => { if (typeof f.payload === "string" && f.payload.startsWith("{")) sent.push(JSON.parse(f.payload)); }));
  const id = await openTwo(page);
  const number = await page.locator("#tabs .tab.active .tnum").innerText();
  // The page is looked at and left, the pointer moves, the wheel turns:
  // none of it is typing.
  await page.locator("#termwrap").hover();
  await page.mouse.wheel(0, 200);
  await page.evaluate(() => { window.dispatchEvent(new Event("blur")); window.dispatchEvent(new Event("focus")); });
  await page.waitForTimeout(500);
  // Whatever the page sent as input, it said that nobody typed it. (On
  // Windows the console asks the terminal at its start, and for focus
  // reports: there is always something.)
  const input = sent.filter((m) => m.type === "input");
  expect(input.filter((m) => m.auto !== true)).toEqual([]);
  if (process.platform === "win32") expect(input.length).toBeGreaterThan(0);
  await page.locator("#tabs .tab.active .tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  // Not a tab, and not a past session: on the server…
  expect((await sessions()).map((s) => s.id)).not.toContain(id);
  expect((await past()).map((s) => s.id)).not.toContain(id);
  expect(await past()).toHaveLength(before);
  // …and in the page's list.
  await page.locator("#more").click();
  await page.locator("#past").click();
  await expect(page.locator("#pastlist")).toBeVisible();
  await expect(page.locator("#pastlist .prow", { hasText: number })).toHaveCount(0);
  await page.locator("#tabsclose").click();
  // The tab that is left works.
  await typeAndSee(page, "other-tab-works");
});

test("a tab into which one command was typed is kept, and opens again with its history", async ({ page }) => {
  const id = await openTwo(page);
  const number = await page.locator("#tabs .tab.active .tnum").innerText();
  await typeAndSee(page, "kept-because-typed");
  await page.locator("#tabs .tab.active .tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  expect((await past()).map((s) => s.id)).toContain(id);
  // Opened again from the page's list: a tab with the history and the marker.
  await page.locator("#more").click();
  await page.locator("#past").click();
  const row = page.locator("#pastlist .prow", { hasText: number });
  await expect(row).toHaveCount(1);
  await row.locator(".preopen").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  const all = () => page.evaluate(() => term.scrollbackText() + "\n" + term.screenText());
  await expect.poll(all, { timeout: 30000 }).toContain("session reopened");
  expect((await all()).split("\n").some((l) => l.trim() === "kept-because-typed")).toBe(true);
  expect((await past()).map((s) => s.id)).not.toContain(id);
  // Opened again and closed with nothing typed: it has a history, and stays.
  const again = await page.locator("#tabs .tab.active").getAttribute("data-id");
  await page.locator("#tabs .tab.active .tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  expect((await past()).map((s) => s.id)).toContain(again);
});

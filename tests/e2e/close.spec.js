// The × of a tab (Issue #120, BT-003 FR-23).
//
// The × ends the session and moves it to the past sessions. When that
// cannot be done — the server does not answer the request, or refuses it —
// the page says so, and the session stays usable: the request used to be
// waited for without end, with the page's connection to the session let go
// first, so that neither a second × nor anything typed did anything, and
// nothing said why.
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
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-close-"));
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

test("the × of a tab ends its session and moves it to the past sessions", async ({ page }) => {
  const id = await openTwo(page);
  const number = await page.locator("#tabs .tab.active .tnum").innerText();
  // (Something is typed into it: a tab nothing was typed into is not kept
  // — BT-003 FR-82, tests/e2e/empty-session.spec.js.)
  await typeAndSee(page, "typed-into-it");
  await page.locator("#tabs .tab.active .tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect(page.locator(`#tabs .tab[data-id="${id}"]`)).toHaveCount(0);
  // The other tab is the one on show now, and it works.
  await expect(page.locator("#tabs .tab.active")).toHaveCount(1);
  await typeAndSee(page, "other-tab-works");
  // The server agrees: one open session, the closed one among the past.
  expect((await sessions()).map((s) => s.id)).not.toContain(id);
  expect((await past()).map((s) => s.id)).toContain(id);
  // …and the page lists it there.
  await page.locator("#more").click();
  await page.locator("#past").click();
  await expect(page.locator("#pastlist .prow", { hasText: number })).toHaveCount(1);
  await page.locator("#tabsclose").click();

  // A tab that is not on show closes the same way; the one on show stays.
  await page.locator("#new").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  const shown = await page.locator("#tabs .tab.active").getAttribute("data-id");
  await page.locator("#tabs .tab:not(.active) .tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  expect(await page.locator("#tabs .tab.active").getAttribute("data-id")).toBe(shown);
  expect(await past()).toHaveLength(2);
});

test("a close the server does not answer: the tab says it is closing, the session stays usable, and the failure is said", async ({ page }) => {
  test.setTimeout(90000);
  const id = await openTwo(page);
  // The request reaches nobody and gets no answer (as on the machine where
  // the × did nothing: the server never saw the close).
  const held = [];
  let asked = 0;
  await page.route(/\/sessions\/[^/]+\/close/, (route) => { asked++; held.push(route); });

  const tab = page.locator(`#tabs .tab[data-id="${id}"]`);
  await tab.locator(".tclose").click();
  // At once: the tab says that it is being closed.
  await expect(tab).toHaveClass(/closing/);
  await expect(tab).toHaveAttribute("aria-busy", "true");
  await expect(tab.locator(".tclose")).toHaveAttribute("title", /Closing/);
  // While the answer is waited for, the session is still there and still
  // takes what is typed.
  await typeAndSee(page, "typed-while-closing");
  // A second × is not a second request; the tab goes on saying it is closing.
  await tab.locator(".tclose").click();
  await expect(tab).toHaveClass(/closing/);
  expect(asked).toBe(1);

  // No answer within the time the page waits: it says so, where it is seen.
  await expect(page.locator("#errbar")).toBeVisible({ timeout: 20000 });
  await expect(page.locator("#errtext")).toContainText("Could not close");
  await expect(page.locator("#errtext")).toContainText("did not answer");
  await expect(page.locator("#errtext")).toContainText("still open");
  // The tab is as it was before the ×, and its session works.
  await expect(tab).toHaveCount(1);
  await expect(tab).not.toHaveClass(/closing/);
  await expect(tab).toHaveClass(/active/);
  await typeAndSee(page, "typed-after-the-failure");
  expect((await sessions()).map((s) => s.id)).toContain(id);

  // The server answers again: the × closes the tab.
  await page.unroute(/\/sessions\/[^/]+\/close/);
  for (const route of held) await route.abort().catch(() => {});
  await tab.locator(".tclose").click();
  await expect(tab).toHaveCount(0);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  expect((await past()).map((s) => s.id)).toContain(id);
});

test("a close the server refuses, or that cannot be sent, is said, and the session stays usable", async ({ page }) => {
  const id = await openTwo(page);
  const tab = page.locator(`#tabs .tab[data-id="${id}"]`);

  await page.route(/\/sessions\/[^/]+\/close/, (route) => route.fulfill({ status: 500, body: "" }));
  await tab.locator(".tclose").click();
  await expect(page.locator("#errbar")).toBeVisible();
  await expect(page.locator("#errtext")).toContainText("Could not close");
  await expect(page.locator("#errtext")).toContainText("500");
  await expect(tab).toHaveCount(1);
  await expect(tab).not.toHaveClass(/closing/);
  await typeAndSee(page, "typed-after-500");
  await page.locator("#errdismiss").click();
  await expect(page.locator("#errbar")).toBeHidden();

  await page.unroute(/\/sessions\/[^/]+\/close/);
  await page.route(/\/sessions\/[^/]+\/close/, (route) => route.abort("connectionrefused"));
  await tab.locator(".tclose").click();
  await expect(page.locator("#errbar")).toBeVisible();
  await expect(page.locator("#errtext")).toContainText("could not be reached");
  await expect(tab).toHaveCount(1);
  await typeAndSee(page, "typed-after-refusal");
  expect((await sessions()).map((s) => s.id)).toContain(id);
});

test("a session whose connection is gone says so: what is typed is not dropped in silence", async ({ page }) => {
  // The page's connections to the server go through the test: they can be
  // cut, and new ones refused.
  const live = [];
  let refuse = false;
  await page.routeWebSocket(/\/ws\?/, (ws) => {
    if (refuse) { ws.close({ code: 1011, reason: "refused by the test" }); return; }
    ws.connectToServer();
    live.push(ws);
  });
  await openTwo(page);
  await typeAndSee(page, "typed-while-connected");
  await expect(page.locator("#loading")).toBeHidden();

  refuse = true;
  for (const ws of live) await ws.close({ code: 1011, reason: "cut by the test" }).catch(() => {});
  // Said over the screen, which stays readable; the buttons that send
  // input are off.
  await expect(page.locator("#loading")).toBeVisible();
  await expect(page.locator("#loading")).toHaveAttribute("data-state", "failed");
  await expect(page.locator("#loadtitle")).toContainText(/connection was lost|Not connected/);
  await page.locator("#more").click();
  for (const action of ["#ctrlc", "#ctrld", '[data-action="paste"]']) {
    await expect(page.locator(action)).toBeDisabled();
    await expect(page.locator(action)).toHaveAttribute("data-reason", "not connected");
  }
  await page.keyboard.press("Escape");
  expect(await screenText(page)).toContain("typed-while-connected");
  // Typing now: the page still says that there is no connection.
  await page.locator("#termwrap").click();
  await page.keyboard.type("x");
  await expect(page.locator("#loading")).toBeVisible();
  await expect(page.locator("#loading")).toHaveAttribute("data-state", "failed");
  // The server can be reached again: the button brings the session back.
  refuse = false;
  await page.locator("#loadretry").click();
  await expect(page.locator("#loading")).toBeHidden();
  await expect(page.locator("#ctrlc")).toBeEnabled();
});

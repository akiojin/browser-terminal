// A tab in which a program runs is not closed without asking (Issue #190;
// BT-003 FR-76, BT-009 FR-38).
//
// The tabs' "shells" are Node programs (profiles of the config): one that
// starts a child process — a shell in which a program runs — and one that
// starts none — a shell at its prompt. Against the Rust server built in
// rust/ (`cargo build`; BT_E2E_SERVER names another binary).
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const AUTH = { Authorization: `Bearer ${TOKEN}` };
let server, tmp, base, cfg, program;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}
const toml = (s) => JSON.stringify(s); // (a JSON string is a TOML basic string)

async function start() {
  server = spawn(program, ["--config", cfg], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore" });
  const deadline = Date.now() + 20000;
  for (;;) {
    try {
      const res = await fetch(`${base}/sessions`, { headers: AUTH });
      if (res.ok) break;
    } catch (e) { /* not listening yet */ }
    if (Date.now() > deadline) throw new Error("the server did not start");
    await new Promise((r) => setTimeout(r, 200));
  }
}
async function stop() {
  if (!server) return;
  // (One that has ended already says "exit" no more: it is not waited for.)
  if (server.exitCode === null && server.signalCode === null) {
    const gone = new Promise((r) => server.once("exit", r));
    server.kill();
    await gone;
  }
  server = null;
}

test.beforeAll(async () => {
  tmp = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-closeask-")));
  const busy = path.join(tmp, "busy.js");
  fs.writeFileSync(busy, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
const child = require("child_process").spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], { stdio: "ignore" });
process.on("exit", () => { try { child.kill(); } catch (e) {} });
process.stdout.write("READY busy\\r\\n");
// (Any key ends the child: the "program" is over, the "shell" is at its prompt.)
process.stdin.on("data", () => { child.kill(); child.once("exit", () => process.stdout.write("DONE\\r\\n")); });
`);
  const idle = path.join(tmp, "idle.js");
  fs.writeFileSync(idle, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
process.stdout.write("READY idle\\r\\n");
process.stdin.on("data", () => {});
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "busy"
program = ${toml(process.execPath)}
args = [${toml(busy)}]

[[profiles]]
name = "idle"
program = ${toml(process.execPath)}
args = [${toml(idle)}]
`);
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  base = `http://127.0.0.1:${port}`;
  await start();
});
test.afterAll(async () => {
  await stop();
  await new Promise((r) => setTimeout(r, 300));
  try { fs.rmSync(tmp, { recursive: true, force: true }); } catch (e) { /* a shell may still hold it */ }
});

test.afterEach(async () => {
  const list = await (await fetch(`${base}/sessions`, { headers: AUTH })).json();
  for (const s of list) await fetch(`${base}/sessions/${s.id}`, { method: "DELETE", headers: AUTH });
});

const sessions = async () => (await fetch(`${base}/sessions`, { headers: AUTH })).json();
const api = (method, url, body) => fetch(`${base}${url}`, { method, headers: { ...AUTH, "Content-Type": "application/json" }, body: body === undefined ? undefined : JSON.stringify(body) });
const allText = (page) => page.evaluate(() => term.scrollbackText() + "\n" + term.screenText());
const transcript = async (id) => (await (await fetch(`${base}/api/transcript?session=${id}&since=0`, { headers: AUTH })).json()).text;


const tab = (page, id) => page.locator(`#tabs .tab[data-id="${id}"]`);
const ids = async () => (await sessions()).map((s) => s.id);
const past = async () => (await (await fetch(`${base}/past-sessions`, { headers: AUTH })).json()).sessions.map((s) => s.id);
async function opened(page, profile) {
  const info = await (await api("POST", "/api/sessions", { profile })).json();
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY " + profile);
  return info;
}

test("a tab in which a program runs is closed only after the page has asked", async ({ page }) => {
  const info = await opened(page, "busy");
  const dlg = page.locator("#closedlg");
  // ×: the page asks, and nothing is closed.
  await tab(page, info.id).locator(".tclose").click();
  await expect(dlg).toBeVisible();
  await expect(page.locator("#closetitle")).toHaveText("A program is running in " + info.name);
  await expect(page.locator("#closenote")).toContainText("Closing the tab ends it.");
  await expect(page.locator("#closenote")).toContainText("Past sessions");
  await expect(page.locator("#closeno")).toBeFocused();
  await page.screenshot({ path: test.info().outputPath("close-ask.png") });
  expect(await ids()).toEqual([info.id]);
  // Cancel: the tab is as it was — shown, alive, not "closing" — and takes keys.
  await page.locator("#closeno").click();
  await expect(dlg).toBeHidden();
  await expect(tab(page, info.id)).toHaveClass(/active/);
  await expect(tab(page, info.id)).not.toHaveClass(/closing/);
  expect((await sessions())[0].alive).toBe(true);
  expect(await past()).not.toContain(info.id);
  // Esc is Cancel too.
  await tab(page, info.id).locator(".tclose").click();
  await expect(dlg).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(dlg).toBeHidden();
  expect(await ids()).toEqual([info.id]);
  // "Close the tab": closed, and kept as a past session.
  await tab(page, info.id).locator(".tclose").click();
  await page.locator("#closeyes").click();
  await expect(dlg).toBeHidden();
  await expect(page.locator("#tabs .tab")).toHaveCount(0, { timeout: 10000 });
  expect(await ids()).toEqual([]);
  expect(await past()).toContain(info.id);
  await expect(page.locator("#err")).toBeHidden();
});

test("a tab whose shell runs nothing is closed at once; so is one whose program has ended", async ({ page }) => {
  const idle = await opened(page, "idle");
  await tab(page, idle.id).locator(".tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(0, { timeout: 10000 });
  await expect(page.locator("#closedlg")).toBeHidden();
  expect(await ids()).toEqual([]);
  // The program of a tab ends: no question any more.
  const busy = await opened(page, "busy");
  await page.locator("#ime").focus();
  await page.waitForTimeout(1000);
  await page.keyboard.type("x");
  await expect.poll(() => allText(page), { timeout: 15000 }).toContain("DONE");
  await tab(page, busy.id).locator(".tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(0, { timeout: 10000 });
  await expect(page.locator("#closedlg")).toBeHidden();
  expect(await ids()).toEqual([]);
});

test("the server leaves a session in which a program runs alone when it is asked to, and only then", async () => {
  const busy = await (await api("POST", "/api/sessions", { profile: "busy" })).json();
  const idle = await (await api("POST", "/api/sessions", { profile: "idle" })).json();
  await expect.poll(async () => await transcript(busy.id), { timeout: 30000 }).toContain("READY busy");
  await expect.poll(async () => await transcript(idle.id), { timeout: 30000 }).toContain("READY idle");
  // The token first.
  expect((await fetch(`${base}/sessions/${busy.id}/close?unless=running`, { method: "POST" })).status).toBe(401);
  // Both ways of ending a session: refused with 409, and the session is there.
  const close = await api("POST", `/sessions/${busy.id}/close?unless=running`);
  expect(close.status).toBe(409);
  expect(await close.json()).toEqual({ running: true });
  expect((await api("DELETE", `/sessions/${busy.id}?unless=running`)).status).toBe(409);
  expect((await ids()).sort()).toEqual([busy.id, idle.id].sort());
  expect((await sessions()).every((s) => s.alive)).toBe(true);
  // One that runs nothing is closed; one that is not there is 404.
  expect((await api("POST", `/sessions/${idle.id}/close?unless=running`)).status).toBe(200);
  expect((await api("POST", `/sessions/nope/close?unless=running`)).status).toBe(404);
  // Without the parameter — and with another value — it is closed, as it always was.
  expect((await api("POST", `/sessions/${busy.id}/close?unless=other`)).status).toBe(200);
  expect(await ids()).toEqual([]);
  // (Past sessions of the tests before are there too.) The one in which a
  // program ran is kept; the one that ran nothing, and into which nothing
  // was typed, is not (BT-003 FR-82).
  expect(await past()).toContain(busy.id);
  expect(await past()).not.toContain(idle.id);
});

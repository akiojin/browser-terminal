// Profiles (Issue #176; BT-006 FR-28, BT-003 FR-70, BT-009 FR-25): the
// config names shells, and a tab is opened with one of them — from the
// page, by the agent API — and gets it again when the product is started
// again.
//
// The "shells" of the profiles are a Node program that says how it was
// started, so the test is the same on every platform. Against the Rust
// server built in rust/ (`cargo build`; BT_E2E_SERVER names another binary).
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const AUTH = { Authorization: `Bearer ${TOKEN}` };
let server, tmp, base, cfg, program, work;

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
  const gone = new Promise((r) => server.once("exit", r));
  server.kill();
  await gone;
  server = null;
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-profiles-"));
  work = path.join(tmp, "work dir");
  fs.mkdirSync(work);
  const said = path.join(tmp, "said.js");
  fs.writeFileSync(said, `
process.stdout.write("STARTED args=" + JSON.stringify(process.argv.slice(2)) + " in=" + require("path").basename(process.cwd()) + "\\r\\n");
process.stdin.resume();
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "said"
program = ${toml(process.execPath)}
args = [${toml(said)}, "one", "two words"]
cwd = ${toml(work)}

[[profiles]]
name = "plain said"
program = ${toml(process.execPath)}
args = [${toml(said)}]

[[profiles]]
name = "no program"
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

test("the page lists the profiles beside +, and a tab opened with one runs that profile's program", async ({ page }) => {
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  const first = (await sessions())[0];
  expect(first.profile, "+ opens what it always opened").toBeNull();
  // The list: the shell of +, then the profiles of the config that are whole.
  await expect(page.locator("#newwith")).toBeVisible();
  await page.locator("#newwith").click();
  await expect(page.locator("#profmenu")).toBeVisible();
  await expect(page.locator("#profmenu button")).toHaveText(["Default shell", "said", "plain said"]);
  await page.screenshot({ path: test.info().outputPath("profiles-menu.png") });
  // Esc closes it and opens nothing.
  await page.keyboard.press("Escape");
  await expect(page.locator("#profmenu")).toBeHidden();
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  // By keyboard: down to the first profile, Enter.
  await page.locator("#newwith").click();
  await expect(page.locator("#profmenu button").first()).toBeFocused(); // (the list is asked for anew each time)
  await page.keyboard.press("ArrowDown");
  await expect(page.locator('#profmenu button[data-profile="said"]')).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page.locator("#profmenu")).toBeHidden();
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  // Its program, with its arguments, in its directory.
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain('STARTED args=["one","two words"] in=work dir');
  const list = await sessions();
  expect(list.map((s) => s.profile)).toEqual([null, "said"]);
  expect(list[1].name, "its label is a label like the others").toMatch(/^shell-\d+$/);
  await expect(page.locator("#tabs .tab.active")).toHaveAttribute("data-id", list[1].id);
  await expect(page.locator("#tabs .tab.active")).toHaveAttribute("title", /\(said\)$/);
  await expect(page.locator(`#tabs .tab[data-id="${first.id}"]`)).not.toHaveAttribute("title", /\(/);
  // The other profile, by the mouse; then + again: the default shell.
  await page.locator("#newwith").click();
  await page.locator('#profmenu button[data-profile="plain said"]').click();
  await expect(page.locator("#tabs .tab")).toHaveCount(3);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("STARTED args=[] in=");
  await page.locator("#new").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(4);
  await expect.poll(async () => (await sessions()).map((s) => s.profile)).toEqual([null, "said", "plain said", null]);
  // The page typed into the tab of the profile: the keys are the terminal's again.
  await expect(page.locator("#ime")).toBeFocused();
});

test("a server without profiles shows no list: + is all there is", async ({ page }) => {
  await page.route("**/profiles*", (route) => route.fulfill({ json: [] }));
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await page.waitForTimeout(500);
  await expect(page.locator("#newwith")).toBeHidden();
});

test("the agent API opens a tab with a profile, refuses a name the config does not have, and the tab keeps its profile over a restart", async () => {
  expect(await (await fetch(`${base}/profiles`, { headers: AUTH })).json()).toEqual([{ name: "said" }, { name: "plain said" }]);
  expect((await fetch(`${base}/profiles`)).status).toBe(401);
  const made = await api("POST", "/api/sessions", { name: "agent", profile: "said" });
  expect(made.status).toBe(200);
  const info = await made.json();
  expect([info.name, info.profile]).toEqual(["agent", "said"]);
  await expect.poll(() => transcript(info.id), { timeout: 30000 }).toContain('STARTED args=["one","two words"] in=work dir');
  // A name the config does not have: 400, and nothing is made.
  const refused = await api("POST", "/api/sessions", { profile: "nope" });
  expect(refused.status).toBe(400);
  expect(await refused.json()).toEqual({ error: "no such profile: nope" });
  expect((await sessions()).map((s) => s.id)).toEqual([info.id]);
  // The product is started again: the tab is there, with its profile, and its program runs anew.
  await new Promise((r) => setTimeout(r, 1500)); // (the save of the output)
  // (Stopped by a kill where there are no signals: once the store has the tab.)
  await expect.poll(() => {
    try { return JSON.parse(fs.readFileSync(path.join(tmp, "sessions.index.json"), "utf8")).sessions.map((s) => [s.id, s.profile]); } catch (e) { return null; }
  }, { timeout: 30000 }).toEqual([[info.id, "said"]]);
  await stop();
  await start();
  const back = await sessions();
  expect(back.map((s) => [s.id, s.profile, s.alive])).toEqual([[info.id, "said", true]]);
  await expect.poll(async () => (await transcript(info.id)).split("STARTED args=").length - 1, { timeout: 30000 }).toBeGreaterThanOrEqual(1);
});
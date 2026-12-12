// A new tab in the directory of another one (Issue #187; BT-003 FR-73,
// BT-009 FR-35).
//
// The first tab's "shell" is a Node program that goes to a directory of
// its own and says so (OSC 7; a profile of the config); the new tab is
// the shell of +.
// Against the Rust server built in rust/ (`cargo build`; BT_E2E_SERVER
// names another binary).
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
  // (One that has ended already says "exit" no more: it is not waited for.)
  if (server.exitCode === null && server.signalCode === null) {
    const gone = new Promise((r) => server.once("exit", r));
    server.kill();
    await gone;
  }
  server = null;
}

let there;
test.beforeAll(async () => {
  tmp = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-samecwd-")));
  there = path.join(tmp, "work here");
  fs.mkdirSync(there);
  const mover = path.join(tmp, "mover.js");
  fs.writeFileSync(mover, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
process.chdir(process.argv[2]);
// (Where it is now is told as a shell tells it: OSC 7.)
const at = process.cwd().replace(/\\\\/g, "/");
process.stdout.write("\\x1b]7;file://" + (at.startsWith("/") ? "" : "/") + encodeURI(at) + "\\x07READY " + process.cwd() + "\\r\\n");
process.stdin.on("data", (d) => process.stdout.write("GOT " + Buffer.from(d).toString("hex") + "\\r\\n"));
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "mover"
program = ${toml(process.execPath)}
args = [${toml(mover)}, ${toml(there)}]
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

const listed = async () => (await (await api("GET", "/api/sessions")).json());
const same = (a, b) => path.resolve(a).toLowerCase() === path.resolve(b).toLowerCase();
const cwdOf = async (id) => ((await listed()).find((s) => s.id === id) || {}).cwd || "";

test("a new tab is opened in the directory another tab is in: by the tab's menu, and by the API", async ({ page }) => {
  const first = await (await api("POST", "/api/sessions", { profile: "mover" })).json();
  // The server comes to know where the program went.
  await expect.poll(async () => same(await cwdOf(first.id), there), { timeout: 30000 }).toBe(true);
  const plain = await (await api("POST", "/api/sessions", {})).json();
  expect(same(plain.cwd, there)).toBe(false); // (a tab of + starts elsewhere)
  await page.goto(`${base}/?token=${TOKEN}&session=${plain.id}`);
  await expect(page.locator(".tab")).toHaveCount(2);
  // The menu of the first tab (not the one on show): a new tab where that one is.
  await page.locator(`.tab[data-id="${first.id}"]`).click({ button: "right" });
  await expect(page.locator("#tabmenu")).toBeVisible();
  await page.screenshot({ path: test.info().outputPath("menu.png") });
  await page.locator("#tabmenu").getByText("New tab in this directory").click();
  await expect(page.locator(".tab")).toHaveCount(3);
  await expect.poll(async () => (await listed()).length, { timeout: 15000 }).toBe(3);
  const made = (await listed()).find((s) => s.id !== first.id && s.id !== plain.id);
  expect(same(made.cwd, there)).toBe(true);
  expect(made.profile == null).toBe(true); // (the shell of +)
  // It is the tab on show, and the page says where it is.
  await expect(page.locator(".tab.active")).toHaveAttribute("data-id", made.id);
  await expect(page.locator("header #cwd")).toHaveCount(0);
  await page.locator("#alltabs").click();
  await expect(page.locator(`#tabslist .tpick[data-id="${made.id}"] .pmeta`)).toContainText("work here");
  await page.keyboard.press("Escape");
  await expect(page.locator("#ime")).toBeFocused();
  // The shell itself is there: it is asked.
  await page.locator("#ime").focus();
  await page.waitForTimeout(1000);
  await page.keyboard.type("pwd"); // (a shell whose prompt names the directory has said it already)
  await page.keyboard.press("Enter");
  await expect.poll(async () => (await transcript(made.id)).replace(/\s+/g, " "), { timeout: 20000 }).toContain("work here");
  // A tab opened with + afterwards starts where every tab starts.
  await page.locator("#new").click();
  await expect(page.locator(".tab")).toHaveCount(4);
  await expect.poll(async () => (await listed()).length, { timeout: 15000 }).toBe(4);
  const next = (await listed())[3];
  expect(same(next.cwd, plain.cwd)).toBe(true);
  // By the API: with the id of a session; one that is not there is refused.
  const byApi = await (await api("POST", "/api/sessions", { cwd_of: first.id })).json();
  expect(same(byApi.cwd, there)).toBe(true);
  const refused = await api("POST", "/api/sessions", { cwd_of: "nope" });
  expect(refused.status).toBe(400);
  expect((await refused.json()).error).toBe("no such session: nope");
  expect((await listed()).length).toBe(5);
});
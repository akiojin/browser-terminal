// The title a program gives its terminal (OSC 0 / 2), on the tabs
// (Issue #184; BT-003 FR-72, BT-009 FR-32).
//
// The "shell" is a Node program that sets a title when it starts and
// another when it is sent a key (a profile of the config). Against the
// Rust server built in rust/ (`cargo build`; BT_E2E_SERVER names another
// binary).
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

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-title-"));
  const titled = path.join(tmp, "titled.js");
  fs.writeFileSync(titled, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
const first = process.argv[2];
if (first) process.stdout.write("\\x1b]0;" + first + "\\x07");
process.stdout.write("READY\\r\\n");
process.stdin.on("data", (d) => {
  const key = d.toString();
  if (key === "2") process.stdout.write("\\x1b]2;second <b>title</b>\\x1b\\\\");
  else if (key === "0") process.stdout.write("\\x1b]0;\\x07");
  process.stdout.write("GOT " + key + "\\r\\n");
});
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "titled"
program = ${toml(process.execPath)}
args = [${toml(titled)}, "vim README.md"]

[[profiles]]
name = "untitled"
program = ${toml(process.execPath)}
args = [${toml(titled)}]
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

const listed = async (id) => (await (await fetch(`${base}/sessions`, { headers: AUTH })).json()).find((s) => s.id === id);
const tab = (page, id) => page.locator(`#tabs .tab[data-id="${id}"]`);

test("a tab without a name shows the program's title after its number; the list and the tooltip have it", async ({ page }) => {
  const titled = await (await api("POST", "/api/sessions", { profile: "titled" })).json();
  const plain = await (await api("POST", "/api/sessions", { profile: "untitled" })).json();
  await page.goto(`${base}/?token=${TOKEN}&session=${titled.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  // The server lists it; the page shows it (it reads the list every 5 s).
  await expect.poll(async () => (await listed(titled.id)).title, { timeout: 15000 }).toBe("vim README.md");
  // A program that sets none has none — but a Windows console gives every program one: its path.
  // (The console's comes with the program's first output: it is waited for.)
  if (process.platform === "win32") await expect.poll(async () => (await listed(plain.id)).title.toLowerCase(), { timeout: 15000 }).toContain("node");
  else expect((await listed(plain.id)).title).toBe("");
  const label = (await listed(titled.id)).name;
  await expect(tab(page, titled.id).locator(".ttitle")).toHaveText("vim README.md", { timeout: 15000 });
  await expect(tab(page, titled.id).locator(".tnum")).toHaveText(label);
  await expect(tab(page, titled.id)).toHaveAttribute("title", `${label} (titled) — vim README.md`);
  // The tab of the program that set none is as it was: the path a Windows console gives is not shown.
  await page.waitForTimeout(5500); // (the page has read the list again)
  await expect(tab(page, plain.id).locator(".ttitle")).toBeHidden();
  await expect(tab(page, plain.id)).toHaveAttribute("title", `${(await listed(plain.id)).name} (untitled)`);
  // The browser's own title is the tab's number, as it was.
  expect(await page.title()).not.toContain("vim");
  await page.screenshot({ path: test.info().outputPath("title-on-tab.png") });
  // Another title (OSC 2, ended by ST): the tab follows; markup in it is text. The tab is the same element (not built again).
  await tab(page, titled.id).evaluate((el) => { el.dataset.same = "yes"; });
  await page.locator("#ime").focus();
  await page.waitForTimeout(1000);
  await page.keyboard.type("2");
  await expect(tab(page, titled.id).locator(".ttitle")).toHaveText("second <b>title</b>", { timeout: 15000 });
  expect(await tab(page, titled.id).locator(".ttitle b").count()).toBe(0);
  expect(await tab(page, titled.id).getAttribute("data-same")).toBe("yes");
  // The list of the tabs finds it by its title.
  await page.keyboard.press("Alt+Shift+F");
  await page.locator("#tabsq").fill("second title");
  await expect(page.locator("#tabslist .tpick")).toHaveCount(1);
  await expect(page.locator("#tabslist .tpick")).toHaveAttribute("data-id", titled.id);
  await page.keyboard.press("Escape");
  // An empty title takes it away.
  await page.waitForTimeout(600);
  await page.keyboard.type("0");
  await expect(tab(page, titled.id).locator(".ttitle")).toBeHidden({ timeout: 15000 });
  expect((await listed(titled.id)).title).toBe("");
  await expect(tab(page, titled.id)).toHaveAttribute("title", `${label} (titled)`);
});

test("a tab with a name keeps its name: the title is in the tooltip only", async ({ page }) => {
  const titled = await (await api("POST", "/api/sessions", { profile: "titled" })).json();
  await page.goto(`${base}/?token=${TOKEN}&session=${titled.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  await expect(tab(page, titled.id).locator(".ttitle")).toHaveText("vim README.md", { timeout: 15000 });
  const label = (await listed(titled.id)).name;
  // Name it (F2 on the tab).
  await tab(page, titled.id).focus();
  await page.keyboard.press("F2");
  await expect(page.locator("#renameinput")).toBeVisible();
  await page.locator("#renameinput").fill("Editor");
  await page.keyboard.press("Enter");
  await expect(tab(page, titled.id).locator(".tuser")).toHaveText("Editor", { timeout: 15000 });
  await expect(tab(page, titled.id).locator(".ttitle")).toHaveCount(0);
  await expect(tab(page, titled.id)).toHaveAttribute("title", `${label} · Editor (titled) — vim README.md`);
  expect(await listed(titled.id)).toMatchObject({ name: label, user_name: "Editor", title: "vim README.md" });
});
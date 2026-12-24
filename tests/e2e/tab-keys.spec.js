// The keys for the tabs (Issue #181; BT-009 FR-29): Alt+Shift+T opens a
// tab, Alt+Shift+Left / Right go to the tab before / after.
//
// The "shell" is a Node program that says the bytes it is sent (a profile
// of the config), so that what reaches the program can be seen. Against
// the Rust server built in rust/ (`cargo build`; BT_E2E_SERVER names
// another binary).
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const AUTH = { Authorization: `Bearer ${TOKEN}` };
// The name of that key on the keyboard of the machine the browser runs on (Issue #246).
const ALT = process.platform === "darwin" ? "Option" : "Alt";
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
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-tabkeys-"));
  const bytes = path.join(tmp, "bytes.js");
  fs.writeFileSync(bytes, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
process.stdout.write("READY " + process.argv[2] + "\\r\\n");
process.stdin.on("data", (d) => process.stdout.write("GOT " + Buffer.from(d).toString("hex") + "\\r\\n"));
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "one"
program = ${toml(process.execPath)}
args = [${toml(bytes)}, "one"]

[[profiles]]
name = "two"
program = ${toml(process.execPath)}
args = [${toml(bytes)}, "two"]

[[profiles]]
name = "three"
program = ${toml(process.execPath)}
args = [${toml(bytes)}, "three"]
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

// Three tabs, the page on the first.
const open = async (page) => {
  const ids = [];
  for (const profile of ["one", "two", "three"]) ids.push((await (await api("POST", "/api/sessions", { profile })).json()).id);
  await page.goto(`${base}/?token=${TOKEN}&session=${ids[0]}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY one");
  await expect(page.locator("#tabs .tab")).toHaveCount(3);
  return ids;
};
const active = (page) => page.locator("#tabs .tab.active").getAttribute("data-id");

test("Alt+Shift+Right and Left go round the tabs, and the program does not get the keys", async ({ page }) => {
  const ids = await open(page);
  await page.keyboard.press("Alt+Shift+ArrowRight");
  await expect.poll(() => active(page)).toBe(ids[1]);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY two");
  await expect(page.locator("#ime")).toBeFocused();
  await page.keyboard.press("Alt+Shift+ArrowRight");
  await expect.poll(() => active(page)).toBe(ids[2]);
  await page.keyboard.press("Alt+Shift+ArrowRight");
  await expect.poll(() => active(page), { message: "round the end" }).toBe(ids[0]);
  await page.keyboard.press("Alt+Shift+ArrowLeft");
  await expect.poll(() => active(page), { message: "and round the start" }).toBe(ids[2]);
  await page.keyboard.press("Alt+Shift+ArrowLeft");
  await expect.poll(() => active(page)).toBe(ids[1]);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY two");
  // The keys next to them still go to the program: Alt+Left (CSI 1;3D), Shift+Right (CSI 1;2C).
  await page.waitForTimeout(1000); // (just after a switch the page holds keys back for a moment: Issue #78)
  await page.keyboard.press("Alt+ArrowLeft");
  await page.keyboard.press("Shift+ArrowRight");
  // (Two keys can reach the program in one read, and so in one line: the bytes are read in a row.)
  const got = async (id) => (await transcript(id)).split("\n").filter((l) => l.startsWith("GOT ")).map((l) => l.slice(4).trim()).join("");
  await expect.poll(() => got(ids[1]), { timeout: 30000 }).toContain("1b5b313b3344" + "1b5b313b3243");
  // None of the three programs was sent an Alt+Shift+arrow (CSI 1;4C / 1;4D).
  for (const id of ids) {
    const text = await transcript(id);
    expect(text, id).not.toContain("1b5b313b3443");
    expect(text, id).not.toContain("1b5b313b3444");
  }
});

test("Alt+Shift+T opens a tab, as + does, and the keys are said where they can be found", async ({ page }) => {
  const ids = await open(page);
  await expect(page.locator("#new")).toHaveAttribute("title", `New session (${ALT}+Shift+T)`);
  await page.keyboard.press("Alt+Shift+T");
  await expect(page.locator("#tabs .tab")).toHaveCount(4);
  const list = await (await fetch(`${base}/sessions`, { headers: AUTH })).json();
  expect(list.length).toBe(4);
  expect(list[3].profile, "the shell of +").toBeNull();
  await expect.poll(() => active(page)).toBe(list[3].id);
  await expect(page.locator("#ime")).toBeFocused();
  // The program of the tab that was shown did not get the key (ESC T).
  expect(await transcript(ids[0])).not.toContain("GOT 1b54");
  // The panel of the settings lists the keys.
  await page.locator("#settings").click();
  await expect(page.locator("#setkeys")).toContainText("New tab");
  await expect(page.locator("#setkeys")).toContainText("Previous tab");
  await expect(page.locator("#setkeys")).toContainText("Next tab");
  await expect(page.locator('#keylist .keyset[data-action="new"]')).toHaveText(`${ALT}+Shift+T`);
  await page.screenshot({ path: test.info().outputPath("keys-in-settings.png") });
});

test("the keys work from the search field and from the row of tabs, and not under a dialog", async ({ page }) => {
  const ids = await open(page);
  // From the search field.
  await page.locator("#find").click();
  await expect(page.locator("#findq")).toBeFocused();
  await page.keyboard.press("Alt+Shift+ArrowRight");
  await expect.poll(() => active(page)).toBe(ids[1]);
  // From a tab of the row that has the focus.
  await page.locator(`#tabs .tab[data-id="${ids[1]}"]`).focus();
  await page.keyboard.press("Alt+Shift+ArrowRight");
  await expect.poll(() => active(page)).toBe(ids[2]);
  // While a tab is being named the keys are the field's: no tab is gone to, and the name typed so far stays.
  await page.locator(`#tabs .tab[data-id="${ids[2]}"]`).dblclick();
  await expect(page.locator("#renameinput")).toBeVisible();
  await page.keyboard.type("half a na");
  await page.keyboard.press("Alt+Shift+ArrowRight");
  await page.waitForTimeout(400);
  expect(await active(page)).toBe(ids[2]);
  await expect(page.locator("#renameinput")).toBeVisible();
  await expect(page.locator("#renameinput")).toHaveValue("half a na");
  await page.keyboard.press("Escape");
  // With a tab's menu open they do nothing either.
  await page.locator(`#tabs .tab[data-id="${ids[0]}"]`).click({ button: "right" });
  await expect(page.locator("#tabmenu")).toBeVisible();
  await page.keyboard.press("Alt+Shift+ArrowLeft");
  await page.keyboard.press("Alt+Shift+T");
  await page.waitForTimeout(400);
  expect(await active(page)).toBe(ids[2]);
  await expect(page.locator("#tabs .tab")).toHaveCount(3);
  await page.keyboard.press("Escape");
  await expect(page.locator("#tabmenu")).toBeHidden();
  // More takes the keys until it closes.
  await page.locator("#more").click();
  await page.keyboard.press("Alt+Shift+ArrowLeft");
  await page.keyboard.press("Alt+Shift+T");
  await page.keyboard.press("Control+Shift+F");
  await expect(page.locator("#moremenu")).toBeVisible();
  await expect(page.locator("#tabs .tab")).toHaveCount(3);
  expect(await active(page)).toBe(ids[2]);
  await page.keyboard.press("Escape");
  await expect(page.locator("#ime")).toBeFocused();
  // Under the dialog of the past sessions nothing moves, and no tab is opened.
  await page.locator(`#tabs .tab[data-id="${ids[0]}"] .tclose`).click();
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  await page.locator("#more").click();
  await page.locator("#past").click();
  await expect(page.locator("#tabsdlg")).toBeVisible();
  await page.keyboard.press("Alt+Shift+ArrowLeft");
  await page.keyboard.press("Alt+Shift+T");
  await page.waitForTimeout(400);
  expect(await active(page)).toBe(ids[2]);
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  await page.keyboard.press("Escape");
  // With one tab left there is nowhere to go.
  await page.locator(`#tabs .tab[data-id="${ids[1]}"] .tclose`).click();
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await page.keyboard.press("Alt+Shift+ArrowRight");
  await page.waitForTimeout(300);
  expect(await active(page)).toBe(ids[2]);
});
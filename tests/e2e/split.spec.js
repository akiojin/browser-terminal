// Two panes side by side (Issue #185; BT-009 FR-33): the page's terminal
// on the left, another session on the right.
//
// The "shell" is a Node program that says the bytes it is sent and the
// size it is given (a profile of the config). Against the Rust server
// built in rust/ (`cargo build`; BT_E2E_SERVER names another binary).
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
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-split-"));
  const bytes = path.join(tmp, "bytes.js");
  fs.writeFileSync(bytes, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
process.stdout.write("READY " + process.argv[2] + "\\r\\n");
process.stdout.on("resize", () => process.stdout.write("SIZE " + process.stdout.columns + "x" + process.stdout.rows + "\\r\\n"));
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
const tab = (page, id) => page.locator(`#tabs .tab[data-id="${id}"]`);
// The page in the side pane.
const side = (page) => page.frames().find((f) => /[?&]pane=1/.test(f.url()));
const sideText = async (page) => { const f = side(page); return f ? f.evaluate(() => (typeof term === "undefined" ? "" : term.screenText())).catch(() => "") : ""; };
const cols = (where) => where.evaluate(() => term.cols);
const showToTheSide = async (page, id) => {
  await tab(page, id).click({ button: "right" });
  await page.locator("#tabmenu").getByText("Show to the side").click();
  await expect(page.locator("#sidepane")).toBeVisible();
};
// (Just after a switch, or a new focus, the page holds keys back for a moment: Issue #78.)
const settle = (page) => page.waitForTimeout(1000);

test("a tab is shown to the side: two terminals, each with its own typing and its own size", async ({ page }) => {
  const ids = await open(page);
  const whole = await cols(page);
  await expect(page.locator("#sidepane")).toBeHidden();
  await showToTheSide(page, ids[1]);
  await expect.poll(() => sideText(page), { timeout: 30000 }).toContain("READY two");
  // The pane is a terminal and nothing else; its head says which tab it is.
  expect(await side(page).evaluate(() => getComputedStyle(document.querySelector("header")).display)).toBe("none");
  await expect(page.locator("#sidename")).toContainText((await (await fetch(`${base}/sessions`, { headers: AUTH })).json()).find((s) => s.id === ids[1]).name);
  await expect(tab(page, ids[1])).toHaveClass(/side/);
  await expect(page.locator("#split")).toHaveAttribute("aria-pressed", "true");
  expect(await active(page)).toBe(ids[0]);
  // Each has the columns of its own half, and its shell was told.
  await expect.poll(() => cols(page)).toBeLessThan(whole * 0.6);
  const left = await cols(page);
  await expect.poll(() => cols(side(page))).toBeLessThan(whole * 0.6);
  const right = await cols(side(page));
  expect(left + right).toBeLessThanOrEqual(whole);
  expect(left + right).toBeGreaterThan(whole - 8);
  await expect.poll(() => transcript(ids[0]), { timeout: 15000 }).toContain(`SIZE ${left}x`);
  await expect.poll(() => transcript(ids[1]), { timeout: 15000 }).toContain(`SIZE ${right}x`);
  await page.screenshot({ path: test.info().outputPath("split.png") });
  // Typing on the left goes to the left's program only.
  await page.locator("#term").click();
  await expect(page.locator("#termwrap")).toHaveClass(/focused/);
  await expect(page.locator("#sidepane")).not.toHaveClass(/focused/);
  await settle(page);
  await page.keyboard.type("a");
  await expect.poll(() => transcript(ids[0]), { timeout: 15000 }).toContain("GOT 61");
  expect(await transcript(ids[1])).not.toContain("GOT ");
  // A click in the right pane: typing goes to the right's program only, and the pane says it has it.
  await page.locator("#sideframe").click();
  await expect(page.locator("#sidepane")).toHaveClass(/focused/);
  await expect(page.locator("#termwrap")).not.toHaveClass(/focused/);
  await settle(page);
  await page.keyboard.type("b");
  await expect.poll(() => transcript(ids[1]), { timeout: 15000 }).toContain("GOT 62");
  expect(await transcript(ids[0])).not.toContain("GOT 62");
  // What the side's program wrote while it is shown there is not "new output" on its tab.
  await page.waitForTimeout(1500);
  expect(await tab(page, ids[1]).getAttribute("data-mark")).toBeNull();
  // The × of the pane closes the pane, not the tab; the terminal has the whole width again.
  await page.locator("#sideclose").click();
  await expect(page.locator("#sidepane")).toBeHidden();
  await expect(page.locator("#tabs .tab")).toHaveCount(3);
  await expect(tab(page, ids[1])).not.toHaveClass(/side/);
  await expect.poll(() => cols(page)).toBe(whole);
  await expect(page.locator("#ime")).toBeFocused();
});

test("Alt+Shift+P goes from pane to pane, and the keys of the tabs work from the side pane", async ({ page }) => {
  const ids = await open(page);
  // Without a side pane the key is the program's (ESC P).
  await page.locator("#term").click();
  await settle(page);
  await page.keyboard.press("Alt+Shift+P");
  await expect.poll(() => transcript(ids[0]), { timeout: 15000 }).toContain("GOT 1b50");
  await showToTheSide(page, ids[1]);
  await expect.poll(() => sideText(page), { timeout: 30000 }).toContain("READY two");
  await page.locator("#term").click();
  await settle(page);
  // (The console draws its screen again when its size changes: what it says of the key before is counted now.)
  const said = (text) => text.split("GOT 1b50").length - 1;
  const before = said(await transcript(ids[0]));
  await page.keyboard.press("Alt+Shift+P");
  await expect(page.locator("#sidepane")).toHaveClass(/focused/);
  await settle(page);
  await page.keyboard.type("r");
  await expect.poll(() => transcript(ids[1]), { timeout: 15000 }).toContain("GOT 72");
  await page.keyboard.press("Alt+Shift+P");
  await expect(page.locator("#termwrap")).toHaveClass(/focused/);
  await settle(page);
  await page.keyboard.type("l");
  await expect.poll(() => transcript(ids[0]), { timeout: 15000 }).toContain("GOT 6c");
  // Neither program got the key itself while there were two panes.
  expect(said(await transcript(ids[0]))).toBe(before);
  expect(await transcript(ids[1])).not.toContain("1b50");
  // From the side pane: Alt+Shift+Right is the outer page's — the left pane goes to the next tab
  // (the one in the side pane comes to the left: the pane closes).
  await page.keyboard.press("Alt+Shift+P");
  await expect(page.locator("#sidepane")).toHaveClass(/focused/);
  await page.keyboard.press("Alt+Shift+ArrowLeft");
  await expect.poll(() => active(page)).toBe(ids[2]);
  await expect(page.locator("#sidepane")).toBeVisible();
  expect(await transcript(ids[1])).not.toContain("1b5b313b3444");
});

test("the border is dragged, and kept; Split chooses a tab; a tab that leaves takes the pane with it", async ({ page }) => {
  const ids = await open(page);
  // Split, with the list of the tabs: the tab that is shown is not offered.
  await page.locator("#split").click();
  await expect(page.locator("#tabsdlg")).toBeVisible();
  await expect(page.locator("#tabstitle")).toHaveText("Show to the side");
  expect(await page.locator("#tabslist .tpick").evaluateAll((els) => els.map((el) => el.dataset.id))).toEqual([ids[1], ids[2]]);
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Enter");
  await expect(page.locator("#sidepane")).toBeVisible();
  await expect.poll(() => sideText(page), { timeout: 30000 }).toContain("READY three");
  expect(await active(page)).toBe(ids[0]);
  // Drag the border to the left: the left pane has fewer columns, the right one more.
  const before = [await cols(page), await cols(side(page))];
  const box = await page.locator("#panesplit").boundingBox();
  const panes = await page.locator("#panes").boundingBox();
  await page.mouse.move(box.x + box.width / 2, box.y + 100);
  await page.mouse.down();
  await page.mouse.move(panes.x + panes.width * 0.3, box.y + 120, { steps: 5 });
  await page.mouse.up();
  await expect.poll(() => cols(page)).toBeLessThan(before[0] - 5);
  await expect.poll(() => cols(side(page))).toBeGreaterThan(before[1] + 5);
  const kept = Number(await page.evaluate(() => localStorage.getItem("bt.split")));
  expect(kept).toBeGreaterThan(0.27);
  expect(kept).toBeLessThan(0.33);
  // It cannot be dragged away; the keyboard moves it; a double click makes halves.
  await page.mouse.move(panes.x + panes.width * 0.3, box.y + 120);
  await page.mouse.down();
  await page.mouse.move(panes.x + 2, box.y + 120, { steps: 3 });
  await page.mouse.up();
  expect(Number(await page.evaluate(() => localStorage.getItem("bt.split")))).toBe(0.2);
  await page.locator("#panesplit").focus();
  await page.keyboard.press("ArrowRight");
  expect(Number(await page.evaluate(() => localStorage.getItem("bt.split")))).toBe(0.22);
  await page.locator("#panesplit").dblclick();
  expect(Number(await page.evaluate(() => localStorage.getItem("bt.split")))).toBe(0.5);
  // A reload: the pane is back, with the same tab.
  await page.goto(`${base}/?token=${TOKEN}&session=${ids[0]}`);
  await expect(page.locator("#sidepane")).toBeVisible({ timeout: 15000 });
  await expect.poll(() => sideText(page), { timeout: 30000 }).toContain("READY three");
  await expect(tab(page, ids[2])).toHaveClass(/side/);
  // The tab of the side pane, chosen in the row: it comes to the left, and the pane closes.
  await tab(page, ids[2]).click();
  await expect.poll(() => active(page)).toBe(ids[2]);
  await expect(page.locator("#sidepane")).toBeHidden();
  // Shown to the side again, and its tab closed: the pane goes, the left stays.
  await showToTheSide(page, ids[1]);
  await expect.poll(() => sideText(page), { timeout: 30000 }).toContain("READY two");
  await tab(page, ids[1]).locator(".tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  await expect(page.locator("#sidepane")).toBeHidden({ timeout: 15000 });
  expect(await active(page)).toBe(ids[2]);
  await expect(page.locator("#split")).toHaveAttribute("aria-pressed", "false");
  // With one tab there is nothing to show beside it: Split says so.
  await tab(page, ids[0]).locator(".tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await page.locator("#split").click();
  await expect(page.locator("#tabsdlg")).toBeHidden();
  await expect(page.locator("#tabnote")).toContainText("open a second tab first");
});
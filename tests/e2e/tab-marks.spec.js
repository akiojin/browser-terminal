// A tab nobody is looking at says what happened in it (Issue #174; BT-003
// FR-68, FR-69; BT-009 FR-24): it printed something, its bell rang — and a
// shell that ended and took its tab with it is named to the pages that
// were not looking.
//
// The programs run in real shells through real PTYs. Against the Rust
// server built in rust/ (`cargo build`; BT_E2E_SERVER names another binary).
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
let server, tmp, base, reader;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-marks-"));
  // Prints when it is told to ("o": a line, "b": the bell), and by itself
  // a line and then the bell a while after "g" — time enough to look away.
  reader = path.join(tmp, "marks.js").replace(/\\/g, "/");
  fs.writeFileSync(reader, `
process.stdin.setRawMode(true);
process.stdin.resume();
process.stdout.write("READY\\r\\n");
process.stdin.on("data", (d) => {
  const k = String.fromCharCode(d[0]);
  if (k === "o") process.stdout.write("LINE\\r\\n");
  if (k === "b") process.stdout.write("\\x07");
  if (k === "t") process.stdout.write("\\x1b]0;a title\\x07");
  if (k === "g") {
    process.stdout.write("GOING\\r\\n");
    setTimeout(() => process.stdout.write("\\x1b]0;a title\\x07LATER\\r\\n"), 2500);
    setTimeout(() => process.stdout.write("\\x07"), 6000);
  }
  if (d[0] === 4) process.exit(0); // Ctrl+D
});
`);
  fs.writeFileSync(path.join(tmp, "wait.js"), `setTimeout(() => {}, 3000);\n`);  const port = await freePort();
  const cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = false\n`);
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

test.afterEach(async () => {
  const list = await (await fetch(`${base}/sessions`, { headers: { Authorization: `Bearer ${TOKEN}` } })).json();
  for (const s of list) await fetch(`${base}/sessions/${s.id}`, { method: "DELETE", headers: { Authorization: `Bearer ${TOKEN}` } });
});

const AUTH = { Authorization: `Bearer ${TOKEN}` };
const api = (method, url, body) => fetch(`${base}${url}`, { method, headers: { ...AUTH, "Content-Type": "application/json" }, body: body === undefined ? undefined : JSON.stringify(body) });
const sessions = async () => (await fetch(`${base}/sessions`, { headers: AUTH })).json();
const marksOf = async () => (await sessions()).map((s) => [s.unseen, s.bell]);
const allText = (page) => page.evaluate(() => term.scrollbackText() + "\n" + term.screenText());
const tab = (page, id) => page.locator(`#tabs .tab[data-id="${id}"]`);
const chip = (page, id) => page.locator(`#tabs .tgroup[data-group="${id}"]`);

// A page with one tab, a shell in it, typed into as a person does.
async function openShell(page) {
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.waitForTimeout(1500); // the shell's line editor is up
  return (await sessions())[0].id;
}
async function run(page, line, until) {
  await page.keyboard.type(line);
  await page.keyboard.press("Enter");
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain(until);
}
// A second tab, from the page's +: the page shows it and the first is left.
async function openSecond(page, first) {
  await page.locator("#new").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  await expect(page.locator("#tabs .tab.active")).not.toHaveAttribute("data-id", first);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  return page.locator("#tabs .tab.active").getAttribute("data-id");
}

test("a tab that is not looked at is marked when it prints and when its bell rings, until it is shown", async ({ page }) => {
  const a = await openShell(page);
  await run(page, `node "${reader}"`, "READY\n");
  // Looked at: nothing is marked, whatever it prints.
  await page.keyboard.press("o");
  await page.keyboard.press("b");
  await expect.poll(() => allText(page)).toContain("LINE");
  expect(await marksOf()).toEqual([[false, false]]);
  // It is told to print in a while, and the page goes to another tab.
  await page.keyboard.press("g");
  await expect.poll(() => allText(page)).toContain("GOING");
  await page.waitForTimeout(300);
  const b = await openSecond(page, a);
  expect((await sessions()).map((s) => s.id)).toEqual([a, b]);
  await expect(tab(page, a)).not.toHaveAttribute("data-mark", /./);
  // It prints (a title, whose BEL is no bell, and a line): marked for output.
  await expect(tab(page, a)).toHaveAttribute("data-mark", "output", { timeout: 8000 });
  await expect(tab(page, a)).toHaveAttribute("title", /new output$/);
  expect(await marksOf()).toEqual([[true, false], [false, false]]);
  const marked = await tab(page, a).elementHandle();
  // Its bell rings: marked for the bell — and the tab is the one that was there.
  await expect(tab(page, a)).toHaveAttribute("data-mark", "bell", { timeout: 8000 });
  await expect(tab(page, a)).toHaveAttribute("title", /the bell rang$/);
  expect(await marksOf()).toEqual([[true, true], [false, false]]);
  expect(await marked.evaluate((el) => el.isConnected), "a mark builds no tab again").toBe(true);
  await expect(tab(page, b)).not.toHaveAttribute("data-mark", /./);
  await page.screenshot({ path: test.info().outputPath("tab-bell.png") });
  // Folded into a group, the group's label says it for its tab.
  const g = (await (await api("POST", "/groups", { sessions: [a], name: "work" })).json()).id;
  await expect(chip(page, g)).toBeVisible();
  await expect(chip(page, g)).not.toHaveAttribute("data-mark", /./); // (open: its tab says it)
  await chip(page, g).click();
  await expect(chip(page, g)).toHaveClass(/collapsed/);
  await expect(chip(page, g)).toHaveAttribute("data-mark", "bell");
  await expect(chip(page, g)).toHaveAttribute("title", /the bell rang in it$/);
  await page.screenshot({ path: test.info().outputPath("group-bell.png") });
  // (Opened elsewhere: a page that opens a folded group goes to it — BT-009 FR-48 — and its tab is looked at.)
  await api("PATCH", `/groups/${g}`, { collapsed: false });
  await expect(chip(page, g)).not.toHaveClass(/collapsed/);
  // Another page lists it marked as well.
  const other = await page.context().newPage();
  await other.goto(`${base}/?token=${TOKEN}&session=${b}`);
  await expect(tab(other, a)).toHaveAttribute("data-mark", "bell");
  // Shown: the mark goes — here, and in the other page, at once.
  await page.bringToFront();
  await tab(page, a).click();
  await expect(tab(page, a)).toHaveClass(/active/);
  await expect(tab(page, a)).not.toHaveAttribute("data-mark", /./);
  await expect(tab(other, a)).not.toHaveAttribute("data-mark", /./, { timeout: 3000 });
  await expect.poll(marksOf).toEqual([[false, false], [false, false]]);
  // The tab the other page shows is looked at: this page does not mark it… and
  // the one this page left is not marked while it prints nothing.
  await tab(page, b).click();
  await expect(tab(page, b)).toHaveClass(/active/);
  await page.waitForTimeout(1500);
  expect(await marksOf()).toEqual([[false, false], [false, false]]);
  await other.close();
});

test("the bell of the tab that is shown is put in the browser tab's title while the page is not looked at", async ({ page }) => {
  await openShell(page);
  await run(page, `node "${reader}"`, "READY\n");
  const plain = await page.title();
  // In front of the user: a bell changes nothing.
  await page.evaluate(() => { document.hasFocus = () => true; });
  await page.keyboard.press("b");
  await page.keyboard.press("o");
  await expect.poll(() => allText(page)).toContain("LINE");
  expect(await page.title()).toBe(plain);
  // The window is not the one in front (as far as the page can tell).
  await page.evaluate(() => { document.hasFocus = () => false; });
  // The BEL that ends a title is no bell.
  await page.keyboard.press("t");
  await page.keyboard.press("o");
  await expect.poll(async () => (await allText(page)).split("LINE").length).toBe(3);
  expect(await page.title()).toBe(plain);
  await page.keyboard.press("b");
  await expect.poll(() => page.title()).toBe("\ud83d\udd14 " + plain);
  // Looked at again: the title is the title.
  await page.evaluate(() => { delete document.hasFocus; window.dispatchEvent(new Event("focus")); });
  await page.bringToFront();
  await expect.poll(() => page.title()).toBe(plain);
});

test("a shell that ends takes its tab with it, and the page that was not looking is told which", async ({ page }) => {
  const a = await openShell(page);
  const b = await openSecond(page, a);
  await page.waitForTimeout(1500);
  const name = (await sessions()).find((s) => s.id === b).name;
  // The second tab's shell will end in a moment; the page goes back to the first.
  await page.keyboard.type(`node "${path.join(tmp, "wait.js").replace(/\\/g, "/")}"; exit`);
  await page.keyboard.press("Enter");
  await tab(page, a).click();
  await expect(tab(page, a)).toHaveClass(/active/);
  await expect(page.locator("#tabnote")).toBeHidden();
  await expect(page.locator("#tabnote")).toBeVisible({ timeout: 15000 });
  await expect(page.locator("#tabnotetext")).toHaveText(`\u201c${name}\u201d ended: its tab was closed. It is kept in Past sessions.`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await page.screenshot({ path: test.info().outputPath("tab-ended.png") });
  // From the note to the past sessions, where it is.
  await page.locator("#tabnotepast").click();
  await expect(page.locator("#tabnote")).toBeHidden();
  await expect(page.locator("#tabsdlg")).toBeVisible();
  await expect(page.locator("#pastlist")).toContainText(name);
  await page.keyboard.press("Escape");
  // A tab the user closes is no news.
  const c = await openSecond(page, a);
  await tab(page, a).click();
  await expect(tab(page, a)).toHaveClass(/active/);
  await api("POST", `/sessions/${c}/close`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await page.waitForTimeout(500);
  await expect(page.locator("#tabnote")).toBeHidden();
});
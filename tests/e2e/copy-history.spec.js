// "Copy history" (Issue #140 B2; BT-009 FR-13).
//
// The button copies everything the page holds of the tab — the history
// and the screen — from the rows' data, a wrapped line as one line. What
// is not in the copy (lines the page no longer holds, history the server
// has and the page has not loaded) is said in a note that stays.
//
// What the page hands to the clipboard is caught on the page here (the
// way to the real clipboard is tests/e2e/clipboard.spec.js's subject), so
// the machine's clipboard is left alone.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
let server, tmp, base, say;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-copyhistory-"));
  say = path.join(tmp, "say.js").replace(/\\/g, "/");
  fs.writeFileSync(say, `
const what = process.argv[2];
const out = (s) => process.stdout.write(s);
if (what === "rows") {
  const n = Number(process.argv[3]);
  let s = "";
  for (let i = 1; i <= n; i++) { s += "row-" + i + "-\\r\\n"; if (i % 2000 === 0) { out(s); s = ""; } }
  out(s + "PRINTED-" + n + "\\r\\n");
} else if (what === "long") {
  out("LONG<" + "abcdefghij".repeat(40) + ">\\r\\nLONG-DONE\\r\\n");
} else if (what === "tui") {
  out("\\x1b[?1049h\\x1b[2J\\x1b[3;5Hthe program's screen\\x1b[5;1HTUI-UP");
  process.stdin.setRawMode(true); process.stdin.resume();
  process.stdin.on("data", (d) => { if (d[0] === 0x71) { out("\\x1b[?1049l"); process.exit(0); } });
}
`);
  const port = await freePort();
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

async function open(page) {
  // What the page hands over for the clipboard is kept on the page.
  await page.addInitScript(() => {
    window.__copied = [];
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText: async (text) => { window.__copied.push(text); } } });
  });
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.waitForTimeout(1500); // the shell's line editor is up
}

const allText = (page) => page.evaluate(() => term.scrollbackText() + "\n" + term.screenText());
async function run(page, args, until) {
  await page.keyboard.type(`node "${say}" ${args}`);
  await page.keyboard.press("Enter");
  await expect.poll(() => allText(page), { timeout: 120000 }).toContain(until);
  await page.waitForTimeout(300);
}
const copied = (page) => page.evaluate(() => window.__copied);
const note = (page) => page.locator("#clipnote");

test("Copy history copies the history and the screen, every line once and in order", async ({ page }) => {
  await open(page);
  await run(page, "rows 300", "PRINTED-300");
  expect(await page.evaluate(() => term.scrollback.length), "most of it is above the screen").toBeGreaterThan(200);
  await page.locator("#more").click();
  await page.locator("#copyhistory").click();
  await expect(page.locator("#prognote")).toHaveText(/^Copied \d+ lines$/);
  const [text] = await copied(page);
  const rows = [...text.matchAll(/^row-(\d+)-$/gm)].map((m) => Number(m[1]));
  expect(rows).toEqual(Array.from({ length: 300 }, (_, i) => i + 1));
  expect(text).toContain("PRINTED-300");
  expect(text.endsWith("\n"), "no empty lines after the last line with text").toBe(false);
  expect(text.split("\n").some((line) => /\s$/.test(line)), "no blanks after a line's last character").toBe(false);
  expect(await page.locator("#prognote").innerText()).toBe(`Copied ${text.split("\n").length} lines`);
  // Everything is in the copy: there is nothing to add.
  await expect(note(page)).toBeHidden();
  // The confirmation clears, and the keys are the terminal's.
  await expect(page.locator("#prognote")).toBeHidden();
  await expect(page.locator("#ime")).toBeFocused();
  // The view was not moved, and scrolled up it is the same copy.
  await page.keyboard.press("Shift+PageUp");
  await page.locator("#more").click();
  await page.locator("#copyhistory").click();
  await expect.poll(async () => (await copied(page)).length).toBe(2);
  expect((await copied(page))[1]).toBe(text);
});

test("a line longer than the screen is copied as the one line it is", async ({ page }) => {
  await open(page);
  await run(page, "long", "LONG-DONE");
  const cols = await page.evaluate(() => term.cols);
  expect(cols, "the line is longer than the screen is wide").toBeLessThan(400);
  await page.locator("#more").click();
  await page.locator("#copyhistory").click();
  await expect.poll(async () => (await copied(page)).length).toBe(1);
  const [text] = await copied(page);
  expect(text.split("\n")).toContain("LONG<" + "abcdefghij".repeat(40) + ">");
  // Copy screen copies the rows as they are shown, as before.
  await page.locator("#more").click();
  await page.locator("#copyscreen").click();
  await expect.poll(async () => (await copied(page)).length).toBe(2);
  expect((await copied(page))[1].split("\n")).not.toContain("LONG<" + "abcdefghij".repeat(40) + ">");
});

test("under a full-screen program, the history and the program's screen are copied", async ({ page }) => {
  await open(page);
  await run(page, "rows 100", "PRINTED-100");
  await page.keyboard.type(`node "${say}" tui`);
  await page.keyboard.press("Enter");
  await expect(page.locator("#term")).toContainText("TUI-UP", { timeout: 30000 });
  await page.locator("#more").click();
  await page.locator("#copyhistory").click();
  await expect.poll(async () => (await copied(page)).length).toBe(1);
  const [text] = await copied(page);
  expect(text).toContain("row-1-\n");
  expect(text).toContain("the program's screen");
  expect(text.indexOf("row-1-")).toBeLessThan(text.indexOf("the program's screen"));
  await page.keyboard.press("q");
});

test("lines the page no longer holds are not in the copy, and the note says how many", async ({ page }) => {
  test.setTimeout(240000);
  await open(page);
  await run(page, "rows 52000", "PRINTED-52000");
  const dropped = await page.evaluate(() => term.sbDropped);
  expect(dropped, "the oldest lines went at the page's limit").toBeGreaterThan(1000);
  await page.locator("#more").click();
  await page.locator("#copyhistory").click();
  await expect.poll(async () => (await copied(page)).length).toBe(1);
  const [text] = await copied(page);
  const rows = [...text.matchAll(/^row-(\d+)-$/gm)].map((m) => Number(m[1]));
  expect(rows[rows.length - 1]).toBe(52000);
  expect(rows.length).toBe(52000 - rows[0] + 1);
  expect(rows[0], "the copy begins where the page's history begins").toBeGreaterThan(1000);
  await expect(note(page)).toBeVisible();
  await expect(note(page)).toContainText(dropped.toLocaleString("en-US"));
  await expect(note(page)).toContainText("Not in the copy");
  // The note stays until it is closed.
  await page.waitForTimeout(1500);
  await expect(note(page)).toBeVisible();
  await page.locator("#clipnoteclose").click();
  await expect(note(page)).toBeHidden();
});

test("history the server has and the page has not loaded is said, with its size", async ({ page }) => {
  await open(page);
  await run(page, "rows 20", "PRINTED-20");
  // The hello's replay_from and history_from (Issue #140 §2) are not sent
  // by the server yet (A4): the screen is told what a hello would say.
  await page.evaluate(() => { term.setHistoryStart(5 * 1048576); term.histOldest = 2 * 1048576; });
  await page.locator("#more").click();
  await page.locator("#copyhistory").click();
  await expect.poll(async () => (await copied(page)).length).toBe(1);
  await expect(note(page)).toBeVisible();
  await expect(note(page)).toContainText("3.0 MB");
  await expect(note(page)).toContainText("not loaded");
  // A server that does not say (as today's) has nothing older, as far as the page knows.
  await page.locator("#clipnoteclose").click();
  await page.evaluate(() => { term.setHistoryStart(null); term.histOldest = null; });
  await page.locator("#more").click();
  await page.locator("#copyhistory").click();
  await expect.poll(async () => (await copied(page)).length).toBe(2);
  await expect(note(page)).toBeHidden();
});

test("a screen with nothing on it: nothing to copy", async ({ page }) => {
  await open(page);
  await page.evaluate(() => { term.clearView(); });
  await page.locator("#more").click();
  await page.locator("#copyhistory").click();
  await expect(page.locator("#prognote")).toHaveText("Nothing to copy");
  expect(await copied(page)).toEqual([]);
});

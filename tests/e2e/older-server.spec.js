// "Show older history" against the real server (Issue #140 B3 with A4;
// BT-009 FR-14): the hello's replay_from and history_from, and
// GET /sessions/<id>/history, as the product gives them — a store in a
// directory of the test's own.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
let server, tmp, base, say, cfg;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-older-server-"));
  say = path.join(tmp, "say.js").replace(/\\/g, "/");
  fs.writeFileSync(say, `
const what = process.argv[2];
const out = (s) => process.stdout.write(s);
if (what === "wide") {
  // Lines of 40 characters, numbered from argv[4] (1) on.
  const n = Number(process.argv[3]), first = Number(process.argv[4] || 1);
  let s = "";
  for (let i = first; i < first + n; i++) s += "wide-" + String(i).padStart(6, "0") + "-" + "abcdefghijklmnopqrstuvwxyz01".slice(0, 28) + "\\r\\n";
  out(s + "PRINTED-" + (first + n - 1) + "\\r\\n");
} else if (what === "prog") {
  // A full-screen program that draws a lot and ends.
  out("\\x1b[?1049h\\x1b[2J");
  for (let i = 1; i <= 3000; i++) out("\\x1b[" + (1 + i % 20) + ";1HPROGRAM-SCREEN-" + i + "-" + "#".repeat(60));
  out("\\x1b[?1049l");
  out("PROG-DONE\\r\\n");
} else if (what === "tui") {
  // A full-screen program that stays up.
  out("\\x1b[?1049h\\x1b[2J\\x1b[3;5Hthe program's screen\\x1b[5;1HTUI-UP");
  setInterval(() => {}, 1000);
}
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\n`);
  base = `http://127.0.0.1:${port}`;
  await start();
});

// Start the product on the store in `tmp` (again: it restores what is there).
async function start() {
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  server = spawn(program, ["--config", cfg], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore" });
  const deadline = Date.now() + 30000;
  for (;;) {
    try {
      const res = await fetch(`${base}/version`, { headers: { Authorization: `Bearer ${TOKEN}` } });
      if (res.ok) break;
    } catch (e) { /* not listening yet */ }
    if (Date.now() > deadline) throw new Error("the server did not start");
    await new Promise((r) => setTimeout(r, 200));
  }
}
async function restart() {
  const gone = new Promise((r) => server.once("exit", r));
  server.kill();
  await gone;
  await new Promise((r) => setTimeout(r, 500));
  await start();
}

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
const state = (page) => page.evaluate(() => ({ offset: viewOffset, held: term.scrollback.length, from: term.histFrom, oldest: term.histOldest }));
async function toTop(page) {
  await page.evaluate(() => { settleView(); viewOffset = Math.max(viewOffset, term.scrollback.length - term.rows - 1); requestRender(); });
  for (let i = 0; i < 6; i++) {
    const s = await state(page);
    if (s.offset >= s.held) { await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => r()))); return; }
    await page.keyboard.press("Shift+PageUp");
  }
  throw new Error("the view did not reach the first line");
}
const band = (page) => page.locator("#olderband");
// Attach again (the page is loaded anew), and wait for the replay.
async function again(page, until) {
  const id = await page.evaluate(() => sessionId);
  await page.goto(`${base}/?token=${TOKEN}&session=${id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain(until);
  await page.waitForTimeout(500);
}

// The numbered lines held, in order, and the rows that are not one of them.
async function wideRows(page) {
  const rows = await page.evaluate(() => term.scrollback.concat(term.grid).map((r) => term.rowText(r)));
  const numbers = [], other = [];
  rows.forEach((text, i) => {
    const m = /^wide-(\d{6})-abcdefghijklmnopqrstuvwxyz01$/.exec(text);
    if (m) numbers.push(Number(m[1]));
    else if (/wide-|abcdef|xyz01/.test(text) && !/say\.js/.test(text)) other.push({ i, text });
  });
  return { rows, numbers, other };
}
const upTo = (n) => Array.from({ length: n }, (_, i) => i + 1);

test("the replay begins inside a line: the older lines join on to it, and the first output is reached", async ({ page }) => {
  test.setTimeout(180000);
  const asked = [];
  page.on("response", (res) => { if (/\/history\?/.test(res.url())) asked.push({ before: Number(new URL(res.url()).searchParams.get("before")), status: res.status(), from: Number(res.headers()["x-bt-history-from"]) }); });
  await open(page);
  await run(page, "wide 20000", "PRINTED-20000");
  await page.waitForTimeout(2500); // a save
  await again(page, "PRINTED-20000");
  const hello = await page.evaluate(() => helloHistory);
  expect(hello.oldest, "the server has the session's output from its first byte").toBe(0);
  expect(hello.from, "the replay is the last part of it").toBeGreaterThan(256 * 1024);
  const s0 = await state(page);
  expect(s0.oldest).toBe(0);
  // 20,000 lines of 42 bytes: the replay's first byte is where a line
  // begins only by chance. The screen's first line is a whole one.
  expect(s0.from).toBeGreaterThanOrEqual(hello.from);
  expect(s0.from - hello.from).toBeLessThan(42);
  let held = await wideRows(page);
  expect(held.other, "no half of a line is held").toEqual([]);
  await toTop(page);
  await expect(band(page)).toBeVisible();
  await expect(page.locator("#olderbtn")).toHaveText(/^Show older history \(about \d+ KB more\)$/);
  await page.locator("#olderbtn").click();
  await expect.poll(async () => (await state(page)).from, { timeout: 30000 }).toBe(0);
  expect(asked).toEqual([{ before: s0.from, status: 200, from: 0 }]);
  held = await wideRows(page);
  expect(held.other, "no line is in two halves where the older lines join on").toEqual([]);
  expect(held.numbers, "every line once, in order").toEqual(upTo(20000));
  expect(held.rows[0], "the first output: the command that printed them").toContain("wide 20000");
  await toTop(page);
  await expect(band(page)).toBeHidden();
});

test("more than one piece: Search older goes through them to a line near the first output", async ({ page }) => {
  test.setTimeout(240000);
  const asked = [];
  page.on("response", (res) => { if (/\/history\?/.test(res.url())) asked.push({ before: Number(new URL(res.url()).searchParams.get("before")), status: res.status(), from: Number(res.headers()["x-bt-history-from"]), more: res.headers()["x-bt-history-more"] }); });
  await open(page);
  await run(page, "wide 40000", "PRINTED-40000"); // 1.6 MiB
  await page.waitForTimeout(2500); // a save
  await again(page, "PRINTED-40000");
  await page.keyboard.press("Control+Shift+F");
  await expect(page.locator("#findq")).toBeFocused();
  await page.locator("#findq").fill("wide-000003-");
  await expect(page.locator("#findcount")).toHaveText("0");
  await expect(page.locator("#findolder")).toHaveText("Search older");
  await page.locator("#findolder").click();
  await expect(page.locator("#findcount")).toHaveText("1 / 1", { timeout: 60000 });
  expect(await page.evaluate(() => { settleView(); return term.visibleText(viewOffset); })).toContain("wide-000003-abcdefghijklmnopqrstuvwxyz01");
  // Two pieces: each ends where the one before began, and the last one
  // begins at the first byte.
  expect(asked.length).toBe(2);
  expect(asked.every((a) => a.status === 200)).toBe(true);
  expect(asked[0].from).toBeGreaterThan(0);
  expect(asked[0].before - asked[0].from, "a piece is 1 MiB at the most").toBeLessThanOrEqual(1048576);
  expect(asked[0].more).toBe("1");
  expect(asked[1].before).toBe(asked[0].from);
  expect([asked[1].from, asked[1].more]).toEqual([0, "0"]);
  const held = await wideRows(page);
  expect(held.other, "no line is in two halves where the pieces join").toEqual([]);
  expect(held.numbers).toEqual(upTo(40000));
  expect((await state(page)).from).toBe(0);
});

test("a full-screen program that ended is not among the older lines, and the lines around it join", async ({ page }) => {
  test.setTimeout(240000);
  await open(page);
  await run(page, "wide 3000", "PRINTED-3000");
  await run(page, "prog", "PROG-DONE");
  await run(page, "wide 20000 3001", "PRINTED-23000");
  await page.waitForTimeout(2500); // a save
  await again(page, "PRINTED-23000");
  expect((await state(page)).oldest).toBe(0);
  await toTop(page);
  await page.locator("#olderbtn").click();
  await expect.poll(async () => (await state(page)).from, { timeout: 30000 }).toBe(0);
  const held = await wideRows(page);
  expect(held.other).toEqual([]);
  expect(held.numbers).toEqual(upTo(23000));
  expect(held.rows.filter((r) => r.includes("PROGRAM-SCREEN")), "nothing of the program's screen").toEqual([]);
  expect(held.rows.filter((r) => r === "PROG-DONE").length, "what it printed after it ended, once").toBe(1);
});

test("lines went at the page's limit: the band offers to load the tab again, and then the older lines come", async ({ page }) => {
  test.setTimeout(300000);
  await open(page);
  await run(page, "wide 52000", "PRINTED-52000"); // more than the 50,000 lines the page holds
  await page.waitForTimeout(2500); // a save
  const s0 = await state(page);
  expect(s0.from, "the first line's place is not known any more").toBeNull();
  expect(s0.oldest).toBe(0);
  await toTop(page);
  await expect(band(page)).toHaveAttribute("data-kind", "reload");
  await page.locator("#olderbtn").click();
  // Attached again; the older history is loaded in front of the new replay.
  await expect.poll(async () => { const s = await state(page); return s.from !== null && s.from < 1500000 && s.held > 20000; }, { timeout: 60000 }).toBe(true);
  await expect.poll(async () => (await page.evaluate(() => older)) === null, { timeout: 30000 }).toBe(true);
  const held = await wideRows(page);
  expect(held.other).toEqual([]);
  expect(held.numbers.length).toBeGreaterThan(20000);
  expect(held.numbers, "one after the other, down to the newest").toEqual(Array.from({ length: held.numbers.length }, (_, i) => 52000 - held.numbers.length + 1 + i));
  expect(await page.evaluate(() => viewOffset), "the view is on the lines that were loaded").toBeGreaterThan(0);
});

// The product is stopped and started again: the tab is restored, with the
// marker behind what it had. More output then puts the marker — and the
// screen it kept — in front of the replay, where only older history
// reaches it.
const MARKER = "session restored after restart";
async function restored(page, id) {
  await restart();
  await page.goto(`${base}/?token=${TOKEN}&session=${id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain(MARKER);
  await page.waitForTimeout(2500); // the new shell's line editor is up
}

test("a stretch with the restore marker: the lines before it, the marker and the lines after it, each once", async ({ page }) => {
  test.setTimeout(300000);
  await open(page);
  const id = await page.evaluate(() => sessionId);
  await run(page, "wide 3000", "PRINTED-3000");
  await page.waitForTimeout(2500); // a save
  await restored(page, id);
  await run(page, "wide 20000 3001", "PRINTED-23000");
  await page.waitForTimeout(2500);
  await again(page, "PRINTED-23000");
  const s0 = await state(page);
  expect(s0.oldest).toBe(0);
  expect(s0.from).toBeGreaterThan(0);
  expect((await allText(page)).includes(MARKER), "the marker is not in the replay any more").toBe(false);
  await toTop(page);
  await page.locator("#olderbtn").click();
  await expect.poll(async () => (await state(page)).from, { timeout: 30000 }).toBe(0);
  const held = await wideRows(page);
  expect(held.other).toEqual([]);
  expect(held.numbers).toEqual(upTo(23000));
  const at = held.rows.findIndex((r) => r.includes(MARKER));
  expect(held.rows.filter((r) => r.includes(MARKER)).length, "the marker, once").toBe(1);
  expect(held.rows.slice(0, at).filter((r) => /^wide-/.test(r)).length, "the lines from before the restart are above it").toBe(3000);
  expect(held.rows.slice(0, at).some((r) => r === "PRINTED-3000")).toBe(true);
});

test("a full-screen program was up when the product stopped: its last screen is among the older lines, above the marker", async ({ page }) => {
  test.setTimeout(300000);
  await open(page);
  const id = await page.evaluate(() => sessionId);
  await run(page, "wide 3000", "PRINTED-3000");
  await run(page, "tui", "TUI-UP");
  await page.waitForTimeout(2500); // a save
  await restored(page, id);
  await run(page, "wide 20000 3001", "PRINTED-23000");
  await page.waitForTimeout(2500);
  await again(page, "PRINTED-23000");
  expect((await allText(page)).includes(MARKER)).toBe(false);
  await toTop(page);
  await page.locator("#olderbtn").click();
  await expect.poll(async () => (await state(page)).from, { timeout: 30000 }).toBe(0);
  const held = await wideRows(page);
  expect(held.other).toEqual([]);
  expect(held.numbers).toEqual(upTo(23000));
  const at = held.rows.findIndex((r) => r.includes(MARKER));
  expect(held.rows.filter((r) => r.includes(MARKER)).length).toBe(1);
  const screen = held.rows.findIndex((r) => r.includes("the program's screen"));
  expect(held.rows.filter((r) => r.includes("the program's screen")).length, "the screen the marker kept, once").toBe(1);
  expect(screen, "above the marker").toBeLessThan(at);
  expect(screen, "below the lines printed before the program").toBeGreaterThan(held.rows.findIndex((r) => r === "PRINTED-3000"));
});

// --- "Download history" (Issue #140 B5; BT-009 FR-16) ---------------------------
const dl = (page) => page.locator("#downloadhistory");
async function saved(download) {
  const to = path.join(tmp, "saved-" + Date.now() + ".txt");
  await download.saveAs(to);
  return fs.readFileSync(to, "utf8");
}

test("Download history saves the whole history as a text file: also what the page has not loaded", async ({ page }) => {
  test.setTimeout(240000);
  await open(page);
  await expect(dl(page)).toBeVisible();
  await expect(dl(page)).toHaveText("Download history");
  await run(page, "wide 20000", "PRINTED-20000");
  await page.waitForTimeout(2500); // a save
  await again(page, "PRINTED-20000");
  const s0 = await state(page);
  expect(s0.from, "the page holds the last part only").toBeGreaterThan(256 * 1024);
  const asked = [];
  page.on("request", (req) => { if (/history\.txt/.test(req.url())) asked.push(req.url()); });
  const [download] = await Promise.all([page.waitForEvent("download", { timeout: 60000 }), dl(page).click()]);
  expect(download.suggestedFilename(), "the name the server gives: the tab's").toMatch(/^[\w.-]+-history\.txt$/);
  expect(download.url(), "saved from what the page was sent, not from an address with the token in it").toMatch(/^blob:/);
  const text = await saved(download);
  const lines = text.split(/\r?\n/);
  const numbers = lines.map((l) => /^wide-(\d{6})-abcdefghijklmnopqrstuvwxyz01$/.exec(l)).filter(Boolean).map((m) => Number(m[1]));
  expect(numbers, "every line, once and in order").toEqual(upTo(20000));
  expect(lines.some((l) => l.includes("wide 20000")), "from the first output on").toBe(true);
  expect(lines.some((l) => l === "PRINTED-20000")).toBe(true);
  expect(text.includes("\x1b"), "plain text: no escape sequences").toBe(false);
  expect(asked.length).toBe(1);
  // The page is as it was: nothing was loaded into it, and the keys go to the terminal.
  expect(await state(page)).toEqual(s0);
  await expect(dl(page)).toHaveText("Download history");
  await expect(dl(page)).toBeEnabled();
  await expect(page.locator("#clipnote")).toBeHidden();
  await expect(page.locator("#ime")).toBeFocused();
});

test("a download can be stopped, a failure is said, and nothing is saved then", async ({ page }) => {
  test.setTimeout(120000);
  await open(page);
  await run(page, "wide 200", "PRINTED-200");
  let downloads = 0;
  page.on("download", () => { downloads++; });
  // The answer does not come: the button stops the download.
  let release;
  await page.route(/history\.txt/, async (route) => { await new Promise((r) => { release = r; }); await route.abort().catch(() => {}); });
  await dl(page).click();
  await expect(dl(page)).toHaveText("Stop download");
  await dl(page).click();
  await expect(dl(page)).toHaveText("Download history");
  await expect(page.locator("#clipnote")).toBeHidden();
  release();
  await page.unroute(/history\.txt/);
  // The tab is gone on the server (404), the server is not ready (503).
  for (const [status, said] of [[404, "closed"], [503, "starting or being updated"]]) {
    await page.route(/history\.txt/, (route) => route.fulfill({ status, body: "" }));
    await dl(page).click();
    await expect(page.locator("#clipnote")).toContainText("History was not downloaded: ");
    await expect(page.locator("#clipnote")).toContainText(said);
    await expect(dl(page)).toHaveText("Download history");
    await page.locator("#clipnoteclose").click();
    await page.unroute(/history\.txt/);
  }
  expect(downloads, "no file was made").toBe(0);
  // And then it works.
  const [download] = await Promise.all([page.waitForEvent("download", { timeout: 60000 }), dl(page).click()]);
  expect(await saved(download)).toContain("PRINTED-200");
});

test("a long history is downloaded without the page holding it", async ({ page }) => {
  test.setTimeout(600000);
  await open(page);
  await run(page, "wide 300000", "PRINTED-300000"); // 12.6 MB
  await page.waitForTimeout(2500);
  await again(page, "PRINTED-300000");
  const heap = () => page.evaluate(() => performance.memory ? performance.memory.usedJSHeapSize : 0);
  const before = await heap();
  let most = 0;
  const watch = setInterval(async () => { try { most = Math.max(most, await heap()); } catch (e) { /* the page is busy */ } }, 100);
  const t0 = Date.now();
  const [download] = await Promise.all([page.waitForEvent("download", { timeout: 120000 }), dl(page).click()]);
  clearInterval(watch);
  const text = await saved(download);
  console.log(`download: ${(text.length / 1048576).toFixed(1)} MB in ${Date.now() - t0} ms; the page's heap ${(before / 1048576).toFixed(1)} MB before, ${(most / 1048576).toFixed(1)} MB at the most`);
  const numbers = [...text.matchAll(/^wide-(\d{6})-abcdefghijklmnopqrstuvwxyz01\r?$/gm)].map((m) => Number(m[1]));
  expect(numbers.length).toBe(300000);
  expect(numbers[0]).toBe(1);
  expect(numbers[299999]).toBe(300000);
  expect(most - before, "the page's own memory does not grow by the size of the file").toBeLessThan(text.length / 2);
});

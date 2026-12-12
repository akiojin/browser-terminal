// The search goes on into older history (Issue #140 B4; BT-009 FR-15).
//
// "Search older" in the search field loads older output piece by piece
// (FR-14) until a match is in it, the first output is reached, the page
// holds as many lines as it can, or it is stopped.
//
// As in older.spec.js, GET /sessions/<id>/history is answered by the test
// the way Issue #140 §2 describes it, and the screen is told what a hello
// would say: the server's side (A4) is not there yet.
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
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-findolder-"));
  say = path.join(tmp, "say.js").replace(/\\/g, "/");
  fs.writeFileSync(say, `
const n = Number(process.argv[2]);
let s = "";
for (let i = 1; i <= n; i++) s += "row-" + i + "-\\r\\n";
process.stdout.write(s + "PRINTED-" + n + "\\r\\n");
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

// The older output of a session: `lines` lines, a place the server can
// begin at every `every` lines.
function history(lines, every, line) {
  const parts = [];
  const starts = [];
  let at = 0;
  for (let i = 1; i <= lines; i++) {
    if ((i - 1) % every === 0) starts.push(at);
    const buf = Buffer.from(line(i), "utf8");
    parts.push(buf);
    at += buf.length;
  }
  return { bytes: Buffer.concat(parts), starts, end: at, lines };
}
// Lines of 64 bytes: 1 MiB is 16,384 of them.
const wide = (special) => (i) => (special[i] || "old-" + String(i).padStart(6, "0")).padEnd(62, ".") + "\r\n";

async function serve(page, hist, opts = {}) {
  const calls = [];
  let failures = opts.fail ? opts.fail.times : 0;
  await page.route(/\/sessions\/[^/]+\/history\?/, async (route) => {
    const url = new URL(route.request().url());
    const before = Number(url.searchParams.get("before"));
    const max = Number(url.searchParams.get("max") || 1048576);
    calls.push({ before, max });
    if (opts.delay) await new Promise((r) => setTimeout(r, opts.delay));
    if (failures > 0) { failures--; await route.fulfill({ status: opts.fail.status, body: "" }); return; }
    if (before !== hist.end && !hist.starts.includes(before)) { await route.fulfill({ status: 409, body: "" }); return; }
    let from = hist.starts.find((s) => s < before && before - s <= max);
    if (from === undefined) from = [...hist.starts].reverse().find((s) => s < before);
    if (from === undefined) { await route.fulfill({ status: 410, body: "" }); return; }
    await route.fulfill({
      status: 200,
      headers: { "Content-Type": "application/octet-stream", "X-BT-History-From": String(from), "X-BT-History-To": String(before), "X-BT-History-More": from > 0 ? "1" : "0" },
      body: hist.bytes.subarray(from, before),
    }).catch(() => {}); // (a request the page gave up)
  });
  return calls;
}

async function open(page) {
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.waitForTimeout(1500); // the shell's line editor is up
  await page.keyboard.type(`node "${say}" 80`);
  await page.keyboard.press("Enter");
  await expect.poll(() => page.evaluate(() => term.scrollbackText() + "\n" + term.screenText()), { timeout: 60000 }).toContain("PRINTED-80");
  await page.waitForTimeout(300);
}
const hello = (page, from, oldest) => page.evaluate(([f, o]) => { term.setHistoryStart(f); term.histOldest = o; requestRender(); }, [from, oldest]);
const state = (page) => page.evaluate(() => ({ offset: viewOffset, held: term.scrollback.length, from: term.histFrom, oldest: term.histOldest }));
// The rows on show. (Lines that came since the last paint are counted in
// first, as the paint does: read between two paints while output comes,
// the view's number is one paint behind.)
const shown = (page) => page.evaluate(() => { settleView(); return term.visibleText(viewOffset); });
const olderBtn = (page) => page.locator("#findolder");
const note = (page) => page.locator("#findnote");
async function find(page, text) {
  await page.keyboard.press("Control+Shift+F");
  await expect(page.locator("#findq")).toBeFocused();
  // In one go: typed letter by letter, the first letters alone match
  // somewhere and the view goes there (FR-12).
  await page.locator("#findq").fill(text);
}

test("Search older loads piece by piece until a match is in it, and shows the match", async ({ page }) => {
  // 60,000 lines; the text is at line 20,000 only: in the third piece from the end.
  const hist = history(60000, 2000, wide({ 20000: "the-needle-in-the-old-history" }));
  const calls = await serve(page, hist);
  await open(page);
  await hello(page, hist.end, 0);
  await find(page, "needle-in-the-old");
  await expect(page.locator("#findcount")).toHaveText("0");
  await expect(olderBtn(page)).toBeVisible();
  await expect(olderBtn(page)).toHaveText("Search older");
  await expect(note(page)).toBeHidden();
  await olderBtn(page).click();
  await expect(page.locator("#findcount")).toHaveText("1 / 1", { timeout: 30000 });
  // It stopped at the piece with the match: three pieces, and not the whole history.
  expect(calls.length).toBe(3);
  const s = await state(page);
  expect(s.from).toBeGreaterThan(0);
  expect(s.from).toBeLessThan(20000 * 64);
  // The match is on show, marked as the current one.
  expect(await shown(page)).toContain("the-needle-in-the-old-history");
  await expect(page.locator("#findmarks .fmark.cur")).toHaveCount(1);
  await expect(olderBtn(page)).toHaveText("Search older");
  await expect(note(page)).toBeHidden();
  await expect(page.locator("#findq")).toBeFocused();
  // Seen history stays: the view is on it.
  expect(s.offset).toBeGreaterThan(0);
  expect(s.held).toBeGreaterThan(40000);
});

test("no match down to the first output: said, the view stays, and at the newest lines the usual limit holds again", async ({ page }) => {
  const hist = history(70000, 2000, wide({}));
  const calls = await serve(page, hist);
  await open(page);
  await hello(page, hist.end, 0);
  const before = await shown(page);
  await find(page, "nowhere-to-be-found");
  await olderBtn(page).click();
  await expect(note(page)).toHaveText("Not found: the first output of this tab is reached.", { timeout: 60000 });
  expect(calls.length).toBeGreaterThan(3);
  for (const c of calls.slice(1)) expect(hist.starts).toContain(c.before);
  await expect(page.locator("#findcount")).toHaveText("0");
  await expect(olderBtn(page)).toBeHidden(); // nothing older is left
  expect(await shown(page)).toBe(before);
  const s = await state(page);
  expect(s.offset).toBe(0);
  expect(s.oldest).toBe(0);
  // The view is at the newest lines: what was loaded for the search goes at the usual limit.
  await expect.poll(async () => (await state(page)).held).toBeLessThanOrEqual(50000);
  // Another text: the note goes.
  await page.keyboard.type("x");
  await expect(note(page)).toBeHidden();
});

test("the search for older history can be stopped: by the button, and by Esc, which leaves the field open", async ({ page }) => {
  const hist = history(60000, 2000, wide({}));
  const calls = await serve(page, hist, { delay: 700 });
  await open(page);
  await hello(page, hist.end, 0);
  await find(page, "nowhere-to-be-found");
  await olderBtn(page).click();
  await expect(olderBtn(page)).toHaveText("Stop");
  await expect(note(page)).toContainText("Searching older history");
  await expect.poll(() => calls.length).toBe(1);
  await olderBtn(page).click();
  await expect(olderBtn(page)).toHaveText("Search older");
  await expect(note(page)).toBeHidden();
  await page.waitForTimeout(1500);
  expect(calls.length, "nothing more was asked for").toBe(1);
  expect((await state(page)).from, "the piece that was on its way is not put in").toBe(hist.end);
  // Again, and Esc: the search for older history stops, the field stays.
  await page.locator("#findq").focus();
  await olderBtn(page).click();
  await expect(olderBtn(page)).toHaveText("Stop");
  await page.locator("#findq").focus();
  await page.keyboard.press("Escape");
  await expect(olderBtn(page)).toHaveText("Search older");
  await expect(page.locator("#findbar")).toBeVisible();
  await page.waitForTimeout(1200);
  expect(calls.length).toBe(2);
  // Esc once more closes the field.
  await page.keyboard.press("Escape");
  await expect(page.locator("#findbar")).toBeHidden();
});

test("the page holds 200,000 lines and the text is not in them: said, and nothing more is asked for", async ({ page }) => {
  test.setTimeout(120000);
  const hist = history(450000, 50000, () => "\r\n");
  const calls = await serve(page, hist);
  await open(page);
  await hello(page, hist.end, 0);
  await find(page, "nowhere-to-be-found");
  await olderBtn(page).click();
  await expect(note(page)).toHaveText("Not found within the 200,000 lines the page can hold. Download history has all of it.", { timeout: 60000 });
  expect(calls.length).toBe(1);
  await expect(olderBtn(page)).toBeHidden();
});

test("a piece that cannot be loaded ends the search and is said", async ({ page }) => {
  const hist = history(4000, 1000, wide({}));
  const calls = await serve(page, hist, { fail: { status: 500, times: 1 } });
  await open(page);
  await hello(page, hist.end, 0);
  await find(page, "nowhere-to-be-found");
  await olderBtn(page).click();
  await expect(note(page)).toHaveText("Older history could not be loaded.");
  await expect(page.locator("#olderband")).toHaveAttribute("data-kind", "failed");
  await expect(olderBtn(page)).toHaveText("Search older");
  expect(calls.length).toBe(1);
  // Pressed again, it goes on.
  await olderBtn(page).click();
  await expect(note(page)).toHaveText("Not found: the first output of this tab is reached.");
});

test("what is no pattern is not searched for further back: Search older goes, and comes back with a pattern", async ({ page }) => {
  // (PR #233, review.) There is older history here that is not loaded: the button is there for a pattern, and only for one.
  const hist = history(60000, 2000, wide({ 20000: "the-needle-in-the-old-history" }));
  await serve(page, hist);
  await open(page);
  await hello(page, hist.end, 0);
  await find(page, "needle-in-the-old");
  await page.locator("#findre").click();
  await page.locator("#findq").fill("needle-in-the-\\w+-history\\.+$");
  await expect(page.locator("#findcount")).toHaveText("0");
  await expect(olderBtn(page)).toBeVisible();
  await page.locator("#findq").fill("(needle-in-the");
  await expect(page.locator("#finderr")).toHaveText("Not a pattern: ( is not closed");
  await expect(olderBtn(page)).toBeHidden();
  await expect(page.locator("#findcount")).toHaveText("");
  await page.locator("#findq").fill("(needle-in-the)-\\w+-history\\.+$");
  await expect(page.locator("#finderr")).toBeHidden();
  await expect(page.locator("#findq")).not.toHaveAttribute("aria-invalid", "true");
  await expect(olderBtn(page)).toBeVisible();
  await olderBtn(page).click();
  await expect(page.locator("#findcount")).toHaveText("1 / 1", { timeout: 30000 });
});

test("no Search older: nothing typed, a server that does not say, nothing older", async ({ page }) => {
  const hist = history(100, 50, wide({}));
  await serve(page, hist);
  await open(page);
  // Today's server names no place in its hello.
  await find(page, "row-1-");
  await expect(page.locator("#findcount")).toHaveText(/\d+ \/ \d+/);
  await expect(olderBtn(page)).toBeHidden();
  await hello(page, hist.end, hist.end); // nothing older than the replay
  await page.waitForTimeout(200);
  await expect(olderBtn(page)).toBeHidden();
  await hello(page, hist.end, 0);
  await expect(olderBtn(page)).toBeVisible();
  await page.locator("#findq").fill("");
  await expect(olderBtn(page)).toBeHidden();
});

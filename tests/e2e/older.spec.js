// "Show older history" (Issue #140 B3; BT-009 FR-14).
//
// The band over the terminal's first row, the load of a piece of older
// output and its rows put in front of the history.
//
// The server's side of it (GET /sessions/<id>/history and the hello's
// replay_from and history_from; Issue #140 §2) is not in the server yet
// (A4). Here the route is answered by the test, the way §2 describes it,
// and the screen is told what a hello would say. The checks against the
// real server follow once A4 is merged.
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
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-older-"));
  say = path.join(tmp, "say.js").replace(/\\/g, "/");
  fs.writeFileSync(say, `
const what = process.argv[2];
const out = (s) => process.stdout.write(s);
if (what === "rows") {
  const n = Number(process.argv[3]);
  let s = "";
  for (let i = 1; i <= n; i++) s += "row-" + i + "-\\r\\n";
  out(s + "PRINTED-" + n + "\\r\\n");
} else if (what === "slow") {
  let i = 0;
  const t = setInterval(() => { i++; out("slow-" + i + "-\\r\\n"); if (i === 30) { clearInterval(t); out("SLOW-DONE\\r\\n"); } }, 40);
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

// The older output of a session, as the server would hold it: `lines`
// lines, with a place the server can begin at every `every` lines.
function history(lines, every, line) {
  const make = line || ((i) => "old-" + String(i).padStart(6, "0") + "-" + (i % 5 === 0 ? "\x1b[32mgreen\x1b[0m" : i % 7 === 0 ? "日本語" : "plain") + "\r\n");
  const parts = [];
  const starts = [];
  let at = 0;
  for (let i = 1; i <= lines; i++) {
    if ((i - 1) % every === 0) starts.push(at);
    const buf = Buffer.from(make(i), "utf8");
    parts.push(buf);
    at += buf.length;
  }
  return { bytes: Buffer.concat(parts), starts, end: at, lines };
}

// Answer GET /sessions/<id>/history the way Issue #140 §2 says. `opts`:
// fail (answer this status this many times first), delay (ms).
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
    // From the oldest place that is not more than `max` away; the one
    // stretch before `before` when even that is further.
    let from = hist.starts.find((s) => s < before && before - s <= max);
    if (from === undefined) from = [...hist.starts].reverse().find((s) => s < before);
    if (from === undefined) { await route.fulfill({ status: 410, body: "" }); return; }
    await route.fulfill({
      status: 200,
      headers: {
        "Content-Type": "application/octet-stream",
        "X-BT-History-From": String(from),
        "X-BT-History-To": String(before),
        "X-BT-History-More": from > 0 ? "1" : "0",
      },
      body: hist.bytes.subarray(from, before),
    });
  });
  return calls;
}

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
// What a hello would say: the replay began at `from`, and the server has
// the session's output from `oldest` on.
const hello = (page, from, oldest) => page.evaluate(([f, o]) => { term.setHistoryStart(f); term.histOldest = o; requestRender(); }, [from, oldest]);
const state = (page) => page.evaluate(() => ({ offset: viewOffset, held: term.scrollback.length, from: term.histFrom, oldest: term.histOldest }));
// The rows on show. (Lines that came since the last paint are counted in
// first, as the paint does: read between two paints while output comes,
// the view's number is one paint behind.)
const shown = (page) => page.evaluate(() => { settleView(); return term.visibleText(viewOffset); });
async function toTop(page) {
  // Near the first line at once (the history may be long), the last
  // stretch by the key.
  await page.evaluate(() => { settleView(); viewOffset = Math.max(viewOffset, term.scrollback.length - term.rows - 1); requestRender(); });
  for (let i = 0; i < 6; i++) {
    const s = await state(page);
    if (s.offset >= s.held) { await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => r()))); return; }
    await page.keyboard.press("Shift+PageUp");
  }
  throw new Error("the view did not reach the first line");
}
const band = (page) => page.locator("#olderband");
const oldLines = async (page) => [...(await allText(page)).matchAll(/^old-(\d+)-/gm)].map((m) => Number(m[1]));

test("at the first line the band offers older history; pressed, its lines are in front and the screen is as it was", async ({ page }) => {
  const hist = history(9000, 1000);
  const calls = await serve(page, hist);
  await open(page);
  await run(page, "rows 120", "PRINTED-120");
  await hello(page, hist.end, 0);
  // At the newest lines, and anywhere but the first line: no band.
  await expect(band(page)).toBeHidden();
  await page.keyboard.press("Shift+PageUp");
  expect((await state(page)).offset).toBeGreaterThan(0);
  await expect(band(page)).toBeHidden();
  await toTop(page);
  await expect(band(page)).toBeVisible();
  await expect(page.locator("#olderbtn")).toHaveText(`Show older history (about ${Math.round(hist.end / 1024)} KB more)`);
  await expect(page.locator("#olderbtn")).toBeEnabled();
  // The band is no row of the terminal: not in the text of the screen.
  expect(await page.locator("#term").innerText()).not.toContain("Show older history");

  const before = await shown(page);
  const was = await state(page);
  await page.locator("#olderbtn").click();
  await expect.poll(async () => (await state(page)).from).toBeLessThan(hist.end);
  const now = await state(page);
  expect(calls).toEqual([{ before: hist.end, max: 1048576 }]);
  expect(now.from, "the answer began at a place the server chose: all of it fits in one piece").toBe(0);
  expect(now.held).toBe(was.held + 9000);
  expect(now.offset, "the view is counted from the end: it did not move").toBe(was.offset);
  expect(await shown(page), "the rows on show are the same").toBe(before);
  // Nothing older is left: no band, also at the first line.
  await expect(band(page)).toBeHidden();
  await expect(page.locator("#ime")).toBeFocused();
  // One line up: the last of the older lines.
  await page.mouse.move(300, 300);
  const lineH = await page.evaluate(() => lineH);
  await page.mouse.wheel(0, -lineH);
  await expect.poll(async () => (await shown(page)).split("\n")[0]).toBe("old-009000-green");
  expect((await shown(page)).split("\n").slice(1).join("\n")).toBe(before.split("\n").slice(0, -1).join("\n"));
  // All of them, once and in order, with their colours.
  expect(await oldLines(page)).toEqual(Array.from({ length: 9000 }, (_, i) => i + 1));
  await toTop(page);
  await expect.poll(async () => (await shown(page)).split("\n")[0]).toBe("old-000001-plain");
  await expect(band(page)).toBeHidden();
  const green = await page.evaluate(() => { const row = term.scrollback[4]; return { text: term.rowText(row), fg: row[11].s.fg }; });
  expect(green.text).toBe("old-000005-green");
  expect(green.fg, "the colour of an older line").not.toBeNull();
});

test("piece by piece down to the first output; Shift+PageUp at the first line is the same as pressing", async ({ page }) => {
  // 60,000 lines of about 21 bytes, a place every 5,000 lines: a piece of 1 MiB is 45,000 of them at the most.
  const hist = history(60000, 5000);
  const calls = await serve(page, hist);
  await open(page);
  await run(page, "rows 60", "PRINTED-60");
  await hello(page, hist.end, 0);
  await toTop(page);
  await expect(band(page)).toBeVisible();
  let presses = 0;
  for (; presses < 10; presses++) {
    const s = await state(page);
    if (s.from === 0) break;
    await toTop(page);
    await expect(page.locator("#olderbtn")).toBeEnabled();
    await page.keyboard.press("Shift+PageUp"); // at the first line, with the band on show
    await expect.poll(async () => (await state(page)).from).toBeLessThan(s.from);
  }
  expect(presses, "more than one piece").toBeGreaterThan(1);
  expect(calls.length).toBe(presses);
  for (const c of calls) expect(c.max).toBe(1048576);
  for (let i = 1; i < calls.length; i++) expect(hist.starts).toContain(calls[i].before);
  expect(await oldLines(page)).toEqual(Array.from({ length: 60000 }, (_, i) => i + 1));
  await toTop(page);
  await expect(band(page)).toBeHidden();
  expect((await shown(page)).split("\n")[0]).toBe("old-000001-plain");
  // The search reaches what was loaded.
  await page.keyboard.press("Control+Shift+F");
  await page.keyboard.type("old-000007-");
  await expect(page.locator("#findcount")).toHaveText("1 / 1");
  await page.keyboard.press("Escape");
});

test("no band: a server that does not say, nothing older, a full-screen program", async ({ page }) => {
  const hist = history(100, 50);
  await serve(page, hist);
  await open(page);
  await run(page, "rows 80", "PRINTED-80");
  // The server of today says neither replay_from nor history_from.
  await toTop(page);
  await page.waitForTimeout(200);
  await expect(band(page)).toBeHidden();
  // Nothing older than the replay.
  await hello(page, hist.end, hist.end);
  await page.waitForTimeout(200);
  await expect(band(page)).toBeHidden();
  // Older history is there: the band — but not under a full-screen program.
  await hello(page, hist.end, 0);
  await expect(band(page)).toBeVisible();
  await page.evaluate(() => { viewOffset = 0; requestRender(); });
  await page.keyboard.type(`node "${say}" tui`);
  await page.keyboard.press("Enter");
  await expect(page.locator("#term")).toContainText("TUI-UP", { timeout: 30000 });
  await toTop(page);
  await page.waitForTimeout(200);
  await expect(band(page)).toBeHidden();
  await page.keyboard.press("q");
});

test("a load that fails is said in the band, the screen stays, and pressing again loads", async ({ page }) => {
  const hist = history(2000, 500);
  const calls = await serve(page, hist, { fail: { status: 500, times: 1 } });
  await open(page);
  await run(page, "rows 80", "PRINTED-80");
  await hello(page, hist.end, 0);
  await toTop(page);
  const before = await shown(page);
  const was = await state(page);
  await page.locator("#olderbtn").click();
  await expect(band(page)).toHaveAttribute("data-kind", "failed");
  await expect(page.locator("#olderbtn")).toHaveText("Older history could not be loaded: the server answered 500. Try again");
  await expect(page.locator("#olderbtn")).toBeEnabled();
  expect(await shown(page)).toBe(before);
  expect(await state(page)).toEqual(was);
  await expect(page.locator("#loading")).toBeHidden();
  // The failure stays on show when the view moves.
  await page.keyboard.press("Shift+PageDown");
  await expect(band(page)).toBeVisible();
  await page.locator("#olderbtn").click();
  await expect.poll(async () => (await state(page)).from).toBe(0);
  expect(calls.length).toBe(2);
  expect(await oldLines(page)).toEqual(Array.from({ length: 2000 }, (_, i) => i + 1));
});

test("output keeps coming while older history is loaded; the load is said in the corner", async ({ page }) => {
  const hist = history(3000, 1000);
  await serve(page, hist, { delay: 900 });
  await open(page);
  await run(page, "rows 80", "PRINTED-80");
  await hello(page, hist.end, 0);
  // A program that prints for a while; the view goes up meanwhile.
  await page.keyboard.type(`node "${say}" slow`);
  await page.keyboard.press("Enter");
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("slow-3-");
  await toTop(page);
  const top = (await shown(page)).split("\n")[0];
  await page.locator("#olderbtn").click();
  await expect(page.locator("#olderbtn")).toHaveText("Loading older history…");
  await expect(page.locator("#olderbtn")).toBeDisabled();
  // Said in the corner once it takes longer than 200 ms, over the screen that stays readable.
  await expect(page.locator("#loading")).toBeVisible();
  await expect(page.locator("#loading")).toHaveClass(/compact/);
  await expect(page.locator("#loadtitle")).toContainText("older history");
  await expect.poll(async () => (await state(page)).from).toBe(0);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("SLOW-DONE");
  await expect(page.locator("#loading")).toBeHidden();
  // The older lines are in front, the new ones at the end, each once.
  const text = await allText(page);
  expect([...text.matchAll(/^old-(\d+)-/gm)].length).toBe(3000);
  expect([...text.matchAll(/^slow-(\d+)-$/gm)].map((m) => Number(m[1]))).toEqual(Array.from({ length: 30 }, (_, i) => i + 1));
  expect(text.indexOf("old-003000-")).toBeLessThan(text.indexOf("row-1-"));
  // The view stayed on its lines.
  expect((await shown(page)).split("\n")[0]).toBe(top);
});

test("seen history is kept up to 200,000 lines; back at the newest lines the usual limit holds, and the rest can be loaded again", async ({ page }) => {
  test.setTimeout(180000);
  // 450,000 short lines, a place every 50,000: one piece of 1 MiB is more lines than the page holds.
  const hist = history(450000, 50000, (i) => (i % 50000 === 1 ? "mark-" + i : "") + "\r\n");
  const calls = await serve(page, hist);
  await open(page);
  await run(page, "rows 80", "PRINTED-80");
  await hello(page, hist.end, 0);
  await toTop(page);
  await page.locator("#olderbtn").click();
  await expect.poll(async () => (await state(page)).held, { timeout: 60000 }).toBe(200000);
  expect(calls.length).toBe(1);
  await toTop(page);
  await expect(band(page)).toHaveAttribute("data-kind", "limit");
  await expect(page.locator("#olderbtn")).toHaveText("The page holds 200,000 lines of this tab and loads no more. Download history has all of it.");
  await expect(page.locator("#olderbtn")).toBeDisabled();
  await page.keyboard.press("Shift+PageUp");
  await page.waitForTimeout(300);
  expect(calls.length, "nothing more is asked for").toBe(1);
  // Output that comes while the history is on show does not push it over the limit.
  await page.keyboard.type("echo STILL-HERE");
  await page.keyboard.press("Enter");
  await expect.poll(() => allText(page)).toContain("STILL-HERE");
  expect((await state(page)).held).toBeLessThanOrEqual(200000);
  // Back at the newest lines: the usual limit, and the replay's lines are all there.
  await page.evaluate(() => { viewOffset = 0; requestRender(); });
  await expect.poll(async () => (await state(page)).held).toBeLessThanOrEqual(50000);
  const s = await state(page);
  expect(s.from, "the first line held is at a place the page knows again").toBe(hist.end);
  expect(await allText(page)).toContain("row-1-");
  // ... and what went can be loaded again.
  await toTop(page);
  await expect(page.locator("#olderbtn")).toHaveText(/^Show older history \(about .* more\)$/);
});

test("one piece of 1 MiB is in front within half a second, in stretches that leave the page free", async ({ page }) => {
  // Lines of about 60 bytes: 1 MiB is about 17,000 of them.
  const hist = history(40000, 1000, (i) => "old-" + String(i).padStart(6, "0") + "-" + "abcdefghij".repeat(5) + "\r\n");
  await serve(page, hist);
  await open(page);
  await run(page, "rows 80", "PRINTED-80");
  await hello(page, hist.end, 0);
  await toTop(page);
  const took = await page.evaluate(async () => {
    // The longest stretch the page was busy in one go, by a timer that should fire every 4 ms.
    let longest = 0, last = performance.now();
    const tick = setInterval(() => { const now = performance.now(); longest = Math.max(longest, now - last); last = now; }, 4);
    const from = term.histFrom;
    const t0 = performance.now();
    document.getElementById("olderbtn").click();
    while (term.histFrom === from) await new Promise((r) => setTimeout(r, 2));
    const ms = performance.now() - t0;
    clearInterval(tick);
    return { ms, longest, bytes: from - term.histFrom };
  });
  console.log(`older: ${took.bytes} bytes in front in ${took.ms.toFixed(0)} ms; the longest stretch ${took.longest.toFixed(0)} ms`);
  expect(took.bytes).toBeGreaterThan(900000);
  expect(took.ms).toBeLessThan(1500); // the aim is 500 ms; the margin is for a machine that is busy
  expect(took.longest).toBeLessThan(150); // the aim is 50 ms
});

test("a screen without history keeps its first row free: the band comes when scrolling up is tried, and goes when something is typed", async ({ page }) => {
  const hist = history(500, 100);
  await serve(page, hist);
  await open(page);
  await page.evaluate(() => { term.scrollback = []; term.sbDropped = 0; term.setHistoryStart(0); });
  await hello(page, hist.end, 0);
  expect((await state(page)).held).toBe(0);
  await page.waitForTimeout(200);
  await expect(band(page)).toBeHidden();
  await page.mouse.move(300, 300);
  await page.mouse.wheel(0, -200);
  await expect(band(page)).toBeVisible();
  await page.keyboard.type("x");
  await expect(band(page)).toBeHidden();
  await page.keyboard.press("Backspace");
  // By the key: the first press asks for the band, the second is a press on it.
  await page.keyboard.press("Shift+PageUp");
  await expect(band(page)).toBeVisible();
  expect((await state(page)).from).toBe(hist.end);
  await page.keyboard.press("Shift+PageUp");
  await expect.poll(async () => (await state(page)).from).toBe(0);
  expect((await state(page)).held).toBe(500);
  expect((await state(page)).offset, "the view is still at the newest lines").toBe(0);
});

test("the server says the stretch is gone (410): there is nothing older, and the band goes", async ({ page }) => {
  const hist = history(500, 100);
  const calls = await serve(page, hist, { fail: { status: 410, times: 99 } });
  await open(page);
  await run(page, "rows 80", "PRINTED-80");
  await hello(page, hist.end, 0);
  await toTop(page);
  const before = await shown(page);
  await page.locator("#olderbtn").click();
  await expect(band(page)).toBeHidden();
  expect(calls.length).toBe(1);
  expect((await state(page)).oldest).toBe(hist.end);
  expect(await shown(page)).toBe(before);
});

test("the server says the place is not one it can begin at (409): the band offers to load the tab again", async ({ page }) => {
  const hist = history(500, 100);
  const calls = await serve(page, hist, { fail: { status: 409, times: 99 } });
  await open(page);
  await run(page, "rows 80", "PRINTED-80");
  await hello(page, hist.end, 0);
  await toTop(page);
  await page.locator("#olderbtn").click();
  await expect(band(page)).toHaveAttribute("data-kind", "reload");
  await expect(page.locator("#olderbtn")).toHaveText("Show older history (the tab is loaded again first)");
  expect(calls.length).toBe(1);
  expect((await state(page)).from).toBeNull();
  // Copy history says that there is older history, without a size.
  await page.evaluate(() => { window.__copied = []; Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText: async (t) => { window.__copied.push(t); } } }); });
  await page.locator("#more").click();
  await page.locator("#copyhistory").click();
  await expect(page.locator("#clipnote")).toContainText("older history, which is on the server and not loaded");
  // Pressed: the tab is attached again, and the places are the ones the
  // server's hello names. This server keeps no store: its replay is all
  // there is, nothing older is asked for, and the band goes.
  await page.locator("#clipnoteclose").click();
  await page.locator("#olderbtn").click();
  await expect.poll(async () => (await state(page)).from).toBe(0);
  expect((await state(page)).oldest).toBe(0);
  await expect.poll(() => allText(page)).toContain("PRINTED-80");
  await toTop(page);
  await expect(band(page)).toBeHidden();
  expect(calls.length, "nothing was asked for again").toBe(1);
});

test("a server without a store has nothing older: its hello says so, and there is no band", async ({ page }) => {
  // More than the server keeps in memory (256 KiB), with no store.
  await open(page);
  await run(page, "rows 30000", "PRINTED-30000");
  const id = await page.evaluate(() => sessionId);
  await page.goto(`${base}/?token=${TOKEN}&session=${id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("PRINTED-30000");
  const said = await page.evaluate(() => helloHistory);
  expect(said.from).toBeGreaterThan(0);
  expect(said.oldest, "the oldest place is the replay's").toBe(said.from);
  await toTop(page);
  await expect(band(page)).toBeHidden();
});

// --- History that is not saved (Issue #140 B6; BT-009 FR-17) --------------------
// The server's side (A6) stops keeping history when its disk is nearly
// full. The built product has no way to be told that its disk is full, so
// the messages are handed to the page here as the server sends them, and
// the history route is answered by the test.
const histbar = (page) => page.locator("#histbar");

test("the server stops keeping history: a bar says so and stays; saving again is said, and that can be closed", async ({ page }) => {
  await open(page);
  await expect(histbar(page)).toBeHidden();
  await page.evaluate(() => noteHistoryRetention({ type: "history_retention", stopped: true, free_bytes: 300 * 1048576 }));
  await expect(histbar(page)).toBeVisible();
  await expect(page.locator("#histtext")).toContainText("History is not being saved");
  await expect(page.locator("#histtext")).toContainText("300.0 MB free");
  await expect(page.locator("#histclose")).toBeHidden();
  // The terminal is below it, and still the terminal.
  await run(page, "rows 5", "PRINTED-5");
  expect(await page.locator("#term").innerText()).not.toContain("History is not being saved");
  // Said again by the server (another page's attach): one bar.
  await page.evaluate(() => noteHistoryRetention({ type: "history_retention", stopped: true, free_bytes: 200 * 1048576 }));
  await expect(page.locator("#histtext")).toContainText("200.0 MB free");
  // Room again.
  await page.evaluate(() => noteHistoryRetention({ type: "history_retention", stopped: false, free_bytes: 2 * 1073741824 }));
  await expect(page.locator("#histtext")).toContainText("History is being saved again");
  await expect(page.locator("#histclose")).toBeVisible();
  await page.locator("#histclose").click();
  await expect(histbar(page)).toBeHidden();
  await expect(page.locator("#ime")).toBeFocused();
  // A server that keeps history and says so changes nothing.
  await page.evaluate(() => noteHistoryRetention({ type: "history_retention", stopped: false, free_bytes: 3 * 1073741824 }));
  await expect(histbar(page)).toBeHidden();
});

test("a hello that says history is stopped shows the bar at once; one that says it is kept takes it away", async ({ page }) => {
  await open(page);
  await page.evaluate(() => noteHistoryHello({ type: "session", history_stopped: true }));
  await expect(histbar(page)).toBeVisible();
  await expect(page.locator("#histtext")).toContainText("History is not being saved");
  expect(await page.locator("#histtext").innerText()).not.toContain("free");
  await page.evaluate(() => noteHistoryHello({ type: "session", history_stopped: false }));
  await expect(page.locator("#histtext")).toContainText("History is being saved again");
  await page.locator("#histclose").click();
  // A server that does not say (an older one): nothing.
  await page.evaluate(() => noteHistoryHello({ type: "session" }));
  await expect(histbar(page)).toBeHidden();
  // The real hello of this server says it keeps history: no bar after an attach.
  const id = await page.evaluate(() => sessionId);
  await page.goto(`${base}/?token=${TOKEN}&session=${id}`);
  await expect.poll(() => allText(page)).not.toBe("\n");
  await page.waitForTimeout(500);
  await expect(histbar(page)).toBeHidden();
});

test("output that could not be saved is said for its tab, added up, until closed", async ({ page }) => {
  await open(page);
  await page.evaluate(() => noteHistoryLost({ type: "history_lost", bytes: 3 * 1048576 }));
  await expect(page.locator("#histtext")).toContainText("3.0 MB of this tab's output could not be saved");
  await page.evaluate(() => noteHistoryLost({ type: "history_lost", bytes: 2 * 1048576 }));
  await expect(page.locator("#histtext")).toContainText("5.0 MB of this tab's output could not be saved");
  await page.locator("#histclose").click();
  await expect(histbar(page)).toBeHidden();
  // More of it is said again, from there on.
  await page.evaluate(() => noteHistoryLost({ type: "history_lost", bytes: 1048576 }));
  await expect(page.locator("#histtext")).toContainText("1.0 MB of this tab's output could not be saved");
});

test("the bar is of the tab on show: another tab does not show this one's amount, and coming back shows it again", async ({ page }) => {
  await open(page);
  const first = await page.evaluate(() => sessionId);
  await page.evaluate(() => noteHistoryLost({ type: "history_lost", bytes: 3 * 1048576 }));
  await expect(page.locator("#histtext")).toContainText("3.0 MB of this tab's output could not be saved");
  // At the switch itself, before the other tab's server has said
  // anything (it may never: the attach can fail).
  const shown = () => ({ show: document.getElementById("histbar").classList.contains("show"), text: document.getElementById("histtext").textContent });
  const atNew = await page.evaluate(`(() => { openNewSession(); return (${shown})(); })()`);
  expect(atNew.show, "a new tab has lost nothing: " + atNew.text).toBe(false);
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  await expect.poll(() => page.evaluate(() => sessionId), { timeout: 30000 }).not.toBe(null);
  await expect(histbar(page)).toBeHidden();
  // Back: the amount was kept for its tab.
  const atBack = await page.evaluate(`((id) => { switchToSession(id); return (${shown})(); })(${JSON.stringify(first)})`);
  expect(atBack.show).toBe(true);
  expect(atBack.text).toContain("3.0 MB of this tab's output could not be saved");
  await expect.poll(() => page.evaluate(() => streamSession), { timeout: 30000 }).toBe(first);
  // No session at all (the last tab was closed): no tab's amount.
  const atNone = await page.evaluate(`(() => { showNoSession(); return (${shown})(); })()`);
  expect(atNone.show, "no tab is on show: " + atNone.text).toBe(false);
});

test("the bar takes its height from the terminal: the rows are counted again, and the server is told", async ({ page }) => {
  await open(page);
  const fits = () => page.evaluate(() => ({ rows: term.rows, room: Math.max(5, Math.floor(document.getElementById("termwrap").clientHeight / lineH)) }));
  const before = await fits();
  expect(before.rows).toBe(before.room);
  await page.evaluate(() => noteHistoryRetention({ type: "history_retention", stopped: true, free_bytes: 300 * 1048576 }));
  await expect(histbar(page)).toBeVisible();
  const under = await fits();
  expect(under.room, "the bar is higher than a row").toBeLessThan(before.rows);
  expect(under.rows, "the terminal has the rows there is room for").toBe(under.room);
  // The program in the tab is told the same number.
  await page.keyboard.type(`node -e "console.log('ROWS='+process.stdout.rows+'=')"`);
  await page.keyboard.press("Enter");
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain(`ROWS=${under.rows}=`);
  // The bar goes: the rows come back.
  await page.evaluate(() => noteHistoryRetention({ type: "history_retention", stopped: false, free_bytes: 2 * 1073741824 }));
  await page.locator("#histclose").click();
  await expect(histbar(page)).toBeHidden();
  const after = await fits();
  expect(after.rows).toBe(before.rows);
  await page.keyboard.type(`node -e "console.log('AGAIN='+process.stdout.rows+'=')"`);
  await page.keyboard.press("Enter");
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain(`AGAIN=${before.rows}=`);
});

test("a hello that does not say (an older server), while history is known to be stopped: the bar goes, and saving again is not said", async ({ page }) => {
  await open(page);
  await page.evaluate(() => noteHistoryRetention({ type: "history_retention", stopped: true, free_bytes: 300 * 1048576 }));
  await expect(page.locator("#histtext")).toContainText("History is not being saved");
  await page.evaluate(() => noteHistoryHello({ type: "session" }));
  await expect(histbar(page)).toBeHidden();
  expect(await page.locator("#histtext").innerText()).not.toContain("saved again");
  // ... and a later one that says it keeps history has nothing to take back.
  await page.evaluate(() => noteHistoryHello({ type: "session", history_stopped: false }));
  await expect(histbar(page)).toBeHidden();
});

test("Show older history comes to a stretch that was not saved: a line stands for it, and what is before it follows", async ({ page }) => {
  // 400 lines the store holds, then 3 MB that it does not, then the replay.
  const hist = history(400, 100);
  const gap = 3 * 1048576;
  const calls = [];
  await page.route(/\/sessions\/[^/]+\/history\?/, async (route) => {
    const before = Number(new URL(route.request().url()).searchParams.get("before"));
    calls.push(before);
    const head = { "Content-Type": "application/octet-stream", "X-BT-History-To": String(before) };
    if (before === hist.end + gap) {
      await route.fulfill({ status: 200, headers: { ...head, "X-BT-History-From": String(hist.end), "X-BT-History-More": "1", "X-BT-History-Gap": `${hist.end}-${hist.end + gap}` }, body: "" });
    } else if (before === hist.end) {
      await route.fulfill({ status: 200, headers: { ...head, "X-BT-History-From": "0", "X-BT-History-More": "0" }, body: hist.bytes });
    } else {
      await route.fulfill({ status: 409, body: "" });
    }
  });
  await open(page);
  await run(page, "rows 80", "PRINTED-80");
  await hello(page, hist.end + gap, 0);
  await toTop(page);
  const was = await state(page);
  await page.locator("#olderbtn").click();
  await expect.poll(async () => (await state(page)).from).toBe(hist.end);
  const now = await state(page);
  expect(now.held, "one line stands for the stretch").toBe(was.held + 1);
  const first = await page.evaluate(() => ({ text: term.rowText(term.scrollback[0]), fg: term.scrollback[0][0].s.fg }));
  expect(first.text).toContain("3.0 MB of output was not saved here");
  expect(first.fg, "in a colour of its own").not.toBeNull();
  // The band is there for what lies before the stretch.
  await toTop(page);
  await expect(band(page)).toBeVisible();
  await expect(page.locator("#olderbtn")).toHaveText(/^Show older history \(about \d+ KB more\)$/);
  await page.locator("#olderbtn").click();
  await expect.poll(async () => (await state(page)).from).toBe(0);
  expect(calls).toEqual([hist.end + gap, hist.end]);
  const rows = await page.evaluate(() => term.scrollback.slice(0, 402).map((r) => term.rowText(r)));
  expect(rows[0]).toBe("old-000001-plain");
  expect(rows[399]).toBe("old-000400-green");
  expect(rows[400]).toContain("was not saved here");
  expect(await oldLines(page)).toEqual(Array.from({ length: 400 }, (_, i) => i + 1));
  await toTop(page);
  await expect(band(page)).toBeHidden();
});

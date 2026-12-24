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
} else if (what === "fat") {
  // Lines of 400 characters, numbered: a lot of output.
  const n = Number(process.argv[3]);
  const pad = "x".repeat(389);
  let i = 1;
  const more = () => {
    let s = "";
    for (let k = 0; k < 2000 && i <= n; k++, i++) s += "fat-" + String(i).padStart(6, "0") + "-" + pad + "\\r\\n";
    if (i > n) s += "PRINTED-" + n + "\\r\\n";
    if (!process.stdout.write(s) && i <= n) process.stdout.once("drain", more);
    else if (i <= n) setImmediate(more);
  };
  more();
} else if (what === "prog") {
  // A full-screen program that draws a lot and ends.
  out("\\x1b[?1049h\\x1b[2J");
  for (let i = 1; i <= 3000; i++) out("\\x1b[" + (1 + i % 20) + ";1HPROGRAM-SCREEN-" + i + "-" + "#".repeat(60));
  out("\\x1b[?1049l");
  out("PROG-DONE\\r\\n");
} else if (what === "redraw" || what === "delta") {
  process.stdin.setRawMode(true);
  out("\\x1b[?1049h\\x1b[?25l\\x1b[?1h\\x1b[2J\\x1b[1;1HANCHOR");
  // Pace updates so ConPTY also emits more than the default replay cap.
  let frame = 0;
  const timer = setInterval(() => {
    let rows = "";
    for (let r = 2; r <= 19; ++r) rows += "\\x1b[" + r + ";1Hstale-" + String(frame % 10).repeat(65);
    out(rows);
    if (++frame < 400) return;
    clearInterval(timer);
    if (what === "redraw") out("\\x1b[0m\\x1b[H\\x1b[2J");
    out("\\x1b[3;5HLAST-FRAME\\x1b[6;1HREADY-ATTACH");
  }, 5);
  process.stdin.on("data", d => {
    if (d.toString().includes("q")) process.stdout.write("\\x1b[?1l\\x1b[?25h\\x1b[?1049lBACK-TO-MAIN\\r\\n", () => process.exit(0));
    else out("\\x1b[8;2HAFTER-ATTACH");
  });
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
  // 20,000 lines of 42 bytes (43 where the terminal makes CR CR LF of
  // the program's CR LF: all but Windows): the replay's first byte is where a line
  // begins only by chance. The screen's first line is a whole one.
  expect(s0.from).toBeGreaterThanOrEqual(hello.from);
  expect(s0.from - hello.from).toBeLessThan(process.platform === "win32" ? 42 : 43);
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
  // (The command is longer than a row where the path of the temporary directory is long.)
  const command = held.rows.slice(0, held.rows.findIndex((row) => row.startsWith("wide-000001-"))).join("");
  expect(command, "the first output: the command that printed them").toContain("wide 20000");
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

for (const kind of ["redraw", "delta"]) {
  test("attach to a running full-screen program with " + kind + " updates", async ({ page }) => {
    await open(page);
    await run(page, kind, "READY-ATTACH");
    const view = () => page.evaluate(() => ({
      text: term.screenText(), alt: term.altActive,
      cursor: term.cursorVisible, arrows: term.appCursor
    }));
    const before = await view();
    expect(before.alt).toBe(true);
    expect(before.text.includes("ANCHOR")).toBe(kind === "delta");
    let replayBytes;
    page.on("websocket", ws => ws.on("framereceived", ({ payload }) => {
      if (typeof payload !== "string") return;
      const msg = JSON.parse(payload);
      if (msg.type === "session") replayBytes = msg.replay_bytes;
    }));
    await again(page, "READY-ATTACH");
    if (kind === "redraw") expect(replayBytes).toBeLessThan(4096);
    else expect(replayBytes).toBeGreaterThan(256 * 1024);
    expect(await view()).toEqual(before);
    await page.keyboard.type("x");
    await expect.poll(() => allText(page)).toContain("AFTER-ATTACH");
    await page.keyboard.type("q");
    await expect.poll(() => allText(page)).toContain("BACK-TO-MAIN");
    expect((await view()).alt).toBe(false);
    expect(await allText(page)).not.toContain("READY-ATTACH");
  });
}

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
// The numbered lines of a downloaded text: each one's number where it
// comes first, and how many came again. (The file is the lines in the
// order they were written, BT-003 FR-55: where the console draws its
// screen anew — ConPTY does when a page attaches — those lines are in it
// once more.)
function numbered(text) {
  const first = [], seen = new Set();
  let again = 0;
  for (const m of text.matchAll(/^wide-(\d{6})-abcdefghijklmnopqrstuvwxyz01\r?$/gm)) {
    const n = Number(m[1]);
    if (seen.has(n)) again++;
    else { seen.add(n); first.push(n); }
  }
  return { first, again };
}
async function saved(download) {
  const to = path.join(tmp, "saved-" + Date.now() + ".txt");
  await download.saveAs(to);
  return fs.readFileSync(to, "utf8");
}

test("Download history saves the whole history as a text file: also what the page has not loaded", async ({ page }) => {
  test.setTimeout(240000);
  await open(page);
  await page.locator("#more").click();
  await expect(dl(page)).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(dl(page)).toHaveText("Download history");
  await run(page, "wide 20000", "PRINTED-20000");
  await page.waitForTimeout(2500); // a save
  await again(page, "PRINTED-20000");
  const s0 = await state(page);
  expect(s0.from, "the page holds the last part only").toBeGreaterThan(256 * 1024);
  await page.locator("#more").click();
  const [download] = await Promise.all([page.waitForEvent("download", { timeout: 60000 }), dl(page).click()]);
  expect(download.suggestedFilename(), "the name the server gives: the tab's").toMatch(/^[\w.-]+-history\.txt$/);
  expect(download.url(), "the browser's own download, from the server").toContain(`/sessions/${await page.evaluate(() => sessionId)}/history.txt`);
  const text = await saved(download);
  const lines = text.split(/\r?\n/);
  const got = numbered(text);
  expect(got.first, "every line, in order").toEqual(upTo(20000));
  const rows = await page.evaluate(() => term.rows);
  expect(got.again, "lines that are there again: no more than the screens the console drew anew").toBeLessThanOrEqual(2 * rows);
  expect(lines.some((l) => l.includes("wide 20000")), "from the first output on").toBe(true);
  expect(lines.some((l) => l === "PRINTED-20000")).toBe(true);
  expect(text.includes("\x1b"), "plain text: no escape sequences").toBe(false);
  // The page is as it was: nothing was loaded into it, and the keys go to the terminal.
  expect(await state(page)).toEqual(s0);
  await expect(dl(page)).toHaveText("Download history");
  await expect(dl(page)).toBeEnabled();
  await expect(page.locator("#clipnote")).toBeHidden();
  await expect(page.locator("#ime")).toBeFocused();
});

test("the server cannot give the file: said in the page, and nothing is downloaded", async ({ page }) => {
  test.setTimeout(120000);
  await open(page);
  await run(page, "wide 200", "PRINTED-200");
  let downloads = 0;
  page.on("download", () => { downloads++; });
  // The answer takes its time: the button waits.
  let release;
  await page.route(/history\.txt/, async (route) => { await new Promise((r) => { release = r; }); await route.fulfill({ status: 503, body: "" }); });
  await page.locator("#more").click();
  await dl(page).click();
  await expect(dl(page)).toHaveText("Preparing download…");
  await expect(dl(page)).toBeDisabled();
  release();
  await expect(page.locator("#clipnote")).toContainText("starting or being updated");
  await expect(dl(page)).toHaveText("Download history");
  await page.locator("#clipnoteclose").click();
  await page.unroute(/history\.txt/);
  // The tab is gone on the server (404), the server is not ready (503).
  for (const [status, said] of [[404, "closed"], [503, "starting or being updated"]]) {
    await page.route(/history\.txt/, (route) => route.fulfill({ status, body: "" }));
    await page.locator("#more").click();
    await dl(page).click();
    await expect(page.locator("#clipnote")).toContainText("History was not downloaded: ");
    await expect(page.locator("#clipnote")).toContainText(said);
    await expect(dl(page)).toHaveText("Download history");
    await page.locator("#clipnoteclose").click();
    await page.unroute(/history\.txt/);
  }
  expect(downloads, "no file was made").toBe(0);
  // And then it works.
  await page.locator("#more").click();
  const [download] = await Promise.all([page.waitForEvent("download", { timeout: 60000 }), dl(page).click()]);
  expect(await saved(download)).toContain("PRINTED-200");
});

test("a history of 100 MB is downloaded without the page holding it", async ({ page }) => {
  test.setTimeout(900000);
  await open(page);
  // 250,000 lines of 402 bytes.
  await page.keyboard.type(`node "${say}" fat 250000`);
  await page.keyboard.press("Enter");
  await expect.poll(() => page.evaluate(() => term.screenText().includes("PRINTED-250000")), { timeout: 600000, intervals: [1000] }).toBe(true);
  await page.waitForTimeout(3000); // a save
  const heap = () => page.evaluate(() => performance.memory ? performance.memory.usedJSHeapSize : 0);
  const before = await heap();
  let most = 0;
  const watch = setInterval(async () => { try { most = Math.max(most, await heap()); } catch (e) { /* the page is busy */ } }, 100);
  const t0 = Date.now();
  await page.locator("#more").click();
  const [download] = await Promise.all([page.waitForEvent("download", { timeout: 300000 }), dl(page).click()]);
  const ms = Date.now() - t0;
  const to = path.join(tmp, "saved-long.txt");
  await download.saveAs(to); // (waits for the whole file)
  clearInterval(watch);
  most = Math.max(most, await heap());
  const size = fs.statSync(to).size;
  console.log(`download: ${(size / 1048576).toFixed(1)} MB in ${ms} ms; the page's heap ${(before / 1048576).toFixed(1)} MB before, ${(most / 1048576).toFixed(1)} MB at the most`);
  // 100 MB as the lines were printed (250,000 of 400 characters and a line
  // end): the file is the lines and no more than them, since the text is
  // read as the screen it was drawn on (BT-003 FR-55, version 17).
  expect(size).toBeGreaterThan(100 * 1000 * 1000);
  // Every line is in it: read in pieces, as it is large.
  const fd = fs.openSync(to, "r");
  const buf = Buffer.alloc(1 << 20);
  let rest = "", next = 1, firstSeen = 0;
  for (;;) {
    const n = fs.readSync(fd, buf, 0, buf.length);
    if (!n) break;
    const lines = (rest + buf.toString("latin1", 0, n)).split("\n");
    rest = lines.pop();
    for (const l of lines) {
      const m = /^fat-(\d{6})-x/.exec(l); // (how the console wraps a long line is the server's text: BT-003 FR-55)
      if (m && Number(m[1]) === next) { next++; firstSeen++; }
    }
  }
  fs.closeSync(fd);
  expect(firstSeen, "the start of every line, in order").toBe(250000);
  expect(most - before, "the page's own memory does not grow with the file").toBeLessThan(16 * 1048576);
  await expect(dl(page)).toHaveText("Download history");
});

// --- A stretch the store does not hold (Issue #140 B6; BT-009 FR-17) ------------
// The product stops keeping history when its disk is nearly full, and the
// built product cannot be told that it is. So the store is written here
// the way such a time leaves it (as the server's own test does,
// rust/tests/history_e2e.rs): an earlier piece, then output that was not
// kept, then the history file. The index's format is version 3.
test("the store has a stretch it does not hold: a line stands for it among the older lines, and the history before it follows", async ({ page }) => {
  test.setTimeout(240000);
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-older-gap-"));
  fs.mkdirSync(path.join(dir, "history"));
  const port = await freePort();
  const config = path.join(dir, "config.toml");
  fs.writeFileSync(config, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\n`);
  // 2 MiB of numbered lines: the first 1 MiB is in an earlier piece, the
  // next 400 KiB or so were not kept, the file holds the rest, and memory
  // kept the last 100 KiB or so of that.
  const lines = [];
  let size = 0;
  while (size < 2 * 1048576) { const l = `${String(lines.length + 1).padStart(7, "0")} compiling module::path::item\r\n`; lines.push(l); size += l.length; }
  const all = Buffer.from(lines.join(""), "latin1");
  const lineAfter = (at) => all.indexOf(0x0a, at) + 1;
  const pieceEnd = lineAfter(1 << 20), origin = lineAfter((1 << 20) + 400 * 1024), start = lineAfter(all.length - 100 * 1024);
  const file = (from, end) => { const head = Buffer.alloc(16); head.write("BTHIST1\n", "latin1"); head.writeBigUInt64LE(BigInt(from), 8); return Buffer.concat([head, all.subarray(from, end)]); };
  const piece = `open-bbbb2222.0-${pieceEnd}.log`;
  fs.writeFileSync(path.join(dir, "history", piece), file(0, pieceEnd));
  fs.writeFileSync(path.join(dir, "history", "open-bbbb2222.log"), file(origin, all.length));
  fs.writeFileSync(path.join(dir, "sessions.index.json"), JSON.stringify({
    version: 3, migrated_from: null, past_sessions: [],
    sessions: [{ id: "bbbb2222", name: "shell-1", user_name: null, cwd: null, created_at: null, alive: false,
      history: { file: "open-bbbb2222.log", from: origin, start, end: all.length, earlier: [{ file: piece, from: 0, end: pieceEnd }] } }],
  }));
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const product = spawn(process.env.BT_E2E_SERVER || built, ["--config", config], { env: { ...process.env, HOME: dir, BT_NO_TRAY: "1" }, cwd: dir, stdio: "ignore" });
  try {
    const at = `http://127.0.0.1:${port}`;
    const deadline = Date.now() + 30000;
    for (;;) {
      try { const res = await fetch(`${at}/sessions`, { headers: { Authorization: `Bearer ${TOKEN}` } }); if (res.ok && (await res.json()).length === 1) break; } catch (e) { /* not listening yet */ }
      if (Date.now() > deadline) throw new Error("the server did not restore the session");
      await new Promise((r) => setTimeout(r, 200));
    }
    const asked = [];
    page.on("response", (res) => { if (/\/history\?/.test(res.url())) asked.push({ before: Number(new URL(res.url()).searchParams.get("before")), status: res.status(), from: Number(res.headers()["x-bt-history-from"]), gap: res.headers()["x-bt-history-gap"] || null }); });
    await page.goto(`${at}/?token=${TOKEN}&session=bbbb2222`);
    await expect.poll(() => allText(page), { timeout: 30000 }).toContain("session restored after restart");
    await page.waitForTimeout(1000);
    const s0 = await state(page);
    expect(s0.oldest, "the history begins with the earlier piece").toBe(0);
    expect(s0.from).toBeGreaterThanOrEqual(start);
    // Up, piece by piece, to the first byte.
    for (let i = 0; i < 12 && (await state(page)).from > 0; i++) {
      const was = (await state(page)).from;
      await toTop(page);
      await expect(band(page)).toBeVisible();
      await page.locator("#olderbtn").click();
      await expect.poll(async () => (await state(page)).from, { timeout: 30000 }).toBeLessThan(was);
      await expect.poll(() => page.evaluate(() => older === null), { timeout: 30000 }).toBe(true);
    }
    expect((await state(page)).from).toBe(0);
    const gaps = asked.filter((a) => a.gap);
    expect(gaps, "the server said once that a stretch is not there").toEqual([{ before: origin, status: 200, from: pieceEnd, gap: `${pieceEnd}-${origin}` }]);
    expect(asked.every((a) => a.status === 200)).toBe(true);
    // The rows: the lines of the piece, the line that stands for the
    // stretch, the lines of the file.
    const rows = await page.evaluate(() => term.scrollback.concat(term.grid).map((r) => term.rowText(r)));
    const marks = rows.map((r, i) => (/of output was not saved here/.test(r) ? i : -1)).filter((i) => i >= 0);
    expect(marks.length, "one line stands for it").toBe(1);
    const kb = Math.round((origin - pieceEnd) / 1024);
    expect(rows[marks[0]]).toBe(`--- ${kb} KB of output was not saved here ---`);
    const number = (r) => { const m = /^(\d{7}) compiling module::path::item$/.exec(r); return m ? Number(m[1]) : null; };
    const above = rows.slice(0, marks[0]).map(number), below = rows.slice(marks[0] + 1).map(number).filter((n) => n !== null);
    const lineNo = (at) => all.subarray(0, at).toString("latin1").split("\n").length; // the number of the line that begins at `at`
    expect(above, "the earlier piece, every line once, up to the stretch").toEqual(Array.from({ length: lineNo(pieceEnd) - 1 }, (_, i) => i + 1));
    expect(below, "the file, every line once, from the stretch on").toEqual(Array.from({ length: lines.length - lineNo(origin) + 1 }, (_, i) => lineNo(origin) + i));
    await toTop(page);
    await expect(band(page)).toBeHidden();
  } finally {
    product.kill();
    await new Promise((r) => setTimeout(r, 500));
    try { fs.rmSync(dir, { recursive: true, force: true }); } catch (e) { /* a shell may still hold it */ }
  }
});

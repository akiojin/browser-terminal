// A long history costs the page nothing (BT-009 FR-8).
//
// The page keeps every line of the history as data and makes page elements
// only for the rows in view: however long the history, the document holds
// the same number of elements, and painting does the same work. Moving
// the view — the wheel, the keys, the scrollbar — reaches every line,
// from the first to the last.
//
// The program in the shell prints numbered lines; the checks count what
// the document really holds and read what it really shows.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
let server, tmp, base, printer;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-scrollback-"));
  // Prints `row-1-` … `row-<n>-`, then a line that says it is done.
  printer = path.join(tmp, "rows.js").replace(/\\/g, "/");
  fs.writeFileSync(printer, `
const n = Number(process.argv[2]);
let out = "";
for (let i = 1; i <= n; i++) {
  out += "row-" + i + "-\\r\\n";
  if (i % 2000 === 0) { process.stdout.write(out); out = ""; }
}
process.stdout.write(out + "PRINTED-" + n + "\\r\\n");
// Stays unless told to leave: the prompt does not come back under the lines.
if (process.argv[3] !== "leave") setInterval(() => {}, 1000);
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
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.waitForTimeout(1500); // the shell's line editor is up
}

// Print `n` numbered lines in the attached session and wait for the last.
// (`leave`: the program ends, so that another can be run after it.)
async function print(page, n, leave = false) {
  await page.keyboard.type(`node "${printer}" ${n}${leave ? " leave" : ""}`);
  await page.keyboard.press("Enter");
  await expect(page.locator("#term")).toContainText(`PRINTED-${n}`, { timeout: 120000 });
  await page.waitForTimeout(300);
}

// The lines the page shows, top to bottom (what is in the document).
const shown = (page) => page.evaluate(() =>
  [...document.querySelectorAll("#term .trow")].map((row) => row.innerText.replace(/\s+$/, "")));

// What the document holds for the screen.
const held = (page) => page.evaluate(() => ({
  rows: document.querySelectorAll("#term .trow").length,
  elements: document.querySelectorAll("#term *").length,
  nodes: (() => { let n = 0; const w = document.createTreeWalker(document.getElementById("term"), NodeFilter.SHOW_ALL); while (w.nextNode()) n++; return n; })(),
  screenRows: term.rows,
  history: term.scrollback.length,
}));

// Move the view by the wheel: far more than the history is long.
async function wheelTo(page, end) {
  await page.locator("#termwrap").hover();
  await page.mouse.wheel(0, end === "top" ? -4000000 : 4000000);
  await page.waitForTimeout(300);
}

test("the document holds the rows in view, however long the history", async ({ page }) => {
  await open(page);
  await print(page, 300, true);
  const short = await held(page);
  expect(short.rows, "one element per row of the screen").toBe(short.screenRows);

  await print(page, 30000);
  const long = await held(page);
  expect(long.history, "the lines are all kept as data").toBeGreaterThan(30000);
  expect(long.rows, "one element per row of the screen").toBe(long.screenRows);
  // A row of plain text is a row element, a span and its text: the
  // document's size is a small multiple of the screen's rows, and a
  // hundred times the history did not add to it.
  expect(long.nodes).toBeLessThanOrEqual(long.screenRows * 4);
  expect(long.nodes).toBeLessThanOrEqual(short.nodes + long.screenRows);

  // Scrolled into the middle and to the top it is the same.
  await page.locator("#termwrap").hover();
  await page.mouse.wheel(0, -200000);
  await page.waitForTimeout(300);
  const middle = await held(page);
  expect(middle.rows).toBe(long.screenRows);
  expect(middle.nodes).toBeLessThanOrEqual(long.screenRows * 4);
  await wheelTo(page, "top");
  const top = await held(page);
  expect(top.rows).toBe(long.screenRows);
  expect(top.nodes).toBeLessThanOrEqual(long.screenRows * 4);
});

test("the wheel reaches the first line and the last line of a long history", async ({ page }) => {
  await open(page);
  await print(page, 30000);
  expect((await shown(page)).join("\n")).toContain("row-30000-");
  expect((await shown(page)).join("\n")).not.toContain("row-1-\n");

  await wheelTo(page, "top");
  const top = await shown(page);
  // The very first line of the history is the first row shown, and the
  // first printed line is on the screen with its neighbours.
  expect(top[0]).toBe(await page.evaluate(() => term.rowText(term.scrollback[0])));
  expect(top).toContain("row-1-");
  expect(top).toContain("row-2-");
  expect(top.join("\n")).not.toContain("row-30000-");

  await wheelTo(page, "bottom");
  const bottom = await shown(page);
  expect(bottom).toContain("row-30000-");
  expect(bottom).toContain("PRINTED-30000");
  expect(await page.evaluate(() => viewOffset)).toBe(0);
});

test("the keys page through the history; what is shown is what Copy screen reads", async ({ page }) => {
  await open(page);
  await print(page, 500);
  const pageRows = await page.evaluate(() => term.rows);
  await page.keyboard.press("Shift+PageUp");
  await page.keyboard.press("Shift+PageUp");
  await expect.poll(() => page.evaluate(() => viewOffset)).toBe(2 * pageRows);
  // Copy screen takes its text from the data (never from the document):
  // the same lines, for the window in view. (The view is painted on the
  // next frame, so the document is read until it has caught up.)
  await expect.poll(async () => (await shown(page)).join("\n").replace(/\s+$/, ""))
    .toBe(await page.evaluate(() => term.visibleText(viewOffset)));
  const rows = await shown(page);
  expect(rows[rows.length - 1]).toMatch(/^row-\d+-$/);
  await page.keyboard.press("Shift+PageDown");
  await page.keyboard.press("Shift+PageDown");
  await expect.poll(() => page.evaluate(() => viewOffset)).toBe(0);
});

test("the scrollbar shows where the view is in the whole history, and dragging it reaches both ends", async ({ page }) => {
  await open(page);
  await print(page, 30000);
  const box = async (sel) => page.locator(sel).boundingBox();
  const wrap = await box("#termwrap");

  // At the live end the thumb is at the bottom of the track, and small:
  // one screen of thirty thousand lines.
  await page.locator("#sbtrack").hover();
  let thumb = await box("#sbthumb");
  expect(thumb.height).toBeLessThanOrEqual(wrap.height / 10);
  expect(Math.abs(thumb.y + thumb.height - (wrap.y + wrap.height))).toBeLessThanOrEqual(2);

  // Dragged to the top of the track: the first line.
  await page.mouse.move(thumb.x + thumb.width / 2, thumb.y + thumb.height / 2);
  await page.mouse.down();
  await page.mouse.move(thumb.x + thumb.width / 2, wrap.y + wrap.height / 2, { steps: 5 });
  await page.waitForTimeout(200); // the view is painted on the next frame
  const halfway = await shown(page);
  const mid = Number(/^row-(\d+)-$/.exec(halfway.find((l) => /^row-\d+-$/.test(l)))[1]);
  expect(mid, "halfway down the track is about halfway through the history").toBeGreaterThan(10000);
  expect(mid).toBeLessThan(20000);
  await page.mouse.move(thumb.x + thumb.width / 2, wrap.y - 50, { steps: 5 });
  await page.mouse.up();
  await page.waitForTimeout(200);
  expect(await shown(page)).toContain("row-1-");
  thumb = await box("#sbthumb");
  expect(Math.abs(thumb.y - wrap.y)).toBeLessThanOrEqual(2);

  // Dragged to the bottom: the last line, and the view is live again.
  await page.mouse.move(thumb.x + thumb.width / 2, thumb.y + thumb.height / 2);
  await page.mouse.down();
  await page.mouse.move(thumb.x + thumb.width / 2, wrap.y + wrap.height + 50, { steps: 5 });
  await page.mouse.up();
  await page.waitForTimeout(200);
  expect(await shown(page)).toContain("row-30000-");
  expect(await page.evaluate(() => viewOffset)).toBe(0);

  // A click on the track above the thumb goes one screen back.
  thumb = await box("#sbthumb");
  const pageRows = await page.evaluate(() => term.rows);
  await page.mouse.click(thumb.x + thumb.width / 2, wrap.y + wrap.height / 3);
  await expect.poll(() => page.evaluate(() => viewOffset)).toBe(pageRows);
  // Typing still goes to the shell afterwards (the click took no focus away).
  await page.keyboard.type("x");
  await expect.poll(() => page.evaluate(() => viewOffset)).toBe(0);
});

test("past the limit the oldest lines go; the first line kept is reached, and the document is no larger", async ({ page }) => {
  test.setTimeout(240000);
  await open(page);
  await print(page, 60000);
  const state = await held(page);
  const limit = await page.evaluate(() => term.scrollbackLimit);
  expect(limit).toBeGreaterThanOrEqual(50000);
  expect(state.history).toBeLessThanOrEqual(limit);
  expect(state.history).toBeGreaterThan(limit - 1000);
  expect(state.rows).toBe(state.screenRows);
  expect(state.nodes).toBeLessThanOrEqual(state.screenRows * 4);

  await wheelTo(page, "top");
  const top = await shown(page);
  const first = Number(/^row-(\d+)-$/.exec(top[0])[1]);
  // The lines kept are the newest ones: the first is 60,000 minus the
  // history's length (the screen holds the rest), give or take the lines
  // of the screen.
  expect(first).toBeGreaterThan(60000 - limit - 100);
  expect(first).toBeLessThanOrEqual(60000 - state.history + state.screenRows);
  expect(top[1]).toBe(`row-${first + 1}-`);
  await wheelTo(page, "bottom");
  expect(await shown(page)).toContain("row-60000-");
});

test("what is not in view is not in the document: the browser's find and Select All see the rows shown", async ({ page }) => {
  // The price of the above, and stated in BT-009 FR-8: the browser's own
  // find-in-page and Select All work on the document, so they reach the
  // rows in view and nothing else. (Copy screen reads the data.)
  await open(page);
  await print(page, 2000);
  expect(await page.locator("#term").innerText()).not.toContain("row-1000-");
  expect(await page.evaluate(() => term.scrollbackText().includes("row-1000-"))).toBe(true);
});

test("a screen that is not full shows each line once after the window is made smaller and taller", async ({ page }) => {
  // The console keeps its rows at the top of a window that still holds
  // them, and paints them again: rows the page had moved into its history
  // would be there twice.
  await open(page);
  await print(page, 5, true);
  await page.waitForTimeout(1000);
  const counts = () => page.evaluate(() => {
    const out = {};
    const take = (l) => { const m = /^row-(\d+)-$/.exec(l); if (m) out[m[1]] = (out[m[1]] || 0) + 1; };
    for (const row of term.scrollback) take(term.rowText(row));
    for (let y = 0; y < term.rows; y++) take(term.lineText(y));
    return out;
  });
  const once = { 1: 1, 2: 1, 3: 1, 4: 1, 5: 1 };
  expect(await counts()).toEqual(once);
  const rowsAt = () => page.evaluate(() => term.rows);
  const before = await rowsAt();
  await page.setViewportSize({ width: 1100, height: 520 });
  await expect.poll(rowsAt).toBeLessThan(before);
  await page.waitForTimeout(2500);
  expect(await counts(), "after the window shrank").toEqual(once);
  expect(await page.evaluate(() => term.scrollback.length), "nothing moved into the history").toBe(0);
  await page.setViewportSize({ width: 1100, height: 900 });
  await expect.poll(rowsAt).toBeGreaterThan(before);
  await page.waitForTimeout(2500);
  expect(await counts(), "after the window grew").toEqual(once);
});

// Issue #84: a taller window used to take as many lines out of the page's
// history as it had grown by — the page pulled them back onto the screen,
// and the console's repaint of its screen went over them.
test("a window made smaller and then taller loses no line of the history", async ({ page }) => {
  await open(page);
  await print(page, 300, true);
  await page.waitForTimeout(1000); // the prompt is back
  const lines = () => page.evaluate(() => {
    const out = [];
    for (const row of term.scrollback) out.push(term.rowText(row));
    for (let y = 0; y < term.rows; y++) out.push(term.lineText(y));
    return out.map((l) => /^row-(\d+)-$/.exec(l)).filter(Boolean).map((m) => Number(m[1]));
  });
  const whole = Array.from({ length: 300 }, (_, i) => i + 1);
  expect(await lines()).toEqual(whole);
  const rowsAt = () => page.evaluate(() => term.rows);
  const before = await rowsAt();

  await page.setViewportSize({ width: 1100, height: 420 });
  await expect.poll(rowsAt).toBeLessThan(before);
  await page.waitForTimeout(2500); // the console has painted its screen again
  const small = await rowsAt();
  expect(await lines(), "after the window shrank").toEqual(whole);

  await page.setViewportSize({ width: 1100, height: 900 });
  await expect.poll(rowsAt).toBeGreaterThan(small + 10);
  await page.waitForTimeout(2500);
  expect(await lines(), "after the window grew: every line, once, in order").toEqual(whole);

  // And they are reached: the first line is shown at the top of the history.
  await wheelTo(page, "top");
  expect(await shown(page)).toContain("row-1-");
});

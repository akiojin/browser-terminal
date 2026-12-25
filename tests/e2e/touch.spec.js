// Fingers (Issue #194; BT-009 FR-41, FR-19, FR-20), in a real browser that
// is sent touches: one finger scrolls the terminal — the history here, or
// the program while it takes the mouse — and glides on when it is let go
// moving; a long press lifts a tab, which is then dragged, or let go for
// its menu; a swipe on the tabs is still the row's scroll.
//
// In CI by the workflow Page E2E (as the other browser tests); by hand,
//   npx playwright test tests/e2e/touch.spec.js
// after `cargo build` in rust/.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const AUTH = { Authorization: `Bearer ${TOKEN}` };
let server, tmp, base, say, app, log;

test.use({ hasTouch: true });

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-touch-"));
  // Numbered lines: a history to scroll.
  say = path.join(tmp, "say.js").replace(/\\/g, "/");
  fs.writeFileSync(say, `
const n = Number(process.argv[2]);
let s = "";
for (let i = 1; i <= n; i++) s += "row-" + i + "\\r\\n";
process.stdout.write(s + "PRINTED-" + n + "\\r\\n");
setInterval(() => {}, 1000);
`);
  // A full-screen program that asks for mouse reports and writes down what it gets.
  app = path.join(tmp, "mouseapp.js").replace(/\\/g, "/");
  log = path.join(tmp, "mouse.log");
  fs.writeFileSync(app, `
const fs = require("fs");
const out = (s) => process.stdout.write(s);
process.stdin.setRawMode(true);
process.stdin.resume();
out("\\x1b[?1049h\\x1b[2J\\x1b[1;1HMOUSEAPP\\x1b[?1000h\\x1b[?1006h\\x1b[7;1HREADY");
process.stdin.on("data", (d) => {
  fs.appendFileSync(${JSON.stringify(log)}, d.toString("latin1").replace(/\\x1b/g, "E") + "\\n");
});
`);
  const port = await freePort();
  const cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = false\napi_enabled = true\n`);
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  server = spawn(program, ["--config", cfg], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore" });
  base = `http://127.0.0.1:${port}`;
  const deadline = Date.now() + 60000;
  for (;;) {
    try { if ((await fetch(`${base}/sessions`, { headers: AUTH })).ok) break; } catch (e) { /* not listening yet */ }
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
  for (const s of await sessions()) await fetch(`${base}/sessions/${s.id}`, { method: "DELETE", headers: AUTH });
});

const sessions = async () => (await fetch(`${base}/sessions`, { headers: AUTH })).json();
const serverOrder = async () => (await sessions()).map((s) => s.id);
const pageOrder = (page) => page.locator("#tabs .tab").evaluateAll((tabs) => tabs.map((t) => t.dataset.id));
const tab = (page, id) => page.locator(`#tabs .tab[data-id="${id}"]`);
const allText = (page) => page.evaluate(() => term.scrollbackText() + "\n" + term.screenText());
const offset = (page) => page.evaluate(() => viewOffset);
const lineHeight = (page) => page.evaluate(() => lineH);
const got = () => (fs.existsSync(log) ? fs.readFileSync(log, "utf8") : "");

// One finger, sent to the browser as touches.
async function finger(page) {
  const cdp = await page.context().newCDPSession(page);
  const send = (type, points, timestamp) => cdp.send("Input.dispatchTouchEvent", { type, timestamp, touchPoints: points.map((p) => ({ x: Math.round(p.x), y: Math.round(p.y) })) });
  let at = null;
  return {
    async down(p) { at = { ...p }; await send("touchStart", [at]); },
    // To `p` in `steps` moves, `ms` apart.
    async move(p, steps = 1, ms = 0) {
      const from = { ...at };
      for (let i = 1; i <= steps; i++) {
        at = { x: from.x + (p.x - from.x) * i / steps, y: from.y + (p.y - from.y) * i / steps };
        await send("touchMove", [at]);
        if (ms) await page.waitForTimeout(ms);
      }
    },
    async up() { await send("touchEnd", []); at = null; },
    // From `a` to `b` in 64 ms, and off. The page goes by the times that the
    // events carry: sent as they come, a machine that is busy for 80 ms
    // makes a finger that rested out of it.
    async flick(a, b) {
      const start = Date.now() / 1000 - 0.1;
      await send("touchStart", [a], start);
      for (let i = 1; i <= 8; i++) await send("touchMove", [{ x: a.x + (b.x - a.x) * i / 8, y: a.y + (b.y - a.y) * i / 8 }], start + i * 0.008);
      await send("touchEnd", [], start + 0.072);
    },
  };
}

// A page with one session and `rows` numbered lines printed in it.
async function openWithRows(page, rows) {
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.waitForTimeout(1500); // the shell's line editor is up
  await page.keyboard.type(`node "${say}" ${rows}`);
  await page.keyboard.press("Enter");
  await expect.poll(() => allText(page), { timeout: 60000 }).toContain(`PRINTED-${rows}`);
  await page.waitForTimeout(300);
}
const middle = async (page) => { const box = await page.locator("#term").boundingBox(); return { x: Math.round(box.x + box.width / 2), y: Math.round(box.y + box.height / 2) }; };

test("a finger scrolls the history: it follows the finger, and stays where a resting finger leaves it", async ({ page }) => {
  await openWithRows(page, 300);
  const f = await finger(page), mid = await middle(page), lh = await lineHeight(page);
  expect(await offset(page)).toBe(0);
  // Down by five lines, slowly; the finger rests, then leaves.
  await f.down(mid);
  await f.move({ x: mid.x, y: mid.y + 5 * lh }, 10, 20);
  await expect.poll(() => offset(page)).toBe(5);
  await page.waitForTimeout(250);
  await f.up();
  await page.waitForTimeout(500);
  expect(await offset(page), "no glide after a rest").toBe(5);
  // Up again by three.
  await f.down(mid);
  await f.move({ x: mid.x, y: mid.y - 3 * lh }, 6, 20);
  await page.waitForTimeout(250);
  await f.up();
  await expect.poll(() => offset(page)).toBe(2);
  // A tap, and a move sideways: no scroll.
  await f.down(mid); await f.up();
  await f.down(mid);
  await f.move({ x: mid.x + 120, y: mid.y + 5 }, 6, 10);
  await f.up();
  await page.waitForTimeout(300);
  expect(await offset(page)).toBe(2);
  // Less than 8 px: none either.
  await f.down(mid);
  await f.move({ x: mid.x, y: mid.y + 6 }, 2, 10);
  await f.up();
  expect(await offset(page)).toBe(2);
});

test("let go while moving, the history glides on and comes to rest; a touch stops it", async ({ page }) => {
  await openWithRows(page, 600);
  const f = await finger(page), mid = await middle(page), lh = await lineHeight(page);
  // A flick down: 160 px in a few moves, and off.
  await f.flick({ x: mid.x, y: mid.y - 80 }, { x: mid.x, y: mid.y + 80 });
  const under = Math.ceil(160 / lh);
  await expect.poll(() => offset(page), { timeout: 5000 }).toBeGreaterThan(under + 3);
  // It comes to rest.
  let was = -1;
  await expect.poll(async () => { const now = await offset(page); const same = now === was; was = now; return same; }, { timeout: 8000, intervals: [400] }).toBe(true);
  // Another flick, stopped by a finger put down.
  await f.flick({ x: mid.x, y: mid.y - 80 }, { x: mid.x, y: mid.y + 80 });
  await f.down(mid);
  const held = await offset(page);
  await page.waitForTimeout(600);
  expect(await offset(page), "the glide stopped under the finger").toBe(held);
  await f.up();
});

test("a glide is of the tab it began in: another tab, switched to meanwhile, stays where it is", async ({ page }) => {
  // (PR #234, review.)
  await openWithRows(page, 600);
  const first = (await sessions())[0].id;
  const second = (await (await fetch(`${base}/api/sessions`, { method: "POST", headers: { ...AUTH, "Content-Type": "application/json" }, body: "{}" })).json()).id;
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  // The second tab has a history too.
  await tab(page, second).locator(".tname").click();
  await expect(tab(page, second)).toHaveClass(/active/);
  await page.waitForTimeout(1500);
  await page.keyboard.type(`node "${say}" 300`);
  await page.keyboard.press("Enter");
  await expect.poll(() => allText(page), { timeout: 60000 }).toContain("PRINTED-300");
  // (The first tab is shown at once as it was left, and its screen is replaced
  // when the server's answer has been read. A finger that is down then, or
  // its glide, was of the screen before: the flick waits for the new one.)
  await page.evaluate((id) => { window.leftScreen = screens.get(id).term; }, first);
  await tab(page, first).locator(".tname").click();
  await expect(tab(page, first)).toHaveClass(/active/);
  await expect.poll(() => page.evaluate((id) => screenSession === id && term !== window.leftScreen, first), { timeout: 30000 }).toBe(true);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("PRINTED-600");
  // A flick in the first — and, while it glides, over to the second.
  const f = await finger(page), mid = await middle(page);
  await f.flick({ x: mid.x, y: mid.y - 80 }, { x: mid.x, y: mid.y + 80 });
  expect(await page.evaluate(() => touchGlideFrame !== 0), "it glides").toBe(true);
  await page.evaluate((id) => switchToSession(id), second);
  await expect(tab(page, second)).toHaveClass(/active/);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("PRINTED-300");
  await page.waitForTimeout(700);
  expect(await offset(page), "the second tab is at its end").toBe(0);
});

test("a finger that leaves outside the terminal is gone: the next one scrolls", async ({ page }) => {
  // (PR #234, review.) The row under the finger was drawn again, and the finger left over the header: the terminal is not told.
  await openWithRows(page, 200);
  await page.evaluate(() => {
    const at = { pointerType: "touch", pointerId: 77, isPrimary: true, bubbles: true, clientX: 300, clientY: 300 };
    document.getElementById("term").dispatchEvent(new PointerEvent("pointerdown", at));
    document.body.dispatchEvent(new PointerEvent("pointerup", { ...at, clientY: 5 }));
  });
  expect(await page.evaluate(() => [touchDown.size, touchScroll === null])).toEqual([0, true]);
  const f = await finger(page), mid = await middle(page), lh = await lineHeight(page);
  await f.down(mid);
  await f.move({ x: mid.x, y: mid.y + 4 * lh }, 8, 30);
  await page.waitForTimeout(300);
  await f.up();
  expect(await offset(page)).toBeGreaterThanOrEqual(3);
});

test("while the program takes the mouse, the finger scrolls the program: wheel reports, and no glide", async ({ page }) => {
  try { fs.rmSync(log, { force: true }); } catch (e) { /* not there */ }
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.waitForTimeout(1500);
  await page.keyboard.type(`node "${app}"`);
  await page.keyboard.press("Enter");
  await expect.poll(() => page.evaluate(() => term.screenText()), { timeout: 30000 }).toContain("READY");
  await expect.poll(() => page.evaluate(() => term.mouseModes.size)).toBe(2);
  const f = await finger(page), mid = await middle(page), lh = await lineHeight(page);
  // The finger goes up: the text is to go up — the wheel turned down.
  await f.down(mid);
  await f.move({ x: mid.x, y: mid.y - 4 * lh }, 8, 15);
  await f.up();
  await expect.poll(got, { timeout: 5000 }).toMatch(/E\[<65;\d+;\d+M/);
  await page.waitForTimeout(700);
  const reports = got().match(/E\[<\d+;\d+;\d+[Mm]/g) || [];
  expect(reports.every((r) => /^E\[<65;/.test(r)), "wheel-down reports and nothing else: " + reports.join(" ")).toBe(true);
  expect(reports.length, "no more than the finger moved (no glide)").toBeLessThanOrEqual(5);
  expect(await offset(page)).toBe(0);
  // And down: the wheel turned up.
  fs.rmSync(log, { force: true });
  await f.down(mid);
  await f.move({ x: mid.x, y: mid.y + 3 * lh }, 6, 15);
  await f.up();
  await expect.poll(got, { timeout: 5000 }).toMatch(/E\[<64;\d+;\d+M/);
});

// `count` sessions, made without a page; a page on the first, with a tab for each.
async function openTabs(page, count) {
  const ids = [];
  for (let n = 0; n < count; n++) {
    const res = await fetch(`${base}/api/sessions`, { method: "POST", headers: { ...AUTH, "Content-Type": "application/json" }, body: "{}" });
    ids.push((await res.json()).id);
  }
  await page.goto(`${base}/?token=${TOKEN}&session=${ids[0]}`);
  await expect(page.locator("#tabs .tab")).toHaveCount(count);
  await expect(page.locator("#connection")).toHaveText(/^connected/); // (the header has no dot any more: BT-009 FR-36)
  return ids;
}
// (The middle of the tab's name: in the one-row header — BT-009 FR-36 — the middle of a short tab is its "×", which lifts nothing.)
const centre = async (page, id) => { const box = await tab(page, id).locator(".tname").boundingBox(); return { x: box.x + box.width / 2, y: box.y + box.height / 2 }; };

test("a long press lifts a tab; dragged from there it is dropped where the finger leaves it", async ({ page }) => {
  const ids = await openTabs(page, 4);
  const f = await finger(page);
  await f.down(await centre(page, ids[0]));
  await expect(tab(page, ids[0])).not.toHaveClass(/lifted/);
  await expect(tab(page, ids[0])).toHaveClass(/lifted/, { timeout: 2000 });
  // Behind the third tab.
  const box = await tab(page, ids[2]).boundingBox();
  await f.move({ x: box.x + box.width / 2, y: box.y + box.height - 4 }, 8, 15);
  await expect(page.locator("#tabs")).toHaveClass(/dragging/);
  await expect(tab(page, ids[0])).toHaveClass(/moving/);
  await expect(page.locator("#tabmark")).toBeVisible();
  await f.up();
  const want = [ids[1], ids[2], ids[0], ids[3]];
  await expect.poll(() => pageOrder(page)).toEqual(want);
  await expect.poll(serverOrder).toEqual(want);
  await expect(page.locator("#tabs")).not.toHaveClass(/dragging/);
  await expect(page.locator("#tabs .lifted, #tabs .moving")).toHaveCount(0);
  // The session on show is the one it was: the drop was no tap on a tab.
  expect(await page.evaluate(() => sessionId)).toBe(ids[0]);
  await expect(page.locator("#tabmenu")).toBeHidden();
});

test("a lifted tab that is let go where it is opens its menu; a tap and a swipe are what they were", async ({ page }) => {
  const ids = await openTabs(page, 3);
  const moved = [];
  page.on("request", (req) => { if (/\/sessions\/[^/]+\/move/.test(req.url())) moved.push(req.url()); });
  const f = await finger(page);
  // Held, and let go: the menu of that tab — which is not switched to.
  await f.down(await centre(page, ids[1]));
  await expect(tab(page, ids[1])).toHaveClass(/lifted/, { timeout: 2000 });
  await f.up();
  await expect(page.locator("#tabmenu")).toBeVisible();
  await expect(page.locator("#tabs .lifted")).toHaveCount(0);
  expect(await page.evaluate(() => sessionId)).toBe(ids[0]);
  await page.keyboard.press("Escape");
  await expect(page.locator("#tabmenu")).toBeHidden();
  // A swipe along the list: no tab is lifted, none moves.
  const from = await centre(page, ids[2]);
  await f.down(from);
  await f.move({ x: from.x, y: from.y - 60 }, 6, 10);
  await page.waitForTimeout(700);
  await expect(page.locator("#tabs .lifted, #tabs .moving")).toHaveCount(0);
  await f.up();
  expect(await pageOrder(page)).toEqual(ids);
  expect(moved).toEqual([]);
  await expect(page.locator("#tabmenu")).toBeHidden();
  // A tap: that tab is on show.
  const c = await centre(page, ids[2]);
  await page.touchscreen.tap(c.x, c.y);
  await expect.poll(() => page.evaluate(() => sessionId)).toBe(ids[2]);
});

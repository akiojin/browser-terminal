// Moving a tab by dragging it (Issue #168; BT-009 FR-19, BT-003 FR-59 to
// FR-62), in a real browser against the Rust server (built in rust/:
// `cargo build`; BT_E2E_SERVER names another binary):
//  - a tab dragged along the row is where it was dropped — in the page, in
//    the server's list, after the page is loaded again and after the
//    server was stopped and started again;
//  - the mark of the place shows while it is dragged;
//  - moving a tab touches no session: the page's connection stays, the
//    shell is the one it was;
//  - a press that hardly moves is a click, as before;
//  - Esc gives the drag up; so does the tab being closed under it;
//  - a row too long for the page scrolls under the drag;
//  - another page follows at once;
//  - the keyboard moves the focused tab.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const AUTH = { Authorization: `Bearer ${TOKEN}` };
let server, tmp, base, cfg;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

async function start() {
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  server = spawn(program, ["--config", cfg], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore" });
  const deadline = Date.now() + 60000;
  for (;;) {
    try {
      // (503 until the restore at start has been executed.)
      const res = await fetch(`${base}/sessions`, { headers: AUTH });
      if (res.ok) break;
    } catch (e) { /* not listening yet */ }
    if (Date.now() > deadline) throw new Error("the server did not start");
    await new Promise((r) => setTimeout(r, 200));
  }
}

async function stop() {
  const gone = new Promise((resolve) => server.once("exit", resolve));
  // Killed, not asked to end: what is kept is what the store has by now.
  server.kill("SIGKILL");
  await gone;
  server = null;
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-order-"));
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n`);
  base = `http://127.0.0.1:${port}`;
  await start();
});

test.afterAll(async () => {
  if (server) server.kill();
  await new Promise((r) => setTimeout(r, 300));
  try { fs.rmSync(tmp, { recursive: true, force: true }); } catch (e) { /* a shell may still hold it */ }
});

test.afterEach(async () => {
  for (const s of await sessions()) {
    await fetch(`${base}/sessions/${s.id}`, { method: "DELETE", headers: AUTH });
  }
});

const sessions = async () => (await fetch(`${base}/sessions`, { headers: AUTH })).json();
const serverOrder = async () => (await sessions()).map((s) => s.id);
const pageOrder = (page) => page.locator("#tabs .tab").evaluateAll((tabs) => tabs.map((t) => t.dataset.id));
const tab = (page, id) => page.locator(`#tabs .tab[data-id="${id}"]`);

// `count` sessions, made without a page; their ids in the order of the tabs.
async function make(count) {
  const ids = [];
  for (let n = 0; n < count; n++) {
    const res = await fetch(`${base}/api/sessions`, { method: "POST", headers: { ...AUTH, "Content-Type": "application/json" }, body: "{}" });
    expect(res.ok).toBe(true);
    ids.push((await res.json()).id);
  }
  expect(await serverOrder()).toEqual(ids);
  return ids;
}

// A page on the session `id`, connected, with a tab for each of `count`.
async function open(page, id, count) {
  await page.goto(`${base}/?token=${TOKEN}&session=${id}`);
  await expect(page.locator("#tabs .tab")).toHaveCount(count);
  await expect(page.locator("#connection")).toHaveText(/^connected/);
}

// Where to put the pointer to drop in front of the tab `id` (just below
// its upper edge), or behind it (`after`: just above its lower edge).
async function spot(page, id, after) {
  const box = await tab(page, id).boundingBox();
  return { x: box.x + box.width / 2, y: after ? box.y + box.height - 4 : box.y + 4 };
}

// Press on the middle of the tab `id` and move to `to`, without letting go.
async function dragTo(page, id, to) {
  const box = await tab(page, id).boundingBox();
  const from = { x: box.x + box.width / 2, y: box.y + box.height / 2 };
  await page.mouse.move(from.x, from.y);
  await page.mouse.down();
  await page.mouse.move(from.x, from.y + (to.y > from.y ? 10 : -10), { steps: 2 });
  await page.mouse.move(to.x, to.y, { steps: 8 });
}

// The requests the page made to move a tab.
function moves(page) {
  const seen = [];
  page.on("request", (req) => { if (/\/sessions\/[^/]+\/move/.test(req.url())) seen.push(req.url()); });
  return seen;
}

test("a tab dragged along the row stays where it was dropped: in the page, on the server, after a reload and after a restart", async ({ page }) => {
  test.setTimeout(120000);
  const [a, b, c] = await make(3);
  await open(page, a, 3);
  // What the shell of the first session holds now is still there in the end.
  await page.locator("#termwrap").click();
  await page.keyboard.type("echo same-shell-marker");
  await page.keyboard.press("Enter");
  await expect.poll(async () => (await page.locator("#term").innerText()).split("same-shell-marker").length - 1, { timeout: 30000 }).toBeGreaterThanOrEqual(2);
  let sockets = 0;
  page.on("websocket", () => { sockets++; });

  // The third tab to the front. While it is dragged the mark of the
  // place shows, in front of the first tab; nothing has moved yet.
  await dragTo(page, c, await spot(page, a, false));
  const mark = page.locator("#tabmark");
  await expect(mark).toBeVisible();
  await expect(tab(page, c)).toHaveClass(/moving/);
  const [markBox, firstBox] = [await mark.boundingBox(), await tab(page, a).boundingBox()];
  expect(Math.abs(markBox.y + markBox.height / 2 - firstBox.y), "the mark is at the upper edge of the first tab").toBeLessThanOrEqual(4);
  expect(await pageOrder(page)).toEqual([a, b, c]);
  await page.screenshot({ path: test.info().outputPath("dragging.png") });
  await page.mouse.up();

  await expect.poll(() => pageOrder(page)).toEqual([c, a, b]);
  await expect.poll(serverOrder).toEqual([c, a, b]);
  await expect(mark).toBeHidden();
  await expect(tab(page, c)).not.toHaveClass(/moving/);
  // The drag chose no tab and opened no rename: the page shows the
  // session it showed, over the connection it had.
  await expect(tab(page, a)).toHaveClass(/active/);
  await expect(page.locator("#renameinput")).toBeHidden();
  await expect(page.locator("#connection")).toHaveText(/^connected/);
  expect(sockets, "connections opened by the move").toBe(0);
  expect(await page.locator("#term").innerText()).toContain("same-shell-marker");
  expect((await sessions()).every((s) => s.alive)).toBe(true);

  // A tab in the middle to the end.
  await dragTo(page, a, await spot(page, b, true));
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([c, b, a]);
  await expect.poll(() => pageOrder(page)).toEqual([c, b, a]);

  // Loaded again: as it was left.
  // (The page takes the token out of its address: it is opened anew.)
  await open(page, a, 3);
  expect(await pageOrder(page)).toEqual([c, b, a]);

  // The server is stopped (not asked to: killed, once the store has the
  // order — it is written behind the answer) and started again.
  await expect.poll(() => {
    try { return JSON.parse(fs.readFileSync(path.join(tmp, "sessions.index.json"), "utf8")).sessions.map((s) => s.id); } catch (e) { return null; }
  }, { timeout: 30000 }).toEqual([c, b, a]);
  await stop();
  await start();
  expect(await serverOrder()).toEqual([c, b, a]);
  await open(page, a, 3);
  expect(await pageOrder(page)).toEqual([c, b, a]);
  await page.screenshot({ path: test.info().outputPath("after-restart.png") });
});

test("a press that hardly moves is a click, and a drag is not one", async ({ page }) => {
  const [a, b, c] = await make(3);
  await open(page, a, 3);
  const asked = moves(page);

  // Three pixels: a click. The tab is chosen, and nothing is moved.
  const box = await tab(page, b).boundingBox();
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width / 2 + 3, box.y + box.height / 2 + 1);
  await expect(page.locator("#tabmark")).toBeHidden();
  await page.mouse.up();
  await expect(tab(page, b)).toHaveClass(/active/);
  expect(await pageOrder(page)).toEqual([a, b, c]);

  // A drag of a tab that is not the chosen one, dropped where it was:
  // it is not chosen by that, and nothing is asked of the server.
  await dragTo(page, c, await spot(page, c, true));
  await expect(page.locator("#tabmark")).toBeVisible();
  await page.mouse.up();
  await expect(page.locator("#tabmark")).toBeHidden();
  await expect(tab(page, b)).toHaveClass(/active/);
  // A drag of the chosen tab does not open its name.
  await dragTo(page, b, await spot(page, a, false));
  await page.mouse.up();
  await expect.poll(() => pageOrder(page)).toEqual([b, a, c]);
  await expect(page.locator("#renameinput")).toBeHidden();
  await expect(tab(page, b)).toHaveClass(/active/);
  expect(asked.length, "requests to move").toBe(1);
  // The × still closes, and a click on the chosen tab still opens its name.
  await tab(page, b).dblclick();
  await expect(page.locator("#renameinput")).toBeVisible();
  await page.keyboard.press("Escape");
  await tab(page, c).locator(".tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  expect(await pageOrder(page)).toEqual([b, a]);
});

test("Esc gives a drag up: nothing moves, and letting go afterwards does nothing", async ({ page }) => {
  const [a, b, c] = await make(3);
  await open(page, a, 3);
  const asked = moves(page);
  await dragTo(page, c, await spot(page, a, false));
  await expect(page.locator("#tabmark")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.locator("#tabmark")).toBeHidden();
  await expect(tab(page, c)).not.toHaveClass(/moving/);
  // Let go over another tab: it is not chosen (the press began a drag).
  const over = await spot(page, b, false);
  await page.mouse.move(over.x + 10, over.y);
  await page.mouse.up();
  await page.waitForTimeout(300);
  expect(await pageOrder(page)).toEqual([a, b, c]);
  expect(await serverOrder()).toEqual([a, b, c]);
  await expect(tab(page, a)).toHaveClass(/active/);
  expect(asked).toEqual([]);
  // The Esc went to the drag, not to the shell; the next drag works.
  await dragTo(page, c, await spot(page, a, false));
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([c, a, b]);
});

test("a tab closed while it is dragged ends the drag; one closed elsewhere does not get in its way", async ({ page }) => {
  const [a, b, c, d] = await make(4);
  await open(page, a, 4);
  const asked = moves(page);
  const failed = [];
  page.on("pageerror", (e) => failed.push(String(e)));

  // The dragged tab's session is closed by somebody else.
  await dragTo(page, d, await spot(page, a, false));
  await expect(page.locator("#tabmark")).toBeVisible();
  expect((await fetch(`${base}/sessions/${d}/close`, { method: "POST", headers: AUTH })).ok).toBe(true);
  await expect(page.locator("#tabs .tab")).toHaveCount(3, { timeout: 10000 });
  await expect(page.locator("#tabmark")).toBeHidden();
  await page.mouse.up();
  await page.waitForTimeout(300);
  expect(await pageOrder(page)).toEqual([a, b, c]);
  expect(asked).toEqual([]);
  await expect(tab(page, a)).toHaveClass(/active/);

  // Another tab is closed during a drag — the one the pointer is over.
  // The drag goes on, and the drop is among the tabs that are left.
  await dragTo(page, c, await spot(page, b, false));
  expect((await fetch(`${base}/sessions/${b}/close`, { method: "POST", headers: AUTH })).ok).toBe(true);
  await expect(page.locator("#tabs .tab")).toHaveCount(2, { timeout: 10000 });
  await expect(page.locator("#tabmark")).toBeVisible();
  await expect(tab(page, c)).toHaveClass(/moving/);
  const front = await spot(page, a, false);
  await page.mouse.move(front.x, front.y, { steps: 3 });
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([c, a]);
  await expect.poll(() => pageOrder(page)).toEqual([c, a]);
  expect(failed).toEqual([]);
});

test("a move the server refuses is not shown as done", async ({ page }) => {
  const [a, b, c] = await make(3);
  await open(page, a, 3);
  // The place is gone by the time the server is asked (409).
  await page.route("**/sessions/*/move*", (route) => route.fulfill({ status: 409, contentType: "application/json", body: '{"error":"the tab to move in front of is not there"}' }));
  await dragTo(page, c, await spot(page, a, false));
  await page.mouse.up();
  await expect.poll(() => pageOrder(page)).toEqual([a, b, c]);
  expect(await serverOrder()).toEqual([a, b, c]);
  await page.unroute("**/sessions/*/move*");
  // The server cannot be asked at all: said, and the tabs are as they are.
  await page.route("**/sessions/*/move*", (route) => route.abort());
  await dragTo(page, c, await spot(page, a, false));
  await page.mouse.up();
  await expect(page.locator("#errtext")).toContainText("Could not move the tab");
  await expect.poll(() => pageOrder(page)).toEqual([a, b, c]);
  // …and so they are when the list cannot be asked for either.
  await page.unroute("**/sessions/*/move*");
  await page.route("**/sessions**", (route) => route.abort());
  await dragTo(page, c, await spot(page, a, false));
  await page.mouse.up();
  await expect.poll(() => pageOrder(page)).toEqual([a, b, c]);
  await page.waitForTimeout(300);
  expect(await pageOrder(page)).toEqual([a, b, c]);
  await page.unroute("**/sessions**");
});

test("on a server that moves no tabs, a drag is tried once and the tabs are not dragged after it", async ({ page }) => {
  // (A server from before BT-003 FR-60: it has no such route, and says 404 —
  // and it has no groups either.)
  const [a, b, c] = await make(3);
  await page.route("**/groups*", (route) => route.fulfill({ status: 404, body: "" }));
  await open(page, a, 3);
  const asked = moves(page);
  await page.route("**/sessions/*/move*", (route) => route.fulfill({ status: 404, body: "" }));
  await dragTo(page, c, await spot(page, a, false));
  await page.mouse.up();
  await expect.poll(() => pageOrder(page)).toEqual([a, b, c]);
  await expect.poll(() => asked.length).toBe(1);
  await page.waitForTimeout(500);
  // From here on a press on a tab is a click and nothing else.
  await dragTo(page, c, await spot(page, a, false));
  await expect(page.locator("#tabmark")).toBeHidden();
  await page.mouse.up();
  expect(asked.length).toBe(1);
  expect(await pageOrder(page)).toEqual([a, b, c]);
  await expect(page.locator("#errtext")).toHaveText("");
});

test("a list too long for the page scrolls under the drag", async ({ page }) => {
  test.setTimeout(120000);
  await page.setViewportSize({ width: 900, height: 280 });
  const ids = await make(12);
  await open(page, ids[0], 12);
  const strip = page.locator("#tabs");
  const scroll = () => strip.evaluate((el) => ({ left: el.scrollTop, max: el.scrollHeight - el.clientHeight }));
  expect((await scroll()).max, "the tabs do not fit").toBeGreaterThan(100);
  expect((await scroll()).left).toBe(0);

  // The first tab, held at the lower end of the list: the list scrolls to
  // its end, and the tab is dropped behind the last one.
  const stripBox = await strip.boundingBox();
  await dragTo(page, ids[0], { x: stripBox.x + stripBox.width / 2, y: stripBox.y + stripBox.height - 6 });
  await expect.poll(async () => { const s = await scroll(); return s.max - s.left; }, { timeout: 15000 }).toBeLessThanOrEqual(1);
  await expect(page.locator("#tabmark")).toBeVisible();
  await page.mouse.up();
  const moved = [...ids.slice(1), ids[0]];
  await expect.poll(serverOrder).toEqual(moved);
  await expect.poll(() => pageOrder(page)).toEqual(moved);

  // And back: the last tab, held at the upper end.
  await tab(page, ids[0]).scrollIntoViewIfNeeded();
  await dragTo(page, ids[0], { x: stripBox.x + stripBox.width / 2, y: stripBox.y + 6 });
  await expect.poll(async () => (await scroll()).left, { timeout: 15000 }).toBeLessThanOrEqual(1);
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual(ids);
  await expect.poll(() => pageOrder(page)).toEqual(ids);
});

test("another page follows a move at once", async ({ page, context }) => {
  const [a, b, c] = await make(3);
  await open(page, a, 3);
  const other = await context.newPage();
  await open(other, b, 3);
  await dragTo(page, c, await spot(page, a, false));
  await page.mouse.up();
  // (The list is asked for every 5 s; the other page does not wait for that.)
  await expect.poll(() => pageOrder(other), { timeout: 2500 }).toEqual([c, a, b]);
  await expect(tab(other, b)).toHaveClass(/active/);
  await expect(other.locator("#connection")).toHaveText(/^connected/);
});

test("the keyboard moves the focused tab", async ({ page }) => {
  const [a, b, c] = await make(3);
  await open(page, a, 3);
  await tab(page, a).focus();
  await page.keyboard.press("Control+Shift+ArrowDown");
  await expect.poll(serverOrder).toEqual([b, a, c]);
  await expect.poll(() => pageOrder(page)).toEqual([b, a, c]);
  // The focus went with the tab: again, to the end; further does nothing.
  await expect(tab(page, a)).toBeFocused();
  await page.keyboard.press("Control+Shift+ArrowRight");
  await expect.poll(serverOrder).toEqual([b, c, a]);
  await expect(tab(page, a)).toBeFocused();
  await page.keyboard.press("Control+Shift+ArrowRight");
  await page.keyboard.press("Control+Shift+ArrowLeft");
  await expect.poll(serverOrder).toEqual([b, a, c]);
  await expect(tab(page, a)).toBeFocused();
  // The arrows alone still only move the focus.
  await page.keyboard.press("ArrowUp");
  await expect(tab(page, b)).toBeFocused();
  expect(await serverOrder()).toEqual([b, a, c]);
});

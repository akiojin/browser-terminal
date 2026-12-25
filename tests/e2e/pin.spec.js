// Pinned tabs, and a tab's own colour (Issue #197; BT-009 FR-44, BT-003
// FR-77 to FR-79), in a real browser against the Rust server (built in
// rust/: `cargo build`; BT_E2E_SERVER names another binary):
//  - a tab is pinned from its menu: it stands first, shows the pin and no ×;
//    it is given a colour of its own — and both are still so after the page
//    is loaded again and after the server was stopped and started;
//  - a pinned tab leaves its group; its colour comes before its group's;
//  - a drag keeps the pinned tabs first; another page follows at once;
//  - a pinned tab is closed from its menu; no session is touched by any of it;
//  - a server that tells of no pins is offered none.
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
      const res = await fetch(`${base}/sessions`, { headers: AUTH });
      if (res.ok) break;
    } catch (e) { /* not listening yet */ }
    if (Date.now() > deadline) throw new Error("the server did not start");
    await new Promise((r) => setTimeout(r, 200));
  }
}

async function stop() {
  const gone = new Promise((resolve) => server.once("exit", resolve));
  // Killed, not asked to end: what is kept is what the store has by now
  // (it is written behind the answer: `written`).
  server.kill("SIGKILL");
  await gone;
  server = null;
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-pin-"));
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
  for (const g of await groups()) {
    if (g.id !== "default") await api("DELETE", `/groups/${g.id}`);
  }
  expect((await groups()).map((g) => [g.id, g.sessions]), "the default group is all that is left").toEqual([["default", []]]);
});

const api = (method, url, body) => fetch(`${base}${url}`, { method, headers: { ...AUTH, "Content-Type": "application/json" }, body: body === undefined ? undefined : JSON.stringify(body) });
const sessions = async () => (await fetch(`${base}/sessions`, { headers: AUTH })).json();
const groups = async () => (await fetch(`${base}/groups`, { headers: AUTH })).json();
const serverOrder = async () => (await sessions()).map((s) => s.id);
// The groups as [name, colour, folded, tabs].
const serverGroups = async () => (await groups()).map((g) => [g.name, g.color, g.collapsed, g.sessions]);
const pageOrder = (page) => page.locator("#tabs .tab").evaluateAll((tabs) => tabs.map((t) => t.dataset.id));
// The row as the page shows it: the labels ("[name]") and the tabs (their
// ids; "id*" in a group).
const pageRow = (page) => page.locator("#tabs > .tab, #tabs > .tgroup").evaluateAll((els) =>
  els.map((el) => (el.classList.contains("tgroup") ? `[${el.querySelector(".tgname") ? el.querySelector(".tgname").textContent : ""}]` : el.dataset.id + (el.classList.contains("grouped") ? "*" : ""))));
const tab = (page, id) => page.locator(`#tabs .tab[data-id="${id}"]`);
const chip = (page, id) => page.locator(`#tabs .tgroup[data-group="${id}"]`);
const menu = (page, item) => page.locator(`#tabmenu [data-item="${item}"]`);

async function make(count) {
  const ids = [];
  for (let n = 0; n < count; n++) {
    const res = await api("POST", "/api/sessions", {});
    expect(res.ok).toBe(true);
    ids.push((await res.json()).id);
  }
  expect(await serverOrder()).toEqual(ids);
  return ids;
}

// A group of the tabs `ids`, made without a page: its id.
async function group(ids, name) {
  const res = await api("POST", "/groups", { sessions: ids, name: name || "" });
  expect(res.ok).toBe(true);
  return (await res.json()).id;
}

async function open(page, id, count) {
  await page.goto(`${base}/?token=${TOKEN}&session=${id}`);
  await expect(page.locator("#tabs .tab")).toHaveCount(count);
  await expect(page.locator("#connection")).toHaveText(/^connected/); // (the header has no dot any more: BT-009 FR-36)
}

// Press on the middle of `from` (a locator) and move to `to`, without letting go.
async function drag(page, from, to) {
  const box = await from.boundingBox();
  const at = { x: box.x + box.width / 2, y: box.y + box.height / 2 };
  await page.mouse.move(at.x, at.y);
  await page.mouse.down();
  await page.mouse.move(at.x, at.y + (to.y > at.y ? 10 : -10), { steps: 2 });
  await page.mouse.move(to.x, to.y, { steps: 8 });
}
// A point of the element `el`: `part` of the way down it (0: its upper edge).
async function down(el, part) {
  // (The row is built again when its list changes: the element of a
  // moment ago may be gone, and the one in its place is asked.)
  let box = null;
  await expect.poll(async () => { box = await el.boundingBox(); return box !== null; }).toBe(true);
  return { x: box.x + box.width / 2, y: box.y + box.height * part };
}


const marks = async () => (await sessions()).map((s) => [s.id, s.pinned, s.color]);
// The same as the index of the store has them, on disk; null while it is being replaced.
function written() {
  try { return JSON.parse(fs.readFileSync(path.join(tmp, "sessions.index.json"), "utf8")).sessions.map((s) => [s.id, !!s.pinned, s.color || null]); } catch (e) { return null; }
}
const colorOf = (page, id) => tab(page, id).evaluate((el) => [el.classList.contains("tinted"), el.dataset.color || null, el.style.getPropertyValue("--gcolor")]);

test("a tab is pinned and coloured from its menu; both are kept over a reload and a restart; it is closed from its menu", async ({ page }) => {
  test.setTimeout(150000);
  const [a, b, c] = await make(3);
  await open(page, a, 3);
  const shells = (await sessions()).map((s) => [s.id, s.created_at, s.alive]);
  let sockets = 0;
  page.on("websocket", () => { sockets++; });

  // Pinned: first in the row, with the pin, without the ×.
  await tab(page, c).click({ button: "right" });
  await expect(menu(page, "pin")).toHaveText("Pin tab");
  await expect(menu(page, "close")).toHaveCount(0);
  await menu(page, "pin").click();
  await expect.poll(() => pageOrder(page)).toEqual([c, a, b]);
  expect(await marks()).toEqual([[c, true, null], [a, false, null], [b, false, null]]);
  await expect(tab(page, c)).toHaveClass(/pinned/);
  await expect(tab(page, c).locator(".tpin")).toBeVisible();
  await expect(tab(page, c).locator(".tclose")).toBeHidden();
  await expect(tab(page, a).locator(".tclose")).toBeVisible();
  await expect(tab(page, c)).toHaveAttribute("title", / — pinned$/);

  // A colour of its own, from the same menu.
  await tab(page, c).click({ button: "right" });
  await expect(page.locator('#tabmenu .tmcolors [data-color="none"]')).toHaveAttribute("aria-checked", "true");
  await page.locator('#tabmenu .tmcolors [data-color="red"]').click();
  await expect.poll(() => colorOf(page, c)).toEqual([true, "red", "#f28b82"]);
  await tab(page, b).click({ button: "right" });
  await page.locator('#tabmenu .tmcolors [data-color="green"]').click();
  await expect.poll(() => marks()).toEqual([[c, true, "red"], [a, false, null], [b, false, "green"]]);
  await page.screenshot({ path: test.info().outputPath("pinned.png") });
  // No session was touched: the shells of the start, and no new connection.
  expect(sockets).toBe(0);
  expect((await sessions()).map((s) => [s.id, s.created_at, s.alive]).sort()).toEqual(shells.slice().sort());

  // Loaded again; the server stopped and started: as it was.
  await open(page, a, 3);
  expect(await pageOrder(page)).toEqual([c, a, b]);
  await expect(tab(page, c)).toHaveClass(/pinned/);
  expect(await colorOf(page, b)).toEqual([true, "green", "#81c995"]);
  await expect.poll(written, { timeout: 30000 }).toEqual([[c, true, "red"], [a, false, null], [b, false, "green"]]);
  await stop();
  await start();
  await expect.poll(() => marks(), { timeout: 30000 }).toEqual([[c, true, "red"], [a, false, null], [b, false, "green"]]);
  await open(page, a, 3);
  expect(await pageOrder(page)).toEqual([c, a, b]);
  await expect(tab(page, c).locator(".tpin")).toBeVisible();
  expect(await colorOf(page, c)).toEqual([true, "red", "#f28b82"]);

  // No colour again; unpinned: the first of the tabs that are not pinned.
  await tab(page, b).click({ button: "right" });
  await expect(page.locator('#tabmenu .tmcolors [data-color="green"]')).toHaveAttribute("aria-checked", "true");
  await page.locator('#tabmenu .tmcolors [data-color="none"]').click();
  await expect.poll(() => colorOf(page, b)).toEqual([false, null, ""]);
  await tab(page, b).click({ button: "right" });
  await menu(page, "pin").click();
  await expect.poll(() => pageOrder(page)).toEqual([c, b, a]);
  await tab(page, c).click({ button: "right" });
  await expect(menu(page, "pin")).toHaveText("Unpin tab");
  await menu(page, "pin").click();
  await expect.poll(() => marks()).toEqual([[b, true, null], [c, false, "red"], [a, false, null]]);
  await expect(tab(page, c).locator(".tclose")).toBeVisible();

  // A pinned tab is closed from its menu.
  await tab(page, b).click({ button: "right" });
  await expect(menu(page, "close")).toHaveText("Close tab");
  await menu(page, "close").click();
  await expect.poll(() => pageOrder(page)).toEqual([c, a]);
  expect((await sessions()).map((s) => [s.id, s.alive])).toEqual([[c, true], [a, true]]);
});

test("a pinned tab stays in its group, first in it, and shows its own colour; drags keep the pinned first; another page follows", async ({ page, context }) => {
  test.setTimeout(120000);
  const [a, b, c, d] = await make(4);
  const g = await group([b, c], "work");
  expect((await api("PATCH", "/groups/" + g, { color: "blue" })).ok).toBe(true);
  // Its own colour before its group's.
  expect((await api("PATCH", "/sessions/" + c, { color: "pink" })).ok).toBe(true);
  await open(page, a, 4);
  const other = await context.newPage();
  await open(other, d, 4);
  expect(await pageRow(page)).toEqual(["[General]", a + "*", d + "*", "[work]", b + "*", c + "*"]);
  expect(await colorOf(page, c)).toEqual([true, "pink", "#ff8bcb"]);
  expect(await tab(page, b).evaluate((el) => [el.classList.contains("tinted"), el.style.getPropertyValue("--gcolor")])).toEqual([false, "#8ab4f8"]);

  // Pinned from the menu: the first of its group, and still in it; the other page shows it too.
  await tab(page, c).click({ button: "right" });
  await menu(page, "pin").click();
  await expect.poll(() => pageRow(page)).toEqual(["[General]", a + "*", d + "*", "[work]", c + "*", b + "*"]);
  await expect.poll(() => pageRow(other)).toEqual(["[General]", a + "*", d + "*", "[work]", c + "*", b + "*"]);
  await expect(tab(other, c)).toHaveClass(/pinned/);
  expect(await serverGroups()).toEqual([["General", "grey", false, [a, d]], ["work", "blue", false, [c, b]]]);
  await tab(page, d).click({ button: "right" });
  await menu(page, "pin").click();
  await expect.poll(() => pageOrder(page)).toEqual([d, a, c, b]);

  // A pinned tab dragged to the end of its group: no further than the last of the pinned.
  await drag(page, tab(page, d), await down(tab(page, a), 0.9));
  await page.mouse.up();
  await page.waitForTimeout(300);
  expect(await serverOrder()).toEqual([d, a, c, b]);
  // A tab that is not pinned dragged to the front of its group: behind them.
  await drag(page, tab(page, a), await down(tab(page, d), 0.1));
  await page.mouse.up();
  await page.waitForTimeout(300);
  expect(await serverOrder()).toEqual([d, a, c, b]);
  expect((await marks()).map((m) => m[1])).toEqual([true, false, true, false]);
  // Dragged into another group it is pinned still: behind the pinned of that group.
  await drag(page, tab(page, d), await down(tab(page, b), 0.9));
  await page.mouse.up();
  await expect.poll(serverGroups).toEqual([["General", "grey", false, [a]], ["work", "blue", false, [c, d, b]]]);
  await expect.poll(() => pageOrder(other)).toEqual([a, c, d, b]);
  // Among themselves the pinned are moved.
  await drag(page, tab(page, d), await down(tab(page, c), 0.1));
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([a, d, c, b]);
  // Moved to a group from its menu: pinned there too.
  await tab(page, d).click({ button: "right" });
  await menu(page, "into:default").click();
  await expect.poll(() => marks()).toEqual([[d, true, null], [a, false, null], [c, true, "pink"], [b, false, null]]);
  expect(await serverGroups()).toEqual([["General", "grey", false, [d, a]], ["work", "blue", false, [c, b]]]);
  await expect(tab(page, d)).toHaveClass(/pinned/);
  await other.close();
});

test("a server that tells of no pins is offered none", async ({ page }) => {
  const [a, b] = await make(2);
  // (The list as a server before this one gives it: without the two fields.)
  await page.route("**/sessions?*", async (route) => {
    if (route.request().method() !== "GET") return route.continue();
    const res = await route.fetch();
    const list = await res.json();
    await route.fulfill({ response: res, json: Array.isArray(list) ? list.map(({ pinned, color, ...s }) => s) : list });
  });
  await open(page, a, 2);
  await tab(page, b).click({ button: "right" });
  await expect(menu(page, "new")).toBeVisible();
  await expect(menu(page, "pin")).toHaveCount(0);
  await expect(page.locator("#tabmenu .tmcolors")).toHaveCount(0);
});

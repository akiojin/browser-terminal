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
  // Killed, not asked to end: what is kept was saved when it was changed.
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
  expect(await groups(), "a group does not outlive its tabs").toEqual([]);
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
  await page.mouse.move(at.x + (to.x > at.x ? 10 : -10), at.y, { steps: 2 });
  await page.mouse.move(to.x, to.y, { steps: 8 });
}
// A point of the element `el`: `part` of the way along it (0: its front edge).
async function along(el, part) {
  // (The row is built again when its list changes: the element of a
  // moment ago may be gone, and the one in its place is asked.)
  let box = null;
  await expect.poll(async () => { box = await el.boundingBox(); return box !== null; }).toBe(true);
  return { x: box.x + box.width * part, y: box.y + box.height / 2 };
}


const marks = async () => (await sessions()).map((s) => [s.id, s.pinned, s.color]);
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

test("a pinned tab leaves its group and shows its own colour; drags keep the pinned first; another page follows", async ({ page, context }) => {
  test.setTimeout(120000);
  const [a, b, c, d] = await make(4);
  const g = await group([b, c], "work");
  expect((await api("PATCH", "/groups/" + g, { color: "blue" })).ok).toBe(true);
  // Its own colour before its group's.
  expect((await api("PATCH", "/sessions/" + c, { color: "pink" })).ok).toBe(true);
  await open(page, a, 4);
  const other = await context.newPage();
  await open(other, d, 4);
  expect(await colorOf(page, c)).toEqual([true, "pink", "#ff8bcb"]);
  expect(await tab(page, b).evaluate((el) => [el.classList.contains("tinted"), el.style.getPropertyValue("--gcolor")])).toEqual([false, "#8ab4f8"]);

  // Pinned from the menu: out of the group, in front; the other page shows it too.
  await tab(page, c).click({ button: "right" });
  await menu(page, "pin").click();
  await expect.poll(() => pageRow(page)).toEqual([c, a, "[work]", b + "*", d]);
  await expect.poll(() => pageRow(other)).toEqual([c, a, "[work]", b + "*", d]);
  await expect(tab(other, c)).toHaveClass(/pinned/);
  expect(await serverGroups()).toEqual([["work", "blue", false, [b]]]);
  await tab(page, a).click({ button: "right" });
  await menu(page, "pin").click();
  await expect.poll(() => pageOrder(page)).toEqual([c, a, b, d]);

  // A pinned tab dragged to the end: no further than the last of the pinned.
  const end = await along(tab(page, d), 0.9);
  await drag(page, tab(page, c), { x: end.x + 20, y: end.y });
  await page.mouse.up();
  await expect.poll(() => serverOrder()).toEqual([a, c, b, d]);
  await expect.poll(() => pageOrder(page)).toEqual([a, c, b, d]);
  expect((await marks()).map((m) => m[1])).toEqual([true, true, false, false]);
  expect(await serverGroups()).toEqual([["work", "blue", false, [b]]]);
  // A tab that is not pinned dragged to the front: behind them.
  await drag(page, tab(page, d), await along(tab(page, a), 0.1));
  await page.mouse.up();
  await expect.poll(() => serverOrder()).toEqual([a, c, d, b]);
  await expect.poll(() => pageOrder(other)).toEqual([a, c, d, b]);
  // Among themselves the pinned are moved.
  await drag(page, tab(page, c), await along(tab(page, a), 0.1));
  await page.mouse.up();
  await expect.poll(() => serverOrder()).toEqual([c, a, d, b]);
  // Put into a group from its menu: pinned no more.
  await tab(page, a).click({ button: "right" });
  await menu(page, "into:" + g).click();
  await expect.poll(() => marks()).toEqual([[c, true, "pink"], [d, false, null], [b, false, null], [a, false, null]]);
  expect(await serverGroups()).toEqual([["work", "blue", false, [b, a]]]);
  await expect(tab(page, a)).not.toHaveClass(/pinned/);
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

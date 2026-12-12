// Groups of tabs (Issue #169; BT-009 FR-20, BT-003 FR-63 to FR-67), in a
// real browser against the Rust server (built in rust/: `cargo build`;
// BT_E2E_SERVER names another binary):
//  - a tab is put into a new group from its menu, the group is named, other
//    tabs are added from the menu and by dragging, and dragged out again;
//  - the group is folded, coloured — and all of it is still so after the
//    page is loaded again and after the server was stopped and started;
//  - taking the group apart closes no tab; no session is touched by any of it;
//  - a group is dragged whole by its label, and never into another group;
//  - Esc gives a drag up; a group taken apart under a drag, a change the
//    server cannot be asked for, and the last tab of a group being closed
//    leave the row as the server has it;
//  - another page follows at once; the keyboard does all of it;
//  - a server without groups shows none and offers none.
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
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-groups-"));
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
  await expect(page.locator("#connection")).toHaveText(/^connected/);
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

test("a group is made, named, filled, folded and coloured; it is kept over a reload and a restart; taking it apart closes no tab", async ({ page }) => {
  test.setTimeout(150000);
  const [a, b, c, d] = await make(4);
  await open(page, a, 4);
  const shells = (await sessions()).map((s) => [s.id, s.created_at, s.alive]);
  let sockets = 0;
  page.on("websocket", () => { sockets++; });

  // A tab into a new group, from its menu; the name is asked for at once.
  await tab(page, b).click({ button: "right" });
  await expect(page.locator("#tabmenu")).toBeVisible();
  await menu(page, "new").click();
  const input = page.locator("#tabs .tginput");
  await expect(input).toBeFocused();
  await page.keyboard.type("build");
  await page.keyboard.press("Enter");
  await expect.poll(serverGroups).toEqual([["build", "blue", false, [b]]]);
  const g = (await groups())[0].id;
  await expect(chip(page, g)).toHaveText("build");
  expect(await pageRow(page)).toEqual([a, "[build]", b + "*", c, d]);
  // (The page is still on its session: grouping chose no tab.)
  await expect(tab(page, a)).toHaveClass(/active/);

  // Another tab into it, from that tab's menu.
  await tab(page, c).click({ button: "right" });
  await menu(page, "into:" + g).click();
  await expect.poll(serverGroups).toEqual([["build", "blue", false, [b, c]]]);
  await expect.poll(() => pageRow(page)).toEqual([a, "[build]", b + "*", c + "*", d]);

  // A third by dragging it between the two: the mark shows in the
  // group's colour, and the drop puts it into the group.
  await drag(page, tab(page, d), await along(tab(page, c), 0.1));
  await expect(page.locator("#tabmark")).toBeVisible();
  const markColor = await page.locator("#tabmark").evaluate((el) => getComputedStyle(el).backgroundColor);
  const chipColor = await chip(page, g).evaluate((el) => getComputedStyle(el).backgroundColor);
  expect(markColor).toBe(chipColor);
  await page.screenshot({ path: test.info().outputPath("into-group.png") });
  await page.mouse.up();
  await expect.poll(serverGroups).toEqual([["build", "blue", false, [b, d, c]]]);
  expect(await serverOrder()).toEqual([a, b, d, c]);
  await expect.poll(() => pageRow(page)).toEqual([a, "[build]", b + "*", d + "*", c + "*"]);

  // …and out again: dropped past the group's last tab it is in no group.
  const end = await along(tab(page, c), 1);
  await drag(page, tab(page, d), { x: end.x + 30, y: end.y });
  await page.mouse.up();
  await expect.poll(serverGroups).toEqual([["build", "blue", false, [b, c]]]);
  await expect.poll(() => pageRow(page)).toEqual([a, "[build]", b + "*", c + "*", d]);
  // Dropped on the group's last tab (its back half), it is in the group.
  await drag(page, tab(page, d), await along(tab(page, c), 0.9));
  await page.mouse.up();
  await expect.poll(serverGroups).toEqual([["build", "blue", false, [b, c, d]]]);
  await drag(page, tab(page, d), { x: (await along(tab(page, d), 1)).x + 40, y: end.y });
  await page.mouse.up();
  await expect.poll(serverGroups, "a tab dropped where it stands, past its group, leaves the group").toEqual([["build", "blue", false, [b, c]]]);

  // Folded: the label stands for its tabs. Coloured from the label's menu.
  await chip(page, g).click();
  await expect.poll(serverGroups).toEqual([["build", "blue", true, [b, c]]]);
  await expect.poll(() => pageRow(page)).toEqual([a, "[build]", d]);
  await expect(chip(page, g)).toHaveClass(/collapsed/);
  await expect(chip(page, g).locator(".tgcount")).toHaveText("2");
  await chip(page, g).click({ button: "right" });
  await page.locator('#tabmenu [data-color="red"]').click();
  await expect.poll(serverGroups).toEqual([["build", "red", true, [b, c]]]);
  await page.screenshot({ path: test.info().outputPath("folded.png") });

  // The page loaded again: as it was left.
  await open(page, a, 2);
  expect(await pageRow(page)).toEqual([a, "[build]", d]);
  await expect(chip(page, g)).toHaveClass(/collapsed/);

  // The server stopped and started again: as it was left.
  await stop();
  await start();
  expect(await serverGroups()).toEqual([["build", "red", true, [b, c]]]);
  expect(await serverOrder()).toEqual([a, b, c, d]);
  await open(page, a, 2);
  expect(await pageRow(page)).toEqual([a, "[build]", d]);

  // Unfolded, and taken apart from the label's menu: every tab is still
  // there, in no group.
  await chip(page, g).click();
  await expect.poll(() => pageRow(page)).toEqual([a, "[build]", b + "*", c + "*", d]);
  await chip(page, g).click({ button: "right" });
  await menu(page, "ungroup").click();
  await expect.poll(groups).toEqual([]);
  await expect.poll(() => pageRow(page)).toEqual([a, b, c, d]);
  expect(await serverOrder()).toEqual([a, b, c, d]);
  await expect(page.locator("#errbar")).toBeHidden();
});

test("grouping touches no session: the shells are the ones they were and the page stays connected", async ({ page }) => {
  test.setTimeout(90000);
  const [a, b, c] = await make(3);
  await open(page, a, 3);
  await page.locator("#termwrap").click();
  await page.keyboard.type("echo same-shell-marker");
  await page.keyboard.press("Enter");
  await expect.poll(async () => (await page.locator("#term").innerText()).split("same-shell-marker").length - 1, { timeout: 30000 }).toBeGreaterThanOrEqual(2);
  const was = (await sessions()).map((s) => [s.id, s.created_at, s.alive]);
  let sockets = 0;
  page.on("websocket", () => { sockets++; });

  // The page's own tab into a group, the group folded and unfolded,
  // moved, and taken apart.
  const g = await group([a, c], "work");
  await expect(chip(page, g)).toBeVisible();
  await chip(page, g).click();
  await expect(tab(page, a)).toHaveClass(/active/);
  await expect(tab(page, c)).toHaveCount(0);
  await expect(chip(page, g), "the label says that the session on show is inside").toHaveClass(/holds-active/);
  await chip(page, g).click();
  await drag(page, chip(page, g), { x: (await along(tab(page, b), 1)).x + 30, y: (await along(tab(page, b), 1)).y });
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([b, a, c]);
  await api("DELETE", `/groups/${g}`);
  await expect(page.locator("#tabs .tgroup")).toHaveCount(0);

  expect((await sessions()).map((s) => [s.id, s.created_at, s.alive]).sort()).toEqual(was.sort());
  expect(sockets, "no new connection was made").toBe(0);
  await expect(page.locator("#connection")).toHaveText(/^connected/);
  expect((await page.locator("#term").innerText()).split("same-shell-marker").length - 1, "the screen is the one it was").toBeGreaterThanOrEqual(2);
  await expect(tab(page, a)).toHaveClass(/active/);
});

test("a group is dragged whole by its label, between the others and never into one", async ({ page }) => {
  const [a, b, c, d, e] = await make(5);
  const x = await group([a, b], "x");
  const y = await group([d, e], "y");
  await open(page, c, 5);
  expect(await pageRow(page)).toEqual(["[x]", a + "*", b + "*", c, "[y]", d + "*", e + "*"]);

  // Over the front half of another group: in front of that group.
  await drag(page, chip(page, x), await along(tab(page, d), 0.3));
  await expect(chip(page, x)).toHaveClass(/moving/);
  await expect(tab(page, a)).toHaveClass(/moving/);
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([c, a, b, d, e]);
  // Over its back half: behind it.
  await drag(page, chip(page, x), await along(tab(page, e), 0.4));
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([c, d, e, a, b]);
  expect((await groups()).map((g) => [g.id, g.sessions])).toEqual([[y, [d, e]], [x, [a, b]]]);
  await expect.poll(() => pageRow(page)).toEqual([c, "[y]", d + "*", e + "*", "[x]", a + "*", b + "*"]);
  // The row the page showed at the drop is the row the server answers:
  // it is not built a second time when the answer comes (a press on a
  // label in that moment would be lost). The answer is held back here, so
  // that the label of the moment in between can be told from a later one.
  await page.route("**/groups/*/move*", async (route) => { await new Promise((r) => setTimeout(r, 700)); await route.continue(); });
  await drag(page, chip(page, x), await along(tab(page, d), 0.3));
  await page.mouse.up();
  await expect.poll(() => pageRow(page)).toEqual([c, "[x]", a + "*", b + "*", "[y]", d + "*", e + "*"]);
  await chip(page, x).evaluate((el) => { el.dataset.seen = "1"; });
  await expect.poll(serverOrder).toEqual([c, a, b, d, e]);
  await page.waitForTimeout(800); // the answer, the list asked for after it, and what the server said to every page
  expect(await chip(page, x).getAttribute("data-seen"), "the row was built again after the move was answered").toBe("1");
  await page.unroute("**/groups/*/move*");
  await drag(page, chip(page, x), await along(tab(page, e), 0.4));
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([c, d, e, a, b]);
  await page.waitForTimeout(500);
  // A press on the label that hardly moves is the click that folds it.
  const at = await along(chip(page, x), 0.5);
  await page.mouse.move(at.x, at.y);
  await page.mouse.down();
  await page.mouse.move(at.x + 3, at.y);
  await page.mouse.up();
  await expect(chip(page, x)).toHaveClass(/collapsed/);
  expect(await serverOrder()).toEqual([c, d, e, a, b]);
  // A tab dropped in front of a folded group is in front of all of it.
  await drag(page, tab(page, c), await along(chip(page, x), 0.2));
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([d, e, c, a, b]);
  expect((await groups()).map((g) => g.sessions)).toEqual([[d, e], [a, b]]);
});

test("a drag given up, a group taken apart under a drag, and the last tab of a group closed leave the row as the server has it", async ({ page }) => {
  const [a, b, c] = await make(3);
  const g = await group([a, b], "pair");
  await open(page, c, 3);

  // Esc: nothing is asked of the server, nothing has changed.
  const asked = [];
  page.on("request", (req) => { if (req.method() !== "GET" && /\/(sessions|groups)\//.test(req.url())) asked.push(req.method() + " " + new URL(req.url()).pathname); });
  await drag(page, tab(page, c), await along(tab(page, b), 0.1));
  await expect(page.locator("#tabmark")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.locator("#tabmark")).toBeHidden();
  await page.mouse.up();
  await page.waitForTimeout(300);
  expect(asked).toEqual([]);
  expect(await pageRow(page)).toEqual(["[pair]", a + "*", b + "*", c]);

  // The group is taken apart (elsewhere) while a tab is held over it:
  // the drop puts the tab at that place, in no group, and says nothing.
  await drag(page, tab(page, c), await along(tab(page, b), 0.1));
  await api("DELETE", `/groups/${g}`);
  await expect(page.locator("#tabs .tgroup")).toHaveCount(0);
  // (The label is gone and the tabs have closed up: the place again.)
  const place = await along(tab(page, b), 0.1);
  await page.mouse.move(place.x, place.y, { steps: 3 });
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([a, c, b]);
  await expect.poll(() => pageRow(page)).toEqual([a, c, b]);
  expect(await groups()).toEqual([]);
  await expect(page.locator("#errbar")).toBeHidden();

  // A dragged group that is taken apart under the drag: the drag is over.
  const h = await group([a], "one");
  await expect(chip(page, h)).toBeVisible();
  await drag(page, chip(page, h), { x: (await along(tab(page, b), 1)).x + 30, y: (await along(tab(page, b), 1)).y });
  await expect(page.locator("#tabmark")).toBeVisible();
  await api("DELETE", `/groups/${h}`);
  await expect(page.locator("#tabmark")).toBeHidden();
  await page.mouse.up();
  await page.waitForTimeout(300);
  expect(await serverOrder()).toEqual([a, c, b]);

  // A change the server cannot be asked for is not shown as made.
  const k = await group([a, c], "kept");
  await expect(chip(page, k)).toBeVisible();
  await page.route("**/groups/*", (route) => (route.request().method() === "PATCH" ? route.abort() : route.continue()));
  await chip(page, k).click();
  await expect(page.locator("#errtext")).toContainText("Could not change the group");
  await expect(chip(page, k)).not.toHaveClass(/collapsed/);
  await expect(tab(page, a)).toBeVisible();
  await page.unroute("**/groups/*");

  // The tabs of a group closed one by one: with the last, the group is gone.
  await tab(page, a).locator(".tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  await expect(chip(page, k)).toBeVisible();
  await tab(page, c).locator(".tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect(page.locator("#tabs .tgroup")).toHaveCount(0);
  expect(await groups()).toEqual([]);
});

test("another page shows a group as soon as it is made, changed or taken apart", async ({ page, context }) => {
  const [a, b, c] = await make(3);
  await open(page, a, 3);
  const other = await context.newPage();
  await open(other, c, 3);
  await tab(page, b).click({ button: "right" });
  await menu(page, "new").click();
  await expect(page.locator("#tabs .tginput")).toBeFocused();
  await page.keyboard.type("shared");
  await page.keyboard.press("Enter");
  // (Well inside the five seconds of the list's poll.)
  await expect(other.locator("#tabs .tgroup")).toHaveText("shared", { timeout: 2500 });
  expect(await pageRow(other)).toEqual([a, "[shared]", b + "*", c]);
  const g = (await groups())[0].id;
  await chip(other, g).click();
  await expect(chip(page, g)).toHaveClass(/collapsed/, { timeout: 2500 });
  await chip(page, g).click({ button: "right" });
  await menu(page, "ungroup").click();
  await expect(other.locator("#tabs .tgroup")).toHaveCount(0, { timeout: 2500 });
  expect(await pageRow(other)).toEqual([a, b, c]);
});

test("the keyboard makes a group, moves a tab into and out of it, folds it and takes it apart", async ({ page }) => {
  const [a, b, c] = await make(3);
  await open(page, a, 3);
  // The menu of the focused tab: Shift+F10.
  await tab(page, a).focus();
  await page.keyboard.press("ArrowRight");
  await expect(tab(page, b)).toBeFocused();
  await page.keyboard.press("Shift+F10");
  await expect(menu(page, "new")).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page.locator("#tabs .tginput")).toBeFocused();
  await page.keyboard.type("keys");
  await page.keyboard.press("Enter");
  await expect.poll(serverGroups).toEqual([["keys", "blue", false, [b]]]);
  const g = (await groups())[0].id;

  // Ctrl+Shift+arrow: a step towards the group goes into it, a step at
  // its edge goes out of it, and the next one on.
  await tab(page, a).focus();
  await page.keyboard.press("Control+Shift+ArrowRight");
  await expect.poll(serverGroups).toEqual([["keys", "blue", false, [a, b]]]);
  await expect(tab(page, a)).toBeFocused();
  await page.keyboard.press("Control+Shift+ArrowRight");
  await expect.poll(serverGroups).toEqual([["keys", "blue", false, [b, a]]]);
  await page.keyboard.press("Control+Shift+ArrowRight");
  await expect.poll(serverGroups).toEqual([["keys", "blue", false, [b]]]);
  expect(await serverOrder()).toEqual([b, a, c]);
  await page.keyboard.press("Control+Shift+ArrowRight");
  await expect.poll(serverOrder).toEqual([b, c, a]);
  await page.keyboard.press("Control+Shift+ArrowLeft");
  await page.keyboard.press("Control+Shift+ArrowLeft");
  await expect.poll(serverGroups).toEqual([["keys", "blue", false, [b, a]]]);
  await expect(tab(page, a)).toBeFocused();

  // The label is in the row: the arrows reach it, Enter folds, the menu
  // names, colours and takes apart; Ctrl+Shift+arrow moves the group.
  await page.keyboard.press("ArrowLeft");
  await page.keyboard.press("ArrowLeft");
  await expect(chip(page, g)).toBeFocused();
  await page.keyboard.press("Control+Shift+ArrowRight");
  await expect.poll(serverOrder).toEqual([c, b, a]);
  await expect(chip(page, g)).toBeFocused();
  await page.keyboard.press("Enter");
  await expect.poll(serverGroups).toEqual([["keys", "blue", true, [b, a]]]);
  await expect(chip(page, g)).toBeFocused();
  await page.keyboard.press("Shift+F10");
  await expect(menu(page, "rename")).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(page.locator("#tabmenu")).toBeHidden();
  await expect(chip(page, g)).toBeFocused();
  await page.keyboard.press("Shift+F10");
  await page.keyboard.press("End");
  await expect(menu(page, "ungroup")).toBeFocused();
  await page.keyboard.press("Enter");
  await expect.poll(groups).toEqual([]);
  await expect.poll(() => pageRow(page)).toEqual([c, b, a]);
});

test("a server without groups shows none and offers none; its tabs are dragged as before", async ({ page }) => {
  const [a, b, c] = await make(3);
  await page.route("**/groups*", (route) => route.fulfill({ status: 404, body: "" }));
  await open(page, a, 3);
  await tab(page, b).click({ button: "right" });
  await page.waitForTimeout(200);
  await expect(page.locator("#tabmenu")).toBeHidden();
  await drag(page, tab(page, c), await along(tab(page, a), 0.1));
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([c, a, b]);
  await expect.poll(() => pageOrder(page)).toEqual([c, a, b]);
});

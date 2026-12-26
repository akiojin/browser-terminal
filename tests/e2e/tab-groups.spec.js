// Groups of tabs in the sidebar (Issues #169, #258; BT-009 FR-20 and FR-46
// to FR-49, BT-003 FR-63 to FR-67 and FR-83 to FR-85), in a real browser
// against the Rust server (built in rust/: `cargo build`; BT_E2E_SERVER
// names another binary):
//  - every tab is in a group: the default group to begin with — one group
//    is a plain list, several have a heading each;
//  - a tab is put into a new group from its menu, the group is named, other
//    tabs are added from the menu and by dragging, and dragged out again;
//  - the group is folded, coloured — and all of it is still so after the
//    page is loaded again and after the server was stopped and started;
//  - ungrouping closes no tab: they are the default group's, which
//    is not deleted, has no heading while empty and is still moved to;
//  - + makes the session in the group of the one on show, a heading's menu
//    in its group, the API where it says (or in the default group);
//  - a folded group says how many sessions it has and how many have ended;
//    opened — and with the keys for the groups — the page lands where the
//    group was left, a restart of the server notwithstanding;
//  - closing the last tab of a group goes to the group used last; the
//    emptied group disappears;
//  - a group is dragged whole by its heading; Esc gives a drag up; a group
//    deleted under a drag and a change the server cannot be asked for
//    leave the list as the server has it;
//  - another page follows at once and stays on its session; the keyboard
//    does all of it;
//  - the sidebar is hidden and shown, and that is kept; a narrow window;
//  - a store from before every tab was in a group is read, and kept;
//  - a server without groups shows a plain list and offers none.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const AUTH = { Authorization: `Bearer ${TOKEN}` };
// The key for the menu of a tab, on the keyboard of the machine the browser runs on (Issue #353).
const MENU_KEY = process.platform === "darwin" ? "Control+Enter" : "Shift+F10";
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
  // Killed, not asked to end: what is kept is what the store has by now.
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

const DEFAULT = { id: "default", name: "General", color: "grey", collapsed: false, sessions: [], last_active: null };

test.afterEach(async () => {
  for (const s of await sessions()) {
    await fetch(`${base}/sessions/${s.id}`, { method: "DELETE", headers: AUTH });
  }
  // Clean up explicitly created empty groups.
  for (const g of await groups()) {
    if (g.id !== "default") await api("DELETE", `/groups/${g.id}`);
  }
  await api("PATCH", "/groups/default", { name: "General", color: "grey", collapsed: false });
  expect(await groups(), "the default group is all that is left").toEqual([DEFAULT]);
});

const api = (method, url, body) => fetch(`${base}${url}`, { method, headers: { ...AUTH, "Content-Type": "application/json" }, body: body === undefined ? undefined : JSON.stringify(body) });
const sessions = async () => (await fetch(`${base}/sessions`, { headers: AUTH })).json();
const groups = async () => (await fetch(`${base}/groups`, { headers: AUTH })).json();
const serverOrder = async () => (await sessions()).map((s) => s.id);
// The groups as [name, colour, folded, tabs].
const serverGroups = async () => (await groups()).map((g) => [g.name, g.color, g.collapsed, g.sessions]);
// The tab each group remembers, by the group's name.
const serverLast = async () => Object.fromEntries((await groups()).map((g) => [g.name, g.last_active]));
const pageOrder = (page) => page.locator("#tabs .tab").evaluateAll((tabs) => tabs.map((t) => t.dataset.id));
// The list as the page shows it: the headings ("[name]") and the tabs
// (their ids; "id*" under a heading).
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
  await page.mouse.move(at.x, at.y + (to.y > at.y ? 10 : -10), { steps: 2 });
  await page.mouse.move(to.x, to.y, { steps: 8 });
}
// The index of the store, under `dir`.
function find(dir) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const at = path.join(dir, entry.name);
    if (entry.isDirectory()) { const found = find(at); if (found) return found; }
    else if (entry.name === "sessions.index.json") return at;
  }
  return null;
}
// The groups as the index of the store has them, on disk: [id, colour, folded, last_active].
// (The store is written behind the answer: a test that kills the server waits for it.)
function written() {
  try { return JSON.parse(fs.readFileSync(find(tmp), "utf8")).groups.map((x) => [x.id, x.color, x.collapsed, x.last_active]); } catch (e) { return null; }
}
// A point of the element `el`: `part` of the way down it (0: its upper edge).
async function down(el, part) {
  // (The list is built again when it changes: the element of a moment
  // ago may be gone, and the one in its place is asked.)
  let box = null;
  await expect.poll(async () => { box = await el.boundingBox(); return box !== null; }).toBe(true);
  return { x: box.x + box.width / 2, y: box.y + box.height * part };
}

test("one group is a plain list; a group is made, named, filled, folded and coloured; it is kept over a reload and a restart; ungrouping it closes no tab", async ({ page }) => {
  test.setTimeout(150000);
  const [a, b, c, d] = await make(4);
  await open(page, a, 4);
  const shells = (await sessions()).map((s) => [s.id, s.created_at]);
  // Every session is in a group — the default group — and one group is a
  // plain list: no heading.
  expect(await serverGroups()).toEqual([["General", "grey", false, [a, b, c, d]]]);
  expect((await sessions()).map((s) => s.group)).toEqual(["default", "default", "default", "default"]);
  expect(await pageRow(page)).toEqual([a, b, c, d]);

  // A tab into a new group, from its menu; the name is asked for at once.
  await tab(page, b).click({ button: "right" });
  await expect(page.locator("#tabmenu")).toBeVisible();
  await menu(page, "new").click();
  const input = page.locator("#tabs .tginput");
  await expect(input).toBeFocused();
  await page.keyboard.type("build");
  await page.keyboard.press("Enter");
  await expect.poll(serverGroups).toEqual([["General", "grey", false, [a, c, d]], ["build", "blue", false, [b]]]);
  const g = (await groups())[1].id;
  await expect(chip(page, g)).toHaveText("build");
  // Two groups: each has its heading, and all headings show.
  await expect.poll(() => pageRow(page)).toEqual(["[General]", a + "*", c + "*", d + "*", "[build]", b + "*"]);
  // (The page is still on its session: grouping chose no tab.)
  await expect(tab(page, a)).toHaveClass(/active/);

  // Another tab into it, from that tab's menu.
  await tab(page, c).click({ button: "right" });
  await menu(page, "into:" + g).click();
  await expect.poll(serverGroups).toEqual([["General", "grey", false, [a, d]], ["build", "blue", false, [b, c]]]);
  await expect.poll(() => pageRow(page)).toEqual(["[General]", a + "*", d + "*", "[build]", b + "*", c + "*"]);

  // A third by dragging it between the two: the mark shows in the
  // group's colour, and the drop puts it into the group.
  await drag(page, tab(page, d), await down(tab(page, c), 0.2));
  await expect(page.locator("#tabmark")).toBeVisible();
  const markColor = await page.locator("#tabmark").evaluate((el) => getComputedStyle(el).backgroundColor);
  const chipColor = await chip(page, g).evaluate((el) => getComputedStyle(el).borderLeftColor);
  expect(markColor).toBe(chipColor);
  await page.screenshot({ path: test.info().outputPath("into-group.png") });
  await page.mouse.up();
  await expect.poll(serverGroups).toEqual([["General", "grey", false, [a]], ["build", "blue", false, [b, d, c]]]);
  expect(await serverOrder()).toEqual([a, b, d, c]);
  await expect.poll(() => pageRow(page)).toEqual(["[General]", a + "*", "[build]", b + "*", d + "*", c + "*"]);

  // …and out again: dropped on the next heading it is behind the group above.
  await drag(page, tab(page, d), await down(tab(page, a), 0.9));
  await page.mouse.up();
  await expect.poll(serverGroups).toEqual([["General", "grey", false, [a, d]], ["build", "blue", false, [b, c]]]);
  // Dropped under a group's heading, it is the group's first.
  await drag(page, tab(page, d), await down(chip(page, g), 0.9));
  await page.mouse.up();
  await expect.poll(serverGroups).toEqual([["General", "grey", false, [a]], ["build", "blue", false, [d, b, c]]]);
  await expect.poll(() => pageRow(page)).toEqual(["[General]", a + "*", "[build]", d + "*", b + "*", c + "*"]);

  // Folded: the heading stands for its tabs, and says how many they are.
  // Folding goes nowhere: the page shows what it showed.
  await chip(page, g).click();
  await expect.poll(serverGroups).toEqual([["General", "grey", false, [a]], ["build", "blue", true, [d, b, c]]]);
  await expect.poll(() => pageRow(page)).toEqual(["[General]", a + "*", "[build]"]);
  await expect(chip(page, g)).toHaveClass(/collapsed/);
  await expect(chip(page, g).locator(".tgcount")).toHaveText("3");
  await expect(tab(page, a)).toHaveClass(/active/);
  // Coloured from the heading's menu.
  await chip(page, g).click({ button: "right" });
  await page.locator('#tabmenu [data-color="red"]').click();
  await expect.poll(serverGroups).toEqual([["General", "grey", false, [a]], ["build", "red", true, [d, b, c]]]);
  await page.screenshot({ path: test.info().outputPath("folded.png") });

  // The page loaded again: as it was left.
  await open(page, a, 1);
  expect(await pageRow(page)).toEqual(["[General]", a + "*", "[build]"]);
  await expect(chip(page, g)).toHaveClass(/collapsed/);

  // The server stopped and started again: as it was left.
  await expect.poll(written, { timeout: 30000 }).toEqual([["default", "grey", false, null], [g, "red", true, null]]);
  await stop();
  await start();
  expect(await serverGroups()).toEqual([["General", "grey", false, [a]], ["build", "red", true, [d, b, c]]]);
  expect(await serverOrder()).toEqual([a, d, b, c]);
  await open(page, a, 1);
  expect(await pageRow(page)).toEqual(["[General]", a + "*", "[build]"]);

  // Opened again: the page goes to the group — to its first tab, nobody
  // having looked at one of them yet — and the group remembers it.
  await chip(page, g).click();
  await expect.poll(() => pageRow(page)).toEqual(["[General]", a + "*", "[build]", d + "*", b + "*", c + "*"]);
  await expect(tab(page, d)).toHaveClass(/active/);
  await expect(page.locator("#ime")).toBeFocused();
  await expect.poll(serverLast).toEqual({ General: null, build: d });

  // Ungrouped from the heading's menu: every tab is still there, in the
  // default group — and one group is a plain list again.
  await chip(page, g).click({ button: "right" });
  await menu(page, "ungroup").click();
  await expect.poll(serverGroups).toEqual([["General", "grey", false, [a, d, b, c]]]);
  await expect.poll(() => pageRow(page)).toEqual([a, d, b, c]);
  expect((await sessions()).map((s) => [s.id, s.created_at]).sort()).toEqual(shells.sort());
  expect((await sessions()).every((s) => s.alive)).toBe(true);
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
  // moved, and deleted.
  const g = await group([a, c], "work");
  await expect(chip(page, g)).toBeVisible();
  await chip(page, g).click();
  // (The session on show is never folded away.)
  await expect(tab(page, a)).toHaveClass(/active/);
  await expect(tab(page, c)).toHaveCount(0);
  await expect(chip(page, g), "the heading says that the session on show is inside").toHaveClass(/holds-active/);
  await chip(page, g).click();
  await expect(tab(page, c)).toBeVisible();
  await drag(page, chip(page, g), await down(chip(page, "default"), 0.2));
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([a, c, b]);
  await api("POST", `/groups/${g}/ungroup`);
  await expect(page.locator("#tabs .tgroup")).toHaveCount(0);

  expect((await sessions()).map((s) => [s.id, s.created_at, s.alive]).sort()).toEqual(was.sort());
  expect(sockets, "no new connection was made").toBe(0);
  await expect(page.locator("#connection")).toHaveText(/^connected/);
  expect((await page.locator("#term").innerText()).split("same-shell-marker").length - 1, "the screen is the one it was").toBeGreaterThanOrEqual(2);
  await expect(tab(page, a)).toHaveClass(/active/);
});

test("the default group is named and coloured, is not deleted, has no heading while it is empty, and is still a place to move to", async ({ page }) => {
  const [a, b] = await make(2);
  const g = await group([b], "work");
  await open(page, a, 2);
  expect(await pageRow(page)).toEqual(["[General]", a + "*", "[work]", b + "*"]);

  // Named and coloured from its heading, as any group. The item is the
  // first, and says "Rename": that is the word it is looked for by.
  await chip(page, "default").click({ button: "right" });
  await expect(page.locator("#tabmenu [data-item]").first()).toHaveText("Rename group…");
  await menu(page, "rename").click();
  await expect(page.locator("#tabs .tginput")).toBeFocused();
  await page.keyboard.press("ControlOrMeta+A");
  await page.keyboard.type("Inbox");
  await page.keyboard.press("Enter");
  await expect.poll(serverGroups).toEqual([["Inbox", "grey", false, [a]], ["work", "blue", false, [b]]]);
  await chip(page, "default").click({ button: "right" });
  await page.locator('#tabmenu [data-color="pink"]').click();
  await expect.poll(serverGroups).toEqual([["Inbox", "pink", false, [a]], ["work", "blue", false, [b]]]);
  expect((await groups())[0].id, "it is the default group by its id, whatever its name").toBe("default");

  // Its menu has no item to delete it; the other group's has. The server refuses too.
  await chip(page, "default").click({ button: "right" });
  await expect(menu(page, "rename")).toBeVisible();
  await expect(menu(page, "ungroup")).toHaveCount(0);
  await expect(menu(page, "deleteGroup")).toHaveCount(0);
  await page.keyboard.press("Escape");
  await chip(page, g).click({ button: "right" });
  await expect(menu(page, "ungroup")).toBeVisible();
  await expect(menu(page, "ungroup")).toContainText("Inbox");
  await page.keyboard.press("Escape");
  expect((await api("DELETE", "/groups/default")).status).toBe(409);
  expect(await serverGroups()).toEqual([["Inbox", "pink", false, [a]], ["work", "blue", false, [b]]]);

  // Empty, it has no heading — one group is left to show: a plain list.
  await tab(page, a).click({ button: "right" });
  await menu(page, "into:" + g).click();
  await expect.poll(serverGroups).toEqual([["Inbox", "pink", false, []], ["work", "blue", false, [b, a]]]);
  await expect.poll(() => pageRow(page)).toEqual([b, a]);
  await expect(chip(page, "default")).toHaveCount(0);
  // It is still a place to move to, from a tab's menu.
  await tab(page, b).click({ button: "right" });
  await expect(menu(page, "into:default")).toHaveText("Move to Inbox");
  await menu(page, "into:default").click();
  await expect.poll(serverGroups).toEqual([["Inbox", "pink", false, [b]], ["work", "blue", false, [a]]]);
  await expect.poll(() => pageRow(page)).toEqual(["[Inbox]", b + "*", "[work]", a + "*"]);

  // The other group ungrouped: its tabs are the default group's.
  await chip(page, g).click({ button: "right" });
  await menu(page, "ungroup").click();
  await expect.poll(serverGroups).toEqual([["Inbox", "pink", false, [b, a]]]);
  await expect.poll(() => pageRow(page)).toEqual([b, a]);
});

test("the only tab is moved to a new group: the group is named all the same; a group is gone to where another page left it", async ({ page, context }) => {
  const [a] = await make(1);
  await open(page, a, 1);
  // The new group is the only one with tabs — a plain list — and its name is asked for under a heading.
  await tab(page, a).click({ button: "right" });
  await menu(page, "new").click();
  const input = page.locator("#tabs .tginput");
  await expect(input).toBeFocused();
  await page.keyboard.type("solo");
  await page.keyboard.press("Enter");
  await expect.poll(serverGroups).toEqual([["General", "grey", false, []], ["solo", "blue", false, [a]]]);
  await expect.poll(() => pageRow(page), "named, it is a plain list again").toEqual([a]);
  const g = (await groups())[1].id;

  // Another page chooses a session of a group this page has not heard of
  // since: opened here — and gone to with the key — the page lands there.
  const [b, c] = [(await (await api("POST", "/api/sessions", { group: g })).json()).id, (await (await api("POST", "/api/sessions", {})).json()).id];
  await expect(page.locator("#tabs .tab")).toHaveCount(3, { timeout: 8000 });
  await tab(page, c).click();
  await chip(page, g).click();
  await expect(chip(page, g)).toHaveClass(/collapsed/);
  // (The list is asked for every 5 s: the choice is made right after one, and used before the next.)
  await page.evaluate(() => refreshSessions());
  expect((await api("POST", `/sessions/${b}/active`)).status).toBe(200);
  await chip(page, g).click();
  await expect(tab(page, b)).toHaveClass(/active/);
  await tab(page, c).click();
  await expect.poll(serverLast).toEqual({ General: c, solo: b });
  await page.evaluate(() => refreshSessions());
  expect((await api("POST", `/sessions/${a}/active`)).status).toBe(200);
  await page.locator("#termwrap").click();
  await page.keyboard.press("Alt+Shift+ArrowDown");
  await expect(tab(page, a)).toHaveClass(/active/);
});

test("+ makes the session in the group of the session on show; a heading's menu makes one in its group; the API names a group or gets the default one, and takes nothing from the page", async ({ page }) => {
  test.setTimeout(90000);
  const [a, b] = await make(2);
  const g = await group([b], "work");
  await open(page, b, 2);

  // +: in the group of the session on show, and the page shows it.
  await page.locator("#new").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(3);
  await expect.poll(async () => (await groups())[1].sessions.length).toBe(2);
  const n = (await groups())[1].sessions[1];
  expect(await serverGroups()).toEqual([["General", "grey", false, [a]], ["work", "blue", false, [b, n]]]);
  await expect(tab(page, n)).toHaveClass(/active/);
  // (A session somebody made here is one they chose: its group remembers it.)
  await expect.poll(serverLast).toEqual({ General: null, work: n });

  // The menu of a heading: a new session in that group — a folded group
  // opens for it — and the page shows it.
  await chip(page, "default").click();
  await expect(chip(page, "default")).toHaveClass(/collapsed/);
  await chip(page, "default").click({ button: "right" });
  await menu(page, "newin").click();
  await expect.poll(async () => (await groups())[0].sessions.length).toBe(2);
  const m = (await groups())[0].sessions[1];
  expect(await serverGroups()).toEqual([["General", "grey", false, [a, m]], ["work", "blue", false, [b, n]]]);
  await expect(tab(page, m)).toHaveClass(/active/);
  await expect.poll(serverLast).toEqual({ General: m, work: n });

  // The agent API: the default group, or the one it names; one that is
  // not there is said, and nothing is made.
  const plain = await (await api("POST", "/api/sessions", {})).json();
  const named = await (await api("POST", "/api/sessions", { group: g })).json();
  expect([plain.group, named.group]).toEqual(["default", g]);
  const refused = await api("POST", "/api/sessions", { group: "nope" });
  expect([refused.status, await refused.json()]).toEqual([404, { error: "no such group: nope" }]);
  expect(await serverGroups()).toEqual([["General", "grey", false, [a, m, plain.id]], ["work", "blue", false, [b, n, named.id]]]);
  // The page gets their tabs, and stays on the session it shows; no group
  // remembers a session nobody chose.
  await expect(page.locator("#tabs .tab")).toHaveCount(6, { timeout: 8000 });
  await expect(tab(page, m)).toHaveClass(/active/);
  expect(await serverLast()).toEqual({ General: m, work: n });
});

test("a folded group says how many sessions it has and how many have ended; opened, the page lands where the group was left — also after a restart", async ({ page }) => {
  test.setTimeout(120000);
  const [a, b, c, d] = await make(4);
  const g = await group([c, d], "deep");
  await open(page, a, 4);
  // The tab a person chooses is the one its group remembers.
  await tab(page, d).click();
  await expect.poll(serverLast).toEqual({ General: null, deep: d });
  await tab(page, b).click();
  await expect.poll(serverLast).toEqual({ General: b, deep: d });

  // Folded: the heading says how many — and how many of them have ended.
  await chip(page, g).click();
  await expect(chip(page, g)).toHaveClass(/collapsed/);
  await expect(chip(page, g).locator(".tgcount")).toHaveText("2");
  await expect(chip(page, g).locator(".tgexited")).toHaveCount(0);
  await expect(chip(page, g)).toHaveAttribute("aria-label", "Group deep, 2 tabs, collapsed");
  await expect(tab(page, b), "folding goes nowhere").toHaveClass(/active/);
  // (A shell that has ended, as a server that keeps such a tab lists it.)
  // In the server's answer, not only in the page: the page asks for the
  // list again every few seconds, and shows what it is answered.
  const list = (url) => url.pathname === "/sessions";
  await page.route(list, async (route) => {
    try {
      const response = await route.fetch();
      const sessions = await response.json();
      for (const s of sessions) if (s.id === c) s.alive = false;
      await route.fulfill({ response, json: sessions });
    } catch (e) { await route.abort().catch(() => {}); } // (the server or the page is gone)
  });
  await page.evaluate(() => refreshSessions());
  await expect(chip(page, g).locator(".tgexited")).toContainText("1");
  await expect(chip(page, g)).toHaveAttribute("aria-label", "Group deep, 2 tabs, 1 ended, collapsed");
  await page.screenshot({ path: test.info().outputPath("ended.png") });
  await page.unroute(list);

  // What the groups remember is kept over a restart.
  await expect.poll(written, { timeout: 30000 }).toEqual([["default", "grey", false, b], [g, "blue", true, d]]);
  await stop();
  await start();
  expect(await serverLast()).toEqual({ General: b, deep: d });
  expect(await serverGroups()).toEqual([["General", "grey", false, [a, b]], ["deep", "blue", true, [c, d]]]);

  // Opened: the page lands on the session looked at last, not on the first.
  await open(page, a, 2);
  await chip(page, g).click();
  await expect(tab(page, d)).toHaveClass(/active/);
  await expect(chip(page, g)).not.toHaveClass(/collapsed/);
  // The session it remembered is closed: the group remembers none, and
  // the page lands on its first.
  await tab(page, a).click();
  await expect.poll(serverLast).toEqual({ General: a, deep: d });
  await chip(page, g).click();
  await api("DELETE", `/sessions/${d}`);
  await expect.poll(serverLast).toEqual({ General: a, deep: null });
  const e = (await (await api("POST", "/api/sessions", { group: g })).json()).id;
  await expect(chip(page, g).locator(".tgcount")).toHaveText("2", { timeout: 8000 });
  await chip(page, g).click();
  await expect(tab(page, c)).toHaveClass(/active/);
  await expect(tab(page, e)).toBeVisible();
});

test("the keys go through all tabs whatever their group; the keys for the groups land where each was left; closing a group's last tab goes to the group used last", async ({ page }) => {
  test.setTimeout(120000);
  const [a, b, c, d, e] = await make(5);
  // (A new group stands right behind the group its tabs came from: the later one first.)
  const y = await group([e], "y");
  const x = await group([c, d], "x");
  await open(page, a, 5);
  expect(await pageRow(page)).toEqual(["[General]", a + "*", b + "*", "[x]", c + "*", d + "*", "[y]", e + "*"]);
  const active = () => page.locator("#tabs .tab.active").getAttribute("data-id");
  const key = async (k, id) => { await page.keyboard.press(k); await expect.poll(active).toBe(id); };

  // The next tab, and the one before: across the groups, round the ends.
  await page.locator("#termwrap").click();
  await key("Alt+Shift+ArrowRight", b);
  await key("Alt+Shift+ArrowRight", c);
  await key("Alt+Shift+ArrowRight", d);
  await key("Alt+Shift+ArrowRight", e);
  await key("Alt+Shift+ArrowRight", a);
  await key("Alt+Shift+ArrowLeft", e);
  await key("Alt+Shift+ArrowLeft", d);
  // The next group, and the one before: where each was left.
  await tab(page, b).click();
  await expect.poll(serverLast).toEqual({ General: b, x: d, y: e });
  await key("Alt+Shift+ArrowDown", d);
  await key("Alt+Shift+ArrowDown", e);
  await key("Alt+Shift+ArrowDown", b);
  await key("Alt+Shift+ArrowUp", e);
  await key("Alt+Shift+ArrowUp", d);
  // The tabs of a folded group are not gone through; the key for the
  // groups goes to it all the same, and its tab on show stays to be seen.
  await key("Alt+Shift+ArrowUp", b);
  await chip(page, x).click();
  await expect(chip(page, x)).toHaveClass(/collapsed/);
  await key("Alt+Shift+ArrowRight", e);
  await key("Alt+Shift+ArrowLeft", b);
  await key("Alt+Shift+ArrowDown", d);
  await expect(chip(page, x)).toHaveClass(/collapsed/);
  await expect(chip(page, x)).toHaveClass(/holds-active/);
  expect(await pageRow(page)).toEqual(["[General]", a + "*", b + "*", "[x]", d + "*", "[y]", e + "*"]);
  await api("PATCH", `/groups/${x}`, { collapsed: false });
  await expect(tab(page, c)).toBeVisible();

  // The last tab of a group is closed: the page goes to the group it was
  // in before, where that was left. The emptied group disappears.
  await tab(page, e).click();
  await expect.poll(active).toBe(e);
  await tab(page, e).locator(".tclose").click();
  await expect.poll(active).toBe(d);
  await expect(chip(page, y)).toHaveCount(0);
  // Closed in a group with others: the next one of the group, else the one before.
  await tab(page, d).locator(".tclose").click();
  await expect.poll(active).toBe(c);
  await tab(page, c).locator(".tclose").click();
  await expect.poll(active, "the group used last that has sessions").toBe(b);
  await tab(page, b).locator(".tclose").click();
  await expect.poll(active).toBe(a);
  expect(await serverGroups()).toEqual([["General", "grey", false, [a]]]);
  await expect.poll(() => pageRow(page)).toEqual([a]);

  // The last tab of all: no session — and + makes one in the default group.
  await tab(page, a).locator(".tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(0);
  await expect(page.locator("#term")).toContainText("No open session");
  await expect.poll(() => pageRow(page)).toEqual([]);
  await page.locator("#new").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await groups())[0].sessions.length).toBe(1);
  expect((await groups()).map((g) => g.sessions.length)).toEqual([1]);
  const empty = await group([], "unused");
  await chip(page, empty).click({button:"right"});
  await menu(page, "deleteGroup").click();
  await expect(chip(page, empty)).toHaveCount(0);
  await expect(page.locator("#closedlg")).toBeHidden();
  expect((await groups()).map((g) => g.name)).toEqual(["General"]);
});

test("a group is dragged whole by its heading; a tab is dropped into a folded group and into an empty one", async ({ page }) => {
  const [a, b, c, d, e] = await make(5);
  const y = await group([d, e], "y");
  const x = await group([a, b], "x");
  await open(page, c, 5);
  expect(await pageRow(page)).toEqual(["[General]", c + "*", "[x]", a + "*", b + "*", "[y]", d + "*", e + "*"]);

  // Over the lower half of another group: behind that group.
  await drag(page, chip(page, x), await down(tab(page, e), 0.6));
  await expect(chip(page, x)).toHaveClass(/moving/);
  await expect(tab(page, a)).toHaveClass(/moving/);
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([c, d, e, a, b]);
  expect((await groups()).map((g) => [g.id, g.sessions])).toEqual([["default", [c]], [y, [d, e]], [x, [a, b]]]);
  await expect.poll(() => pageRow(page)).toEqual(["[General]", c + "*", "[y]", d + "*", e + "*", "[x]", a + "*", b + "*"]);
  // Over its upper half: in front of it.
  await drag(page, chip(page, x), await down(chip(page, "default"), 0.3));
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([a, b, c, d, e]);
  // The list the page showed at the drop is the one the server answers:
  // it is not built a second time when the answer comes (a press on a
  // heading in that moment would be lost). The answer is held back here,
  // so that the heading of the moment in between can be told from a later one.
  await page.route("**/groups/*/move*", async (route) => { await new Promise((r) => setTimeout(r, 700)); await route.continue(); });
  await drag(page, chip(page, x), await down(tab(page, e), 0.6));
  await page.mouse.up();
  await expect.poll(() => pageRow(page)).toEqual(["[General]", c + "*", "[y]", d + "*", e + "*", "[x]", a + "*", b + "*"]);
  await chip(page, x).evaluate((el) => { el.dataset.seen = "1"; });
  await expect.poll(serverOrder).toEqual([c, d, e, a, b]);
  await page.waitForTimeout(800); // the answer, the list asked for after it, and what the server said to every page
  expect(await chip(page, x).getAttribute("data-seen"), "the list was built again after the move was answered").toBe("1");
  await page.unroute("**/groups/*/move*");
  // A press on the heading that hardly moves is the click that folds it.
  const at = await down(chip(page, x), 0.5);
  await page.mouse.move(at.x, at.y);
  await page.mouse.down();
  await page.mouse.move(at.x, at.y + 3);
  await page.mouse.up();
  await expect(chip(page, x)).toHaveClass(/collapsed/);
  expect(await serverOrder()).toEqual([c, d, e, a, b]);
  // A tab dropped on the heading of a folded group — below everything
  // here — is the group's last.
  await drag(page, tab(page, d), await down(chip(page, x), 0.8));
  await page.mouse.up();
  await expect.poll(async () => (await groups()).map((g) => g.sessions)).toEqual([[c], [e], [a, b, d]]);
  await expect.poll(() => pageRow(page)).toEqual(["[General]", c + "*", "[y]", e + "*", "[x]"]);
  // …and into an empty group, which has its heading and nothing under it.
  const z = await group([], "z");
  await expect(chip(page, z)).toBeVisible();
  await drag(page, tab(page, e), await down(chip(page, z), 0.9));
  await page.mouse.up();
  await expect.poll(async () => (await groups()).map((g) => g.sessions)).toEqual([[c], [a, b, d], [e]]);
  await expect.poll(() => pageRow(page)).toEqual(["[General]", c + "*", "[x]", "[z]", e + "*"]);
});

test("a drag given up, a group deleted under a drag and a change the server cannot be asked for leave the list as the server has it; the last close removes the group", async ({ page }) => {
  const [a, b, c] = await make(3);
  const g = await group([a, b], "pair");
  await open(page, c, 3);
  expect(await pageRow(page)).toEqual(["[General]", c + "*", "[pair]", a + "*", b + "*"]);

  // Esc: nothing is asked of the server, nothing has changed.
  const asked = [];
  page.on("request", (req) => { if (req.method() !== "GET" && /\/(sessions|groups)\/.*\/move/.test(req.url())) asked.push(req.method() + " " + new URL(req.url()).pathname); });
  await drag(page, tab(page, c), await down(tab(page, b), 0.2));
  await expect(page.locator("#tabmark")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.locator("#tabmark")).toBeHidden();
  await page.mouse.up();
  await page.waitForTimeout(300);
  expect(asked).toEqual([]);
  expect(await pageRow(page)).toEqual(["[General]", c + "*", "[pair]", a + "*", b + "*"]);

  // The group is deleted (elsewhere) while a tab is held over it: its
  // tabs are the default group's, and the drop puts the tab among them —
  // nothing is said.
  await drag(page, tab(page, c), await down(tab(page, b), 0.2));
  await api("POST", `/groups/${g}/ungroup`);
  await expect(page.locator("#tabs .tgroup")).toHaveCount(0);
  // (The headings are gone and the tabs have closed up: the place again.)
  const place = await down(tab(page, b), 0.2);
  await page.mouse.move(place.x, place.y, { steps: 3 });
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([a, c, b]);
  await expect.poll(() => pageRow(page)).toEqual([a, c, b]);
  expect(await serverGroups()).toEqual([["General", "grey", false, [a, c, b]]]);
  await expect(page.locator("#errbar")).toBeHidden();

  // A dragged group that is deleted under the drag: the drag is over.
  const h = await group([a], "one");
  await expect(chip(page, h)).toBeVisible();
  await drag(page, chip(page, h), await down(chip(page, "default"), 0.2));
  await expect(page.locator("#tabmark")).toBeVisible();
  await api("POST", `/groups/${h}/ungroup`);
  await expect(page.locator("#tabmark")).toBeHidden();
  await page.mouse.up();
  await page.waitForTimeout(300);
  expect(asked).toEqual([`POST /sessions/${c}/move`]);

  // A change the server cannot be asked for is not shown as made.
  // (The tab of the deleted group is the default group's last: c, b, a.)
  expect(await serverOrder()).toEqual([c, b, a]);
  const k = await group([a, b], "kept");
  await expect(chip(page, k)).toBeVisible();
  await page.route("**/groups/*", (route) => (route.request().method() === "PATCH" ? route.abort() : route.continue()));
  await chip(page, k).click();
  await expect(page.locator("#errtext")).toContainText("Could not change the group");
  await expect(chip(page, k)).not.toHaveClass(/collapsed/);
  await expect(tab(page, a)).toBeVisible();
  await page.unroute("**/groups/*");
  // A move the server refuses is not shown as made either.
  await page.route("**/sessions/*/move*", (route) => route.fulfill({ status: 500, body: "" }));
  await drag(page, tab(page, c), await down(tab(page, b), 0.2));
  await page.mouse.up();
  await expect(page.locator("#errtext")).toContainText("Could not move the tab");
  await expect.poll(() => pageRow(page)).toEqual(["[General]", c + "*", "[kept]", b + "*", a + "*"]);
  await page.unroute("**/sessions/*/move*");

  // The tabs of a group closed one by one: the group goes with its last tab.
  await tab(page, a).locator(".tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  await tab(page, b).locator(".tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect(chip(page, k)).toHaveCount(0);
  expect(await serverGroups()).toEqual([["General", "grey", false, [c]]]);
});

test("another page shows a group as soon as it is made, changed or deleted — and stays on the session it shows", async ({ page, context }) => {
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
  await expect(other.locator("#tabs .tgroup").nth(1)).toHaveText("shared", { timeout: 2500 });
  expect(await pageRow(other)).toEqual(["[General]", a + "*", c + "*", "[shared]", b + "*"]);
  const g = (await groups())[1].id;
  // Folded in one page: folded in the other — the folding is the server's.
  await chip(other, g).click();
  await expect(chip(page, g)).toHaveClass(/collapsed/, { timeout: 2500 });
  // Opened in one page, that page goes to the group; the other page
  // shows the group open, and the session it showed.
  await chip(page, g).click();
  await expect(tab(page, b)).toHaveClass(/active/);
  await expect(chip(other, g)).not.toHaveClass(/collapsed/, { timeout: 2500 });
  await expect(tab(other, b)).toBeVisible();
  await expect(tab(other, c)).toHaveClass(/active/);
  // Folded again by the other page: this page's session stays on show, in its folded group.
  await chip(other, g).click();
  await expect(chip(page, g)).toHaveClass(/holds-active/, { timeout: 2500 });
  await expect(tab(page, b)).toHaveClass(/active/);
  await expect(tab(other, b)).toHaveCount(0);
  await expect(tab(other, c)).toHaveClass(/active/);
  await chip(page, g).click({ button: "right" });
  await menu(page, "ungroup").click();
  await expect(other.locator("#tabs .tgroup")).toHaveCount(0, { timeout: 2500 });
  expect(await pageRow(other)).toEqual([a, c, b]);
  await expect(tab(page, b)).toHaveClass(/active/);
  await expect(tab(other, c)).toHaveClass(/active/);
});

// (The keyboard is told by navigator.platform, which the tests set.)
const on = (page, platform) => page.addInitScript((p) => Object.defineProperty(navigator, "platform", { get: () => p }), platform);

test("on a Mac Ctrl+Return opens the menu of a tab and of a heading, and does nothing else", async ({ page }) => {
  await on(page, "MacIntel");
  const [a, b, c] = await make(3);
  const g = await group([c], "keys");
  await open(page, a, 3);
  const before = await serverGroups();
  const items = page.locator("#tabmenu");
  await tab(page, b).focus();
  // Held down: the first item, which has the focus, is not chosen by it.
  await page.keyboard.down("Control");
  await page.keyboard.down("Enter");
  await expect(menu(page, "new")).toBeFocused();
  await page.keyboard.down("Enter");
  await page.keyboard.down("Enter");
  await page.keyboard.up("Control");
  await page.keyboard.down("Enter");
  await page.keyboard.up("Enter");
  await expect(menu(page, "new")).toBeFocused();
  await expect(tab(page, a)).toHaveClass(/active/);
  await page.keyboard.press("Escape");
  await expect(items).toBeHidden();
  await expect(tab(page, b)).toBeFocused();
  // On the × of a tab: the tab's menu, and the tab is not closed.
  await tab(page, b).locator(".tclose").focus();
  await page.keyboard.press("Control+Enter");
  await expect(menu(page, "new")).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(page.locator("dialog[open]")).toHaveCount(0);
  await expect(page.locator("#tabs .tab")).toHaveCount(3);
  // On a heading: the group's, and the group is not folded.
  await chip(page, g).focus();
  await page.keyboard.press("Control+Enter");
  await expect(menu(page, "rename")).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(chip(page, g)).toBeFocused();
  expect(await serverGroups()).toEqual(before);
  // Return alone is what it was.
  await tab(page, b).focus();
  await page.keyboard.press("Enter");
  await expect(tab(page, b)).toHaveClass(/active/);
  await expect(items).toBeHidden();
});

test("on any other keyboard Ctrl+Enter goes to the tab, as before", async ({ page }) => {
  await on(page, "Win32");
  const [a, b] = await make(2);
  await open(page, a, 2);
  await tab(page, b).focus();
  await page.keyboard.press("Control+Enter");
  await expect(tab(page, b)).toHaveClass(/active/);
  await expect(page.locator("#tabmenu")).toBeHidden();
});

test("the keyboard makes a group, moves a tab between the groups, folds a group, moves it and deletes it", async ({ page }) => {
  const [a, b, c] = await make(3);
  await open(page, a, 3);
  // The menu of the focused tab.
  await tab(page, a).focus();
  await page.keyboard.press("ArrowDown");
  await expect(tab(page, b)).toBeFocused();
  await page.keyboard.press(MENU_KEY);
  await expect(menu(page, "new")).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page.locator("#tabs .tginput")).toBeFocused();
  await page.keyboard.type("keys");
  await page.keyboard.press("Enter");
  await expect.poll(serverGroups).toEqual([["General", "grey", false, [a, c]], ["keys", "blue", false, [b]]]);
  const g = (await groups())[1].id;

  // Ctrl+Shift+arrow: a step within the group, and at its edge a step
  // into the group next to it — its first place, going down; its last, going up.
  await tab(page, a).focus();
  await page.keyboard.press("Control+Shift+ArrowDown");
  await expect.poll(serverGroups).toEqual([["General", "grey", false, [c, a]], ["keys", "blue", false, [b]]]);
  await expect(tab(page, a)).toBeFocused();
  await page.keyboard.press("Control+Shift+ArrowDown");
  await expect.poll(serverGroups).toEqual([["General", "grey", false, [c]], ["keys", "blue", false, [a, b]]]);
  await expect(tab(page, a)).toBeFocused();
  await page.keyboard.press("Control+Shift+ArrowDown");
  await expect.poll(serverGroups).toEqual([["General", "grey", false, [c]], ["keys", "blue", false, [b, a]]]);
  await page.keyboard.press("Control+Shift+ArrowDown"); // (the end of the list: nowhere to go)
  await page.keyboard.press("Control+Shift+ArrowUp");
  await page.keyboard.press("Control+Shift+ArrowUp");
  await expect.poll(serverGroups).toEqual([["General", "grey", false, [c, a]], ["keys", "blue", false, [b]]]);
  await expect(tab(page, a)).toBeFocused();

  // The heading is in the list: the arrows reach it, Enter folds, the
  // menu names, colours and deletes; Ctrl+Shift+arrow moves the group.
  await page.keyboard.press("ArrowDown");
  await expect(chip(page, g)).toBeFocused();
  await page.keyboard.press("Control+Shift+ArrowUp");
  await expect.poll(serverOrder).toEqual([b, c, a]);
  await expect(chip(page, g)).toBeFocused();
  await page.keyboard.press("Enter");
  await expect.poll(serverGroups).toEqual([["keys", "blue", true, [b]], ["General", "grey", false, [c, a]]]);
  await expect(chip(page, g)).toBeFocused();
  // Enter again opens it: the page goes to the group, and the focus stays in the list.
  await page.keyboard.press("Enter");
  await expect.poll(serverGroups).toEqual([["keys", "blue", false, [b]], ["General", "grey", false, [c, a]]]);
  await expect(tab(page, b)).toHaveClass(/active/);
  await expect(chip(page, g)).toBeFocused();
  await page.keyboard.press(MENU_KEY);
  await expect(menu(page, "rename")).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(page.locator("#tabmenu")).toBeHidden();
  await expect(chip(page, g)).toBeFocused();
  await page.keyboard.press(MENU_KEY);
  await page.keyboard.press("End");
  await expect(menu(page, "ungroup")).toBeFocused();
  await page.keyboard.press("Enter");
  await expect.poll(serverGroups).toEqual([["General", "grey", false, [c, a, b]]]);
  await expect.poll(() => pageRow(page)).toEqual([c, a, b]);
});

test("the sidebar is hidden and shown again, the terminal takes its width, and both are kept; in a narrow window it lies over the terminal", async ({ page }) => {
  test.setTimeout(90000);
  const [a, b] = await make(2);
  await open(page, a, 2);
  const left = async () => Math.round((await page.locator("#termwrap").boundingBox()).x);
  const cols = () => page.evaluate(() => term.cols);
  const stored = (key) => page.evaluate((k) => localStorage.getItem(k), key);
  // Shown: left of the terminal, under the header; the sessions' names are whole.
  await expect(page.locator("#sidebar")).toBeVisible();
  expect(await left()).toBe(240);
  expect(Math.round((await page.locator("#sidebar").boundingBox()).width)).toBe(240);
  const wide = await cols();
  await expect(page.locator("#sidetoggle")).toHaveAttribute("aria-expanded", "true");
  await expect(page.locator("#curname")).toBeHidden();

  // Hidden, all of it: the terminal has the whole width, and the header
  // says which session is on show.
  await page.locator("#sidetoggle").click();
  await expect(page.locator("#sidebar")).toBeHidden();
  await expect.poll(left).toBe(0);
  await expect.poll(cols).toBeGreaterThan(wide);
  await expect(page.locator("#sidetoggle")).toHaveAttribute("aria-expanded", "false");
  await expect(page.locator("#curname")).toHaveText(/^shell-\d+$/);
  expect(await stored("bt.sidebar")).toBe("hidden");
  await expect(page.locator("#ime")).toBeFocused();
  // The keys for the tabs work without it.
  const shown = await page.locator("#curname").innerText();
  await page.keyboard.press("Alt+Shift+ArrowRight");
  await expect(page.locator("#curname")).not.toHaveText(shown);
  await expect.poll(() => page.evaluate(() => sessionId)).toBe(b);
  // Kept: the page loaded again has it hidden still — and its key shows it.
  await page.goto(`${base}/?token=${TOKEN}&session=${a}`);
  await expect(page.locator("#connection")).toHaveText(/^connected/);
  await expect(page.locator("#sidebar")).toBeHidden();
  expect(await left()).toBe(0);
  await page.locator("#termwrap").click();
  await page.keyboard.press("Alt+Shift+B");
  await expect(page.locator("#sidebar")).toBeVisible();
  await expect.poll(left).toBe(240);
  await expect.poll(cols).toBe(wide);
  expect(await stored("bt.sidebar")).toBe("shown");

  // Its width: dragged at its edge, kept, and the usual one again with a double click.
  const edge = await page.locator("#sidesep").boundingBox();
  await page.mouse.move(edge.x + 4, edge.y + 200);
  await page.mouse.down();
  await page.mouse.move(edge.x + 84, edge.y + 200, { steps: 4 });
  await page.mouse.up();
  // (Its edge is where the pointer is.)
  const dragged = Math.round(edge.x + 84);
  expect(Math.abs(dragged - 320)).toBeLessThan(6);
  await expect.poll(left).toBe(dragged);
  expect(await stored("bt.sidebarWidth")).toBe(String(dragged));
  await page.goto(`${base}/?token=${TOKEN}&session=${a}`);
  await expect(page.locator("#connection")).toHaveText(/^connected/);
  expect(await left()).toBe(dragged);
  await page.locator("#sidesep").dblclick();
  await expect.poll(left).toBe(240);

  // A narrow window: hidden to begin with; shown, it lies over the
  // terminal, and choosing a session puts it away.
  await page.setViewportSize({ width: 600, height: 700 });
  await expect(page.locator("#sidebar")).toBeHidden();
  await expect.poll(left).toBe(0);
  await page.locator("#sidetoggle").click();
  await expect(page.locator("#sidebar")).toBeVisible();
  await expect(page.locator("#sideshade")).toBeVisible();
  expect(await left(), "the terminal is not pushed aside").toBe(0);
  await page.screenshot({ path: test.info().outputPath("narrow.png") });
  await tab(page, b).click();
  await expect.poll(() => page.evaluate(() => sessionId)).toBe(b);
  await expect(page.locator("#sidebar")).toBeHidden();
  expect(await stored("bt.sidebar"), "what a narrow window does with it is not what is kept").toBe("shown");
  // Chosen by keyboard, it is put away as well; a focus that only moves leaves it.
  await page.locator("#sidetoggle").click();
  await tab(page, b).focus();
  await page.keyboard.press("ArrowUp");
  await expect(tab(page, a)).toBeFocused();
  await expect(page.locator("#sidebar")).toBeVisible();
  await page.keyboard.press("Enter");
  await expect.poll(() => page.evaluate(() => sessionId)).toBe(a);
  await expect(page.locator("#sidebar")).toBeHidden();
  // Wide again: as it is kept.
  await page.setViewportSize({ width: 1100, height: 720 });
  await expect(page.locator("#sidebar")).toBeVisible();
  await expect.poll(left).toBe(240);
});

test("a store from before every tab was in a group: its groups are as they were, the other tabs are in the default group, and the index as it was is kept", async ({ page }) => {
  test.setTimeout(120000);
  const [a, b, c] = await make(3);
  const g = await group([b], "old");
  await api("PATCH", `/groups/${g}`, { color: "pink", collapsed: true });
  await api("POST", `/sessions/${a}/active`);
  await expect.poll(written, { timeout: 30000 }).toEqual([["default", "grey", false, a], [g, "pink", true, null]]);
  await stop();
  // The index as a version before Issue #258 wrote it: the tabs in one
  // order, a group that is a stretch of them, and no default group.
  const index = find(tmp);
  expect(index, "the index of the store").not.toBeNull();
  const store = JSON.parse(fs.readFileSync(index, "utf8"));
  expect(store.groups.map((x) => x.id)).toEqual(["default", g]);
  const place = [a, b, c];
  store.sessions.sort((p, q) => place.indexOf(p.id) - place.indexOf(q.id));
  store.groups = [{ id: g, name: "old", color: "pink", collapsed: true, sessions: [b] }];
  const before = JSON.stringify(store, null, 2);
  fs.writeFileSync(index, before);
  const kept = index + ".before-default-group";
  expect(fs.existsSync(kept)).toBe(false);

  await start();
  // Names, colours, folding, who is in which group, the order: as they
  // were. The tabs of no group: in the default group. No group remembers a tab.
  expect(await groups()).toEqual([
    { ...DEFAULT, sessions: [a, c] },
    { id: g, name: "old", color: "pink", collapsed: true, sessions: [b], last_active: null },
  ]);
  expect((await sessions()).map((s) => [s.id, s.group])).toEqual([[a, "default"], [c, "default"], [b, g]]);
  // What it was like is kept beside the store, and can be had back.
  expect(fs.readFileSync(kept, "utf8")).toBe(before);
  await open(page, a, 2);
  expect(await pageRow(page)).toEqual(["[General]", a + "*", c + "*", "[old]"]);
  await expect(chip(page, g).locator(".tgcount")).toHaveText("1");
  // Kept once: a later start leaves it alone.
  await tab(page, c).click();
  await expect.poll(serverLast).toEqual({ General: c, old: null });
  await expect.poll(written, { timeout: 30000 }).toEqual([["default", "grey", false, c], [g, "pink", true, null]]);
  await stop();
  await start();
  expect(fs.readFileSync(kept, "utf8")).toBe(before);
  expect(await serverLast()).toEqual({ General: c, old: null });
});

test("a server without groups shows a plain list and offers none; its tabs are dragged as before", async ({ page }) => {
  const [a, b, c] = await make(3);
  await page.route("**/groups*", (route) => route.fulfill({ status: 404, body: "" }));
  await open(page, a, 3);
  expect(await pageRow(page)).toEqual([a, b, c]);
  await expect(page.locator("#newgroup")).toBeHidden();
  await tab(page, b).click({ button: "right" });
  await page.waitForTimeout(200);
  await expect(page.locator("#tabmenu")).toBeHidden();
  await drag(page, tab(page, c), await down(tab(page, a), 0.2));
  await page.mouse.up();
  await expect.poll(serverOrder).toEqual([c, a, b]);
  await expect.poll(() => pageOrder(page)).toEqual([c, a, b]);
});

test("group deletion confirms the whole group and updates both windows", async ({page, context}) => {
  const [a,b,c] = await make(3);
  const id = await group([a,b], "Cleanup");
  const other = await context.newPage();
  await open(page, a, 3);
  await open(other, b, 3);
  for (const [win, side] of [[page,b], [other,c]]) {
    await tab(win, side).click({button:"right"});
    await menu(win,"side").click();
    await expect(win.locator("#sidepane")).toBeVisible();
  }
  async function ask() {
    await chip(page, id).click({button:"right"});
    await menu(page, "deleteGroup").click({timeout:3000});
    await expect(page.locator("#closetitle")).toContainText("Cleanup");
    await expect(page.locator("#closenote")).toContainText("2 tabs");
    await expect(page.locator("#closenote")).toContainText("0 hidden");
    await expect(page.locator("#closenote")).toContainText("running");
    await expect(page.locator("#closeno")).toBeFocused();
  }
  await ask();
  await page.keyboard.press("Escape");
  expect(await serverOrder()).toHaveLength(3);
  await ask();
  // A closed frame alone cannot tell this window whether a neighbour survived.
  // Hold the groups response while letting the session list arrive.
  const connections = [];
  other.on("websocket", socket => connections.push(new URL(socket.url()).searchParams.get("session")));
  let release;
  const waiting = new Promise(resolve => { release = resolve; });
  await other.route(/\/groups(?:\?|$)/, async route => { await waiting; await route.continue(); });
  const refreshed = other.waitForResponse(r => new URL(r.url()).pathname === "/sessions");
  await page.locator("#closeyes").click();
  await refreshed;
  expect(connections).toEqual([]);
  release();
  await expect.poll(serverOrder).toEqual([c]);
  for (const win of [page,other]) {
    await expect(chip(win,id)).toHaveCount(0);
    await expect(tab(win,c)).toHaveClass(/active/);
    await expect(win.locator("#sidepane")).toBeHidden();
  }
  expect(connections).not.toContain(a);
});

test("group deletion refuses missing keys and succeeds after takeover without release", async ({page}) => {
  const [a,b,c] = await make(3);
  const id = await group([a,b], "Protected");
  const lock = await api("POST", "/api/sessions/" + b + "/lock", {owner:"worker"});
  expect(lock.ok).toBeTruthy();
  await open(page, a, 3);
  async function confirm() {
    await chip(page,id).click({button:"right"});
    await menu(page,"deleteGroup").click();
    await page.locator("#closeyes").click();
  }
  await confirm();
  await expect(page.locator("#errtext")).toContainText(b);
  expect((await sessions()).filter(s => s.alive)).toHaveLength(3);
  await tab(page,b).click({button:"right"});
  await menu(page,"lock").click();
  await page.fill("#lockowner","me");
  await page.fill("#lockreason","cleanup");
  await page.click("#lockdlg .primary");
  await expect(page.locator("#lockdlg")).toBeHidden();
  const request = page.waitForRequest(r => new URL(r.url()).pathname === "/groups/" + id + "/close");
  await confirm();
  const sent = await request;
  expect(Object.keys(sent.postDataJSON().keys)).toEqual([b]);
  expect(sent.url().includes(sent.postDataJSON().keys[b])).toBe(false);
  await expect.poll(serverOrder).toEqual([c]);
});

test("group deletion counts a hidden running program and respects the filtered window", async ({page,context}) => {
  const profile = await (await api("POST","/profiles",{name:"Filter",revision:0,env:[]})).json();
  const [outside,hidden] = await make(2);
  const {id:visible} = await (await api("POST","/api/sessions",{profile_id:profile.id})).json();
  const id = await group([visible, hidden], "Mixed");
  await open(page,visible,3);
  const other = await context.newPage();
  await open(other,hidden,3);
  await page.selectOption("#profileview",profile.id);
  await expect(tab(page,hidden)).toHaveCount(0);
  const info = (await sessions()).find(s => s.id === hidden);
  const command = process.platform === "win32" ? "ping.exe -n 30 127.0.0.1" : "sleep 30";
  const ran = await api("POST","/api/exec",{session:hidden,expected_session:hidden,expected_name:info.name,command});
  expect(ran.ok).toBe(true);
  await expect.poll(async () => (await (await api("GET","/groups/"+id+"/delete-preview")).json()).running, {timeout:12000}).toBe(1);
  await chip(page,id).click({button:"right"});
  await menu(page,"deleteGroup").click();
  await expect(page.locator("#closenote")).toContainText("2 tabs total, 1 hidden");
  await expect(page.locator("#closenote")).toContainText("programs running: 1");
  await page.click("#closeyes");
  await expect.poll(serverOrder).toEqual([outside]);
  await expect(tab(other,outside)).toHaveClass(/active/);
  await expect(page.locator("#tabs .tab")).toHaveCount(0);
});

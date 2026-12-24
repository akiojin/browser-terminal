// The list of the open tabs, filtered (Issue #182; BT-009 FR-30), and the
// same filter over the past sessions.
//
// The "shell" is a Node program that says the bytes it is sent (a profile
// of the config). Against the Rust server built in rust/ (`cargo build`;
// BT_E2E_SERVER names another binary).
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const AUTH = { Authorization: `Bearer ${TOKEN}` };
let server, tmp, base, cfg, program, work;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}
const toml = (s) => JSON.stringify(s); // (a JSON string is a TOML basic string)

async function start() {
  server = spawn(program, ["--config", cfg], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore" });
  const deadline = Date.now() + 20000;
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
  if (!server) return;
  // (One that has ended already says "exit" no more: it is not waited for.)
  if (server.exitCode === null && server.signalCode === null) {
    const gone = new Promise((r) => server.once("exit", r));
    server.kill();
    await gone;
  }
  server = null;
}

test.beforeAll(async () => {
  // (The filter looks in the directory too: a digit in its random name would
  // match the number that a test looks for.)
  do {
    if (tmp) fs.rmdirSync(tmp);
    tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-tabfind-"));
  } while (/\d/.test(path.basename(tmp).replace("bt-e2e-tabfind-", "")));
  const bytes = path.join(tmp, "bytes.js");
  fs.writeFileSync(bytes, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
process.stdout.write("READY " + process.argv[2] + "\\r\\n");
process.stdin.on("data", (d) => process.stdout.write("GOT " + Buffer.from(d).toString("hex") + "\\r\\n"));
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "one"
program = ${toml(process.execPath)}
args = [${toml(bytes)}, "one"]

[[profiles]]
name = "two"
program = ${toml(process.execPath)}
args = [${toml(bytes)}, "two"]

[[profiles]]
name = "three"
program = ${toml(process.execPath)}
args = [${toml(bytes)}, "three"]
`);
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  base = `http://127.0.0.1:${port}`;
  await start();
});
test.afterAll(async () => {
  await stop();
  await new Promise((r) => setTimeout(r, 300));
  try { fs.rmSync(tmp, { recursive: true, force: true }); } catch (e) { /* a shell may still hold it */ }
});

test.afterEach(async () => {
  const list = await (await fetch(`${base}/sessions`, { headers: AUTH })).json();
  for (const s of list) await fetch(`${base}/sessions/${s.id}`, { method: "DELETE", headers: AUTH });
});

const sessions = async () => (await fetch(`${base}/sessions`, { headers: AUTH })).json();
const api = (method, url, body) => fetch(`${base}${url}`, { method, headers: { ...AUTH, "Content-Type": "application/json" }, body: body === undefined ? undefined : JSON.stringify(body) });
const allText = (page) => page.evaluate(() => term.scrollbackText() + "\n" + term.screenText());
const transcript = async (id) => (await (await fetch(`${base}/api/transcript?session=${id}&since=0`, { headers: AUTH })).json()).text;

// Three tabs, the page on the first.
const open = async (page) => {
  const ids = [];
  for (const profile of ["one", "two", "three"]) ids.push((await (await api("POST", "/api/sessions", { profile })).json()).id);
  await page.goto(`${base}/?token=${TOKEN}&session=${ids[0]}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY one");
  await expect(page.locator("#tabs .tab")).toHaveCount(3);
  return ids;
};
const active = (page) => page.locator("#tabs .tab.active").getAttribute("data-id");

const labelOf = async (id) => {
  const open = await (await fetch(`${base}/sessions`, { headers: AUTH })).json();
  const past = (await (await fetch(`${base}/past-sessions`, { headers: AUTH })).json()).sessions || [];
  return open.concat(past).find((s) => s.id === id).name;
};
const picks = (page) => page.locator("#tabslist .tpick");
const pickedId = (page) => page.locator('#tabslist .tpick[aria-selected="true"]').getAttribute("data-id");

test("the Tabs button lists the open tabs; a filter narrows them and Enter goes to the one chosen", async ({ page }) => {
  const ids = await open(page);
  await page.locator("#alltabs").click();
  await expect(page.locator("#tabsdlg")).toBeVisible();
  await expect(page.locator("#tabsq")).toBeFocused();
  await expect(picks(page)).toHaveCount(3);
  expect(await picks(page).evaluateAll((els) => els.map((el) => el.dataset.id))).toEqual(ids);
  // The tab that is shown is the one chosen at first, and is marked.
  expect(await pickedId(page)).toBe(ids[0]);
  await expect(picks(page).nth(0)).toContainText("shown");
  await expect(picks(page).nth(1)).toContainText(await labelOf(ids[1]));
  await expect(picks(page).nth(1)).toContainText("two"); // (its profile)
  await page.screenshot({ path: test.info().outputPath("tabs-dialog.png") });
  // By the profile's name.
  await page.keyboard.type("TWO");
  await expect(picks(page)).toHaveCount(1);
  expect(await pickedId(page)).toBe(ids[1]);
  await page.keyboard.press("Enter");
  await expect(page.locator("#tabsdlg")).toBeHidden();
  await expect.poll(() => active(page)).toBe(ids[1]);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY two");
  await expect(page.locator("#ime")).toBeFocused();
  // What was typed into the field did not go to a program.
  for (const id of ids) expect(await transcript(id), id).not.toContain("GOT ");
});

test("Alt+Shift+F opens the list; Up and Down choose, a click goes, Esc leaves the tab as it was", async ({ page }) => {
  const ids = await open(page);
  await page.keyboard.press("Alt+Shift+F");
  await expect(page.locator("#tabsdlg")).toBeVisible();
  await expect(page.locator("#tabsq")).toBeFocused();
  await page.keyboard.press("ArrowDown");
  expect(await pickedId(page)).toBe(ids[1]);
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("ArrowDown");
  expect(await pickedId(page), "round the end").toBe(ids[0]);
  await page.keyboard.press("ArrowUp");
  expect(await pickedId(page), "and round the start").toBe(ids[2]);
  expect(await page.locator("#tabsq").getAttribute("aria-activedescendant")).toBe("tpick-" + ids[2]);
  // By the number; two words must both be there.
  // (The labels go on counting over the tests: ask the server for them.)
  const number = (await labelOf(ids[2])).replace("shell-", "");
  await page.locator("#tabsq").fill("shell " + number);
  await expect(picks(page)).toHaveCount(1);
  expect(await pickedId(page)).toBe(ids[2]);
  await page.locator("#tabsq").fill("three nosuchword");
  await expect(picks(page)).toHaveCount(0);
  await expect(page.locator("#tabslist")).toContainText("No tab matches.");
  await page.keyboard.press("Enter"); // (nothing is chosen: nothing happens)
  await expect(page.locator("#tabsdlg")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.locator("#tabsdlg")).toBeHidden();
  expect(await active(page)).toBe(ids[0]);
  await expect(page.locator("#ime")).toBeFocused();
  // The program did not get the key (ESC F).
  expect(await transcript(ids[0])).not.toContain("GOT 1b46");
  // A click on a row goes to its tab. The field is empty again.
  await page.keyboard.press("Alt+Shift+F");
  await expect(page.locator("#tabsq")).toHaveValue("");
  await expect(picks(page)).toHaveCount(3);
  await picks(page).nth(2).click();
  await expect(page.locator("#tabsdlg")).toBeHidden();
  await expect.poll(() => active(page)).toBe(ids[2]);
});

test("the past sessions have the same filter", async ({ page }) => {
  const ids = await open(page);
  // (Something goes into the two that are closed: a session nothing was
  // typed into is not kept — BT-003 FR-82.)
  for (const id of [ids[1], ids[2]]) expect((await api("POST", "/api/exec", { session: id, expected_session: id, expected_name: await labelOf(id), command: "x" })).status).toBe(200);
  await page.locator(`#tabs .tab[data-id="${ids[1]}"] .tclose`).click();
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  await page.locator(`#tabs .tab[data-id="${ids[2]}"] .tclose`).click();
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await page.locator("#more").click();
  await page.locator("#past").click();
  await expect(page.locator("#tabsdlg")).toBeVisible();
  const rows = page.locator("#pastlist .prow");
  await expect(rows).toHaveCount(2);
  await page.locator("#tabsq").fill(await labelOf(ids[2]));
  await expect(rows).toHaveCount(1);
  await expect(rows.first()).toHaveAttribute("data-id", ids[2]);
  await page.screenshot({ path: test.info().outputPath("past-filtered.png") });
  await page.locator("#tabsq").fill("no such thing");
  await expect(rows).toHaveCount(0);
  await expect(page.locator("#pastlist")).toContainText("No past session matches.");
  await page.locator("#tabsq").fill("");
  await expect(rows).toHaveCount(2);
  // Reopening from a filtered list works as it did.
  await page.locator("#tabsq").fill((await labelOf(ids[1])).toUpperCase());
  await expect(rows).toHaveCount(1);
  await rows.first().locator(".pname").click();
  await expect(page.locator("#tabsdlg")).toBeHidden();
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  // Opened again, the field is empty.
  await page.locator("#more").click();
  await page.locator("#past").click();
  await expect(page.locator("#tabsq")).toHaveValue("");
  await expect(rows).toHaveCount(1);
});
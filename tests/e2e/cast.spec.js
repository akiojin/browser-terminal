// Typing into several tabs at once (Issue #191; BT-006 FR-11 item 17, BT-009 FR-39).
//
// The tabs' "shell" is a Node program that says what it was sent (a profile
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
let server, tmp, base, cfg, program;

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
  tmp = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-cast-")));
  const echo = path.join(tmp, "echo.js");
  fs.writeFileSync(echo, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
process.stdout.write("READY\\r\\n");
// (Numbered: a console that draws its screen again — after a resize — says a line twice.)
let n = 0;
process.stdin.on("data", (d) => process.stdout.write("GOT " + (++n) + " " + Buffer.from(d).toString("hex") + "\\r\\n"));
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "echo"
program = ${toml(process.execPath)}
args = [${toml(echo)}]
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


const tab = (page, id) => page.locator(`#tabs .tab[data-id="${id}"]`);
const chip = (page, id) => page.locator(`#tabs .tgroup[data-group="${id}"]`);
const menu = (page, item) => page.locator(`#tabmenu [data-item="${item}"]`);
// What the program of a session was sent, as one string of hex (however the
// bytes were cut on their way; a line the console drew again counts once).
const got = async (id) => {
  const by = new Map();
  for (const m of (await transcript(id)).matchAll(/GOT (\d+) ([0-9a-f]+)/g)) by.set(Number(m[1]), m[2]);
  return Array.from(by.keys()).sort((x, y) => x - y).map((n) => by.get(n)).join("");
};
async function make(n) {
  const made = [];
  for (let i = 0; i < n; i++) made.push(await (await api("POST", "/api/sessions", { profile: "echo" })).json());
  for (const s of made) await expect.poll(() => transcript(s.id), { timeout: 30000 }).toContain("READY");
  return made;
}
async function open(page, id, n) {
  await page.goto(`${base}/?token=${TOKEN}&session=${id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  await expect(page.locator("#tabs .tab")).toHaveCount(n);
}
async function pick(page, el, item) {
  await el.click({ button: "right" });
  await expect(page.locator("#tabmenu")).toBeVisible();
  await menu(page, item).click();
  await expect(page.locator("#tabmenu")).toBeHidden();
}
async function type(page, text) {
  await page.locator("#ime").focus();
  await page.waitForTimeout(1000); // (after a switch the page holds keys back for a moment)
  await page.keyboard.type(text);
}

test("what is typed in a marked tab goes to all the marked tabs, and the page says so all the while", async ({ page }) => {
  const [a, b, c] = await make(3);
  await open(page, a.id, 3);
  const bar = page.locator("#castbar");
  await expect(bar).toBeHidden();
  // One other tab is marked: nothing goes to it yet, and the bar says so.
  await tab(page, b.id).click({ button: "right" });
  await expect(menu(page, "cast")).toHaveText("Type into this tab too");
  await page.keyboard.press("Escape");
  await pick(page, tab(page, b.id), "cast");
  await expect(bar).toBeVisible();
  await expect(page.locator("#casttext")).toHaveText("Typing into this tab only (1 other tab is marked)");
  await expect(bar).not.toHaveClass(/\bon\b/);
  await expect(tab(page, b.id)).toHaveClass(/\bcast\b/);
  await type(page, "p");
  await expect.poll(() => got(a.id)).toBe("70");
  // The shown tab is marked too: it is on — the bar, the frame of the terminal, the tabs.
  await pick(page, tab(page, a.id), "cast");
  await expect(page.locator("#casttext")).toHaveText(`Typing into 2 tabs: ${a.name}, ${b.name}`);
  await expect(bar).toHaveClass(/\bon\b/);
  await expect(page.locator("#termwrap")).toHaveClass(/casting/);
  await expect(tab(page, a.id)).toHaveClass(/\bcast\b/);
  await expect(tab(page, c.id)).not.toHaveClass(/\bcast\b/);
  await expect(tab(page, b.id)).toHaveAttribute("title", /typed into together/);
  await page.screenshot({ path: test.info().outputPath("casting.png") });
  // Keys, text and the toolbar's Ctrl-C go to both; the third tab gets nothing.
  await type(page, "xy");
  await page.keyboard.press("Enter");
  await page.locator("#more").click(); // (the button is in the "⋯" menu: BT-009 FR-36)
  await page.locator("#ctrlc").click();
  await expect.poll(() => got(a.id)).toBe("7078790d03");
  await expect.poll(() => got(b.id)).toBe("78790d03");
  expect(await got(c.id)).toBe("");
  // The menu takes the mark away again.
  await tab(page, b.id).click({ button: "right" });
  await expect(menu(page, "cast")).toHaveText("Stop typing into this tab");
  await page.keyboard.press("Escape");
  // A tab outside the set is shown: what is typed there goes to it alone, and the bar says that.
  await tab(page, c.id).click();
  await expect(tab(page, c.id)).toHaveClass(/active/);
  await expect(page.locator("#casttext")).toHaveText("Typing into this tab only (2 other tabs are typed into together)");
  await expect(bar).not.toHaveClass(/\bon\b/);
  await expect(page.locator("#termwrap")).not.toHaveClass(/casting/);
  await type(page, "q");
  await expect.poll(() => got(c.id)).toBe("71");
  // Stop: no tab is marked, the bar goes; what is typed goes to the shown tab alone.
  await page.locator("#caststop").click();
  await expect(bar).toBeHidden();
  await expect(page.locator("#tabs .tab.cast")).toHaveCount(0);
  await tab(page, a.id).click();
  await expect(tab(page, a.id)).toHaveClass(/active/);
  await type(page, "z");
  await expect.poll(() => got(a.id)).toBe("7078790d037a");
  await page.waitForTimeout(500);
  expect(await got(b.id)).toBe("78790d03");
  expect(await got(c.id)).toBe("71");
});

test("a group is marked whole from its label; a tab that is closed is of the set no more", async ({ page }) => {
  const [a, b, c] = await make(3);
  const g = await (await api("POST", "/groups", { sessions: [a.id, b.id], name: "pair" })).json();
  await open(page, a.id, 3);
  await pick(page, chip(page, g.id), "cast");
  await expect(page.locator("#casttext")).toHaveText(`Typing into 2 tabs: ${a.name}, ${b.name}`);
  await expect(page.locator("#tabs .tab.cast")).toHaveCount(2);
  await chip(page, g.id).click({ button: "right" });
  await expect(menu(page, "cast")).toHaveText("Stop typing into the group");
  await page.keyboard.press("Escape");
  await type(page, "k");
  await expect.poll(() => got(a.id)).toBe("6b");
  await expect.poll(() => got(b.id)).toBe("6b");
  expect(await got(c.id)).toBe("");
  // The other tab is closed (elsewhere): the bar says that the shown tab is alone.
  expect((await api("DELETE", `/sessions/${b.id}`)).status).toBe(200);
  await expect(page.locator("#tabs .tab")).toHaveCount(2, { timeout: 15000 });
  await expect(page.locator("#casttext")).toHaveText("Typing into this tab only (no other tab is marked yet)");
  await expect(page.locator("#castbar")).not.toHaveClass(/\bon\b/);
  // The group's item takes the marks away.
  await pick(page, chip(page, g.id), "cast");
  await expect(page.locator("#castbar")).toBeHidden();
});

test("the server gives input to the sessions it names too, and to no session that is not there", async ({ page }) => {
  const [a, b, c] = await make(3);
  await open(page, a.id, 3);
  // A connection of its own to the first session, as a page has one.
  const hello = await page.evaluate(({ id, token, also }) => new Promise((resolve, reject) => {
    const sock = new WebSocket("ws://" + location.host + "/ws?session=" + id + "&token=" + token);
    sock.onerror = () => reject(new Error("no connection"));
    sock.onmessage = (ev) => {
      if (typeof ev.data !== "string" || !ev.data.startsWith("{")) return;
      const msg = JSON.parse(ev.data);
      if (msg.type !== "session") return;
      sock.send(JSON.stringify({ type: "input", data: "m", also }));
      sock.send(JSON.stringify({ type: "input", data: "n" }));
      setTimeout(() => { sock.close(); resolve(msg); }, 500);
    };
  }), { id: a.id, token: TOKEN, also: ["no-such-session", c.id, a.id, c.id] });
  expect(hello.cast).toBe(true);
  // (The session of the connection gets it once, though it is named too.)
  await expect.poll(() => got(a.id)).toBe("6d6e");
  await expect.poll(() => got(c.id)).toBe("6d");
  await page.waitForTimeout(300);
  expect(await got(b.id)).toBe("");
});

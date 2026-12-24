// New output, for screen readers (Issue #195; BT-009 FR-42), in a real
// browser: what the page puts into the region a screen reader reads out
// (#said, a log that is not seen). The "shell" is a Node script that echoes
// what is typed and answers a few commands, so the output is known.
//
// In CI by the workflow Page E2E (as the other browser tests); by hand,
//   npx playwright test tests/e2e/announce.spec.js
// after `cargo build` in rust/.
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
  tmp = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-say-")));
  const shell = path.join(tmp, "shell.js");
  fs.writeFileSync(shell, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
const out = (s) => process.stdout.write(s);
let line = "", full = false;
out("READY\\r\\n> ");
process.stdin.on("data", (d) => {
  for (const ch of d.toString()) {
    if (full) { // a full-screen program: q leaves it
      if (ch === "q") { full = false; out("\\x1b[?1049lback\\r\\n> "); } else out(ch);
      continue;
    }
    if (ch !== "\\r") { line += ch; out(ch); continue; }
    const cmd = line; line = "";
    out("\\r\\n");
    if (cmd === "go") out("alpha\\r\\nbeta\\r\\n");
    else if (cmd === "many") { let s = ""; for (let i = 1; i <= 100; i++) s += "line " + i + "\\r\\n"; out(s); }
    else if (cmd === "wrap") out("w".repeat(process.stdout.columns + 10) + "\\r\\n");
    else if (cmd === "clear") out("\\x1b[2J\\x1b[H");
    else if (cmd === "tui") { full = true; out("\\x1b[?1049h\\x1b[2J\\x1b[2;2Hinside the program"); continue; }
    out("> ");
  }
});
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = false\napi_enabled = true\n
[[profiles]]
name = "echo"
program = ${toml(process.execPath)}
args = [${toml(shell)}]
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

// A new tab whose program has said READY. (A page that attaches before that
// gets it as new output, and rightly has it read out. The console of
// Windows moves the cursor over the prompt's space instead of printing it.)
async function started() {
  const info = await (await api("POST", "/api/sessions", { profile: "echo" })).json();
  await expect.poll(async () => (await (await api("GET", `/api/transcript?session=${info.id}&since=0`)).json()).text, { timeout: 30000 }).toMatch(/READY\s*\n>/);
  return info;
}
const tab = (page, id) => page.locator(`#tabs .tab[data-id="${id}"]`);
// What was given to the screen reader, line by line.
const said = (page) => page.locator("#said > div").allInnerTexts().catch(() => []).then(() => page.evaluate(() => [...document.querySelectorAll("#said > div")].map((d) => d.textContent)));
async function opened(page) {
  const info = await started();
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  await page.waitForTimeout(1000); // (keys are held for a moment after a tab comes on show)
  return info;
}
async function type(page, text) {
  await page.keyboard.type(text);
  await page.keyboard.press("Enter");
}

test("new output is given to the screen reader line by line; what is typed and what a replay brings are not", async ({ page }) => {
  await opened(page);
  // The region: a log, read politely, not seen; the screen has a name.
  const region = page.locator("#said");
  await expect(region).toHaveAttribute("role", "log");
  await expect(region).toHaveAttribute("aria-live", "polite");
  expect(await region.evaluate((el) => { const b = el.getBoundingClientRect(); return b.width <= 1 && b.height <= 1; })).toBe(true);
  await expect(page.locator("#term")).toHaveAttribute("role", "region");
  await expect(page.locator("#term")).toHaveAttribute("aria-label", "Terminal screen");
  // What was there when the page opened is not read out.
  await page.waitForTimeout(700);
  expect(await said(page)).toEqual([]);
  // Typing: nothing. The command's output, and the prompt after it: said.
  await page.keyboard.type("go");
  await page.waitForTimeout(700);
  expect(await said(page)).toEqual([]);
  await page.keyboard.press("Enter");
  await expect.poll(() => said(page)).toEqual(["alpha", "beta", ">"]);
  // A wrapped line is one line.
  await type(page, "wrap");
  const cols = await page.evaluate(() => term.cols);
  await expect.poll(() => said(page)).toEqual(["alpha", "beta", ">", "w".repeat(cols + 10), ">"]);
  // It is not on the screen, and not in what is copied.
  expect(await page.evaluate(() => { const sel = window.getSelection(); sel.selectAllChildren(document.getElementById("termwrap")); const s = String(sel); sel.removeAllRanges(); return s; })).not.toContain("alpha\nbeta\n>\n");
});

test("of much output, how much and its last lines; after a clear, what the screen holds", async ({ page }) => {
  await opened(page);
  await type(page, "many");
  await expect.poll(() => said(page)).toEqual(["101 lines of output. The last ones:", "line 97", "line 98", "line 99", "line 100", ">"]);
  await type(page, "clear");
  await expect.poll(async () => (await said(page)).slice(6)).toEqual([">"]);
});

test("a full-screen program is said once and not read out; what comes after it is", async ({ page }) => {
  await opened(page);
  await type(page, "tui");
  await expect.poll(() => said(page)).toEqual(["A full-screen program is on the screen. Its output is not read out."]);
  await page.keyboard.type("xyz");
  await expect.poll(() => allText(page)).toContain("inside the programxyz");
  await page.waitForTimeout(700);
  expect((await said(page)).length).toBe(1);
  await page.keyboard.type("q");
  await expect.poll(async () => (await said(page)).slice(1)).toEqual(["back", ">"]);
  // And again.
  await type(page, "tui");
  await expect.poll(async () => (await said(page)).length).toBe(4);
});

test("another tab's output is not read out, and a tab that comes on show is not read from its start", async ({ page }) => {
  const one = await opened(page);
  const two = await started();
  await type(page, "go");
  await expect.poll(() => said(page)).toEqual(["alpha", "beta", ">"]);
  // The other tab gets output meanwhile.
  await api("POST", "/api/exec", { session: two.id, expected_session: two.id, expected_name: two.user_name ?? two.name, command: "go" });
  await page.waitForTimeout(1000);
  expect(await said(page)).toEqual(["alpha", "beta", ">"]);
  // It comes on show: what it holds is not read out; what comes then is.
  await expect(tab(page, two.id)).toBeVisible({ timeout: 10000 });
  await tab(page, two.id).click();
  await expect.poll(() => allText(page), { timeout: 15000 }).toContain("alpha");
  await page.waitForTimeout(1200);
  expect(await said(page)).toEqual(["alpha", "beta", ">"]);
  await type(page, "go");
  await expect.poll(() => said(page)).toEqual(["alpha", "beta", ">", "alpha", "beta", ">"]);
  expect(one.id).not.toBe(two.id);
});

test("the setting turns it off and on, and is kept", async ({ page }) => {
  const info = await opened(page);
  await type(page, "go");
  await expect.poll(() => said(page)).toEqual(["alpha", "beta", ">"]);
  await page.locator("#settings").click();
  const sw = page.locator("#sayout");
  await expect(sw).toHaveAttribute("aria-checked", "true");
  await sw.click();
  await expect(sw).toHaveAttribute("aria-checked", "false");
  await expect(sw).toHaveText("Off");
  expect(await said(page)).toEqual([]);
  await page.keyboard.press("Escape");
  await page.locator("#termwrap").click();
  await page.waitForTimeout(1000);
  await type(page, "go");
  await expect.poll(() => allText(page)).toMatch(/alpha[\s\S]*alpha/);
  await page.waitForTimeout(700);
  expect(await said(page)).toEqual([]);
  // Kept by this browser.
  // (Opened again: the page takes the token out of its address, a reload has none.)
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page).catch(() => ""), { timeout: 30000 }).toContain("READY");
  await page.waitForTimeout(1000);
  await page.locator("#settings").click();
  await expect(page.locator("#sayout")).toHaveAttribute("aria-checked", "false");
  await page.locator("#sayout").click();
  await expect(page.locator("#sayout")).toHaveAttribute("aria-checked", "true");
  await page.keyboard.press("Escape");
  await page.locator("#termwrap").click();
  await page.waitForTimeout(1000);
  await type(page, "go");
  await expect.poll(() => said(page)).toEqual(["alpha", "beta", ">"]);
});

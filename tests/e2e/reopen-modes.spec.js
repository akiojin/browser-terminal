// What a dead program asked the terminal to send is off in the shell that
// follows it (Issue #247), in a real browser against the Rust server
// (built in rust/: `cargo build`; BT_E2E_SERVER names another binary):
//  - a past session whose program had asked for mouse reports is
//    reopened: moving the pointer sends nothing, and no digits appear;
//  - a program started in the reopened session that asks for mouse
//    reports gets them, as before;
//  - the same after a restart of the server, for a session that was open.
//
// The program is the one of mouse.spec.js: it sets the modes it is started
// with and appends every chunk of input it gets to a file. Here it is
// never told to quit — its shell is ended under it, with the modes on.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const auth = { Authorization: `Bearer ${TOKEN}` };
let server, tmp, base, cfg, app, log;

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
      const res = await fetch(`${base}/sessions`, { headers: auth });
      if (res.ok) break;
    } catch (e) { /* not listening yet */ }
    if (Date.now() > deadline) throw new Error("the server did not start");
    await new Promise((r) => setTimeout(r, 200));
  }
}

test.beforeAll(async () => {
  test.setTimeout(120000);
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-reopen-modes-"));
  app = path.join(tmp, "mouseapp.js").replace(/\\/g, "/");
  log = path.join(tmp, "mouse.log");
  fs.writeFileSync(app, `
const fs = require("fs");
const modes = process.argv.slice(2);              // e.g. 1003 1006
const out = (s) => process.stdout.write(s);
process.stdin.setRawMode(true);
process.stdin.resume();
out("\\x1b[?1049h\\x1b[2J\\x1b[1;1HMOUSEAPP " + modes.join("+"));
for (const m of modes) out("\\x1b[?" + m + "h");
out("\\x1b[7;1HREADY");
process.stdin.on("data", (d) => {
  fs.appendFileSync(${JSON.stringify(log)}, d.toString("latin1"));
});
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\n`);
  base = `http://127.0.0.1:${port}`;
  await start();
});

test.afterAll(async () => {
  if (server) server.kill();
  await new Promise((r) => setTimeout(r, 300));
  try { fs.rmSync(tmp, { recursive: true, force: true }); } catch (e) { /* a shell may still hold it */ }
});

test.afterEach(async () => {
  const list = await (await fetch(`${base}/sessions`, { headers: auth })).json();
  for (const s of list) await fetch(`${base}/sessions/${s.id}`, { method: "DELETE", headers: auth });
});

const screen = (page) => page.evaluate(() => term.screenText());
const everything = (page) => page.evaluate(() => term.scrollbackText() + "\n" + term.screenText());
const mouseModes = (page) => page.evaluate(() => [...term.mouseModes].sort().join(" "));
const got = () => (fs.existsSync(log) ? fs.readFileSync(log, "latin1") : "");
const clearLog = () => { try { fs.rmSync(log, { force: true }); } catch (e) { /* not there */ } };
// A mouse report as it looks when a shell echoes it: its tail, or all of it.
const REPORT = /\d+;\d+;\d+[Mm]/;

async function runApp(page, modes) {
  await page.waitForTimeout(1500); // the shell's line editor is up
  await page.keyboard.type(`node "${app}" ${modes.join(" ")}`);
  await page.keyboard.press("Enter");
  await expect.poll(() => screen(page), { timeout: 30000 }).toContain("READY");
  await expect.poll(() => mouseModes(page)).toBe([...modes].sort().join(" "));
}

// A new session with the program running in it, asking for these modes.
async function openWithApp(page, modes) {
  clearLog();
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await runApp(page, modes);
  return page.evaluate(() => sessionId);
}

// The pointer, moved over the terminal cell by cell.
async function moveAbout(page) {
  const box = await page.locator("#term").boundingBox();
  for (let i = 1; i <= 12; i++) await page.mouse.move(box.x + 20 + i * 23, box.y + 20 + i * 11);
  for (let i = 12; i >= 1; i--) await page.mouse.move(box.x + 40 + i * 17, box.y + 30 + i * 7);
}

// The shell that followed the program hears nothing of the pointer, and
// nothing that looks like a report is on the page. What is typed after the
// moves arrives behind anything the moves would have sent.
async function expectQuietShell(page) {
  expect(await mouseModes(page), "no mouse mode is on").toBe("");
  // (Focus reports and the like are not looked at here: the fresh shell may
  // ask for them itself, as ConPTY does. tests/term-core.test.js has them.)
  await page.waitForTimeout(1500); // the fresh shell's line editor is up
  await moveAbout(page);
  await page.keyboard.type("echo after-the-moves");
  await page.keyboard.press("Enter");
  await expect.poll(async () => (await everything(page)).split("\n").filter((l) => l.includes("after-the-moves")).length, { timeout: 20000 }).toBeGreaterThanOrEqual(2);
  const after = (await everything(page)).split(/session (?:reopened|restored after restart)/).pop();
  expect(after, "no mouse report was echoed").not.toMatch(REPORT);
  expect(await mouseModes(page)).toBe("");
}

test("a reopened past session whose program asked for mouse reports hears nothing of the pointer", async ({ page }) => {
  test.setTimeout(120000);
  const id = await openWithApp(page, [1003, 1006]);
  // The program hears the pointer now: that is what it asked for.
  await moveAbout(page);
  await expect.poll(got, { timeout: 5000 }).toMatch(/\x1b\[<35;\d+;\d+M/);

  // The tab is closed with the program running, and the session reopened.
  expect((await fetch(`${base}/sessions/${id}/close`, { method: "POST", headers: auth })).status).toBe(200);
  const past = (await (await fetch(`${base}/past-sessions`, { headers: auth })).json()).sessions;
  expect(past.map((s) => s.id)).toContain(id);
  const reopened = await (await fetch(`${base}/past-sessions/${id}/reopen`, { method: "POST", headers: auth })).json();
  clearLog();
  await page.goto(`${base}/?token=${TOKEN}&session=${reopened.id}`);
  await expect.poll(() => everything(page), { timeout: 30000 }).toContain("session reopened");
  // The program's last screen is kept in the history, as before.
  expect(await everything(page)).toContain("MOUSEAPP 1003+1006");
  await expectQuietShell(page);

  // A program that asks in the reopened session is heard, as before.
  clearLog();
  await runApp(page, [1002, 1006]);
  const box = await page.locator("#term").boundingBox();
  await page.mouse.move(box.x + 60, box.y + 60);
  await page.mouse.down();
  await page.mouse.move(box.x + 160, box.y + 90, { steps: 4 });
  await page.mouse.up();
  await expect.poll(got, { timeout: 5000 }).toMatch(/\x1b\[<0;\d+;\d+M[^]*\x1b\[<32;\d+;\d+M[^]*\x1b\[<0;\d+;\d+m/);
});

test("a session restored after a restart hears nothing of the pointer either", async ({ page }) => {
  test.setTimeout(180000);
  const id = await openWithApp(page, [1003, 1006]);
  // What the program printed is saved a moment after it was printed.
  await page.waitForTimeout(2500);
  const gone = new Promise((resolve) => server.once("exit", resolve));
  server.kill();
  await gone;
  await start();
  clearLog();
  await page.goto(`${base}/?token=${TOKEN}&session=${id}`);
  await expect.poll(() => everything(page), { timeout: 30000 }).toContain("session restored after restart");
  await expectQuietShell(page);
});

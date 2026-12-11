// A program sets the clipboard: OSC 52 (Issue #186; BT-009 FR-34).
//
// The "shell" is a Node program that writes an OSC 52 when it starts and
// when it is sent a key (a profile of the config). Against the Rust
// server built in rust/ (`cargo build`; BT_E2E_SERVER names another
// binary).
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
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-osc52-"));
  const copier = path.join(tmp, "copier.js");
  fs.writeFileSync(copier, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
const set = (text) => process.stdout.write("\\x1b]52;c;" + Buffer.from(text, "utf8").toString("base64") + "\\x07");
set("set at the start");
process.stdout.write("READY\\r\\n");
process.stdin.on("data", (d) => {
  const key = d.toString();
  if (key === "c") set("copied by the program \\u2713\\nsecond line");
  else if (key === "q") process.stdout.write("\\x1b]52;c;?\\x07");
  process.stdout.write("GOT " + Buffer.from(d).toString("hex") + "\\r\\n");
});
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "copier"
program = ${toml(process.execPath)}
args = [${toml(copier)}]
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

const clip = async (page) => (await page.evaluate(() => navigator.clipboard.readText())).replace(/\r\n/g, "\n"); // (Windows gives its own line ends back)
const setClip = (page, text) => page.evaluate((text) => navigator.clipboard.writeText(text), text);
const key = async (page, k) => { await page.locator("#ime").focus(); await page.waitForTimeout(1000); await page.keyboard.type(k); };

test("a program copies to the clipboard only after it was allowed, and never reads it; a replay copies nothing", async ({ page, context }) => {
  await context.grantPermissions(["clipboard-read", "clipboard-write"]);
  const info = await (await api("POST", "/api/sessions", { profile: "copier" })).json();
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  await page.locator("#term").click();
  await setClip(page, "mine");
  // Off, as it is at first: the program's text does not reach the clipboard, and the page says a program tried.
  await key(page, "c");
  await expect.poll(() => transcript(info.id), { timeout: 15000 }).toContain("GOT 63");
  await expect(page.locator("#prognote")).toContainText("tried to copy to the clipboard");
  await expect(page.locator("#prognote")).toContainText("Programs may copy");
  expect(await clip(page)).toBe("mine");
  // (Said once a tab: a second try says nothing new.)
  await page.evaluate(() => { document.getElementById("prognote").hidden = true; });
  await key(page, "c");
  await page.waitForTimeout(700);
  await expect(page.locator("#prognote")).toBeHidden();
  expect(await clip(page)).toBe("mine");
  // Turned on in the settings: kept by the browser.
  await page.locator("#settings").click();
  await expect(page.locator("#osc52")).toHaveAttribute("aria-checked", "false");
  await page.locator("#osc52").click();
  await expect(page.locator("#osc52")).toHaveAttribute("aria-checked", "true");
  await expect(page.locator("#osc52")).toHaveText("On");
  expect(await page.evaluate(() => localStorage.getItem("bt.osc52"))).toBe("on");
  await page.screenshot({ path: test.info().outputPath("settings-osc52.png") });
  await page.keyboard.press("Escape");
  // Now the program's text is on the clipboard, and the page says so.
  await key(page, "c");
  await expect.poll(() => clip(page), { timeout: 15000 }).toBe("copied by the program \u2713\nsecond line");
  await expect(page.locator("#prognote")).toHaveText("A program copied 35 characters to the clipboard.");
  // Asking for the clipboard is not answered: the program is sent nothing.
  await key(page, "q");
  await expect.poll(() => transcript(info.id), { timeout: 15000 }).toContain("GOT 71");
  await page.waitForTimeout(700);
  expect(await transcript(info.id)).not.toContain("GOT 1b5d");
  // Opened anew: the history holds the program's copies, and none of them is done again.
  await setClip(page, "kept");
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("GOT 71");
  await page.waitForTimeout(1200);
  await page.locator("#term").click();
  expect(await clip(page)).toBe("kept");
  await expect(page.locator("#prognote")).toBeHidden();
  // (It is still on: a copy of now is done.)
  await key(page, "c");
  await expect.poll(() => clip(page), { timeout: 15000 }).toBe("copied by the program \u2713\nsecond line");
  // Turned off again: nothing is copied.
  await page.locator("#settings").click();
  await page.locator("#osc52").click();
  await expect(page.locator("#osc52")).toHaveText("Off");
  await page.keyboard.press("Escape");
  await setClip(page, "mine again");
  await key(page, "c");
  await expect(page.locator("#prognote")).toContainText("tried to copy to the clipboard");
  expect(await clip(page)).toBe("mine again");
});
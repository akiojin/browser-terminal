// Terminal emulation that reaches the page's input and painting (Issue #179;
// BT-009 FR-27): the cursor's shape (DECSCUSR), focus reporting (?1004)
// and the application keypad.
//
// The "shell" is a Node program that asks for these and says the bytes it
// is sent (a profile of the config). Against the Rust server built in
// rust/ (`cargo build`; BT_E2E_SERVER names another binary).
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
  const gone = new Promise((r) => server.once("exit", r));
  server.kill();
  await gone;
  server = null;
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-emulation-"));
  // It asks for a steady underline, focus reports and the application
  // keypad; "z" turns the last two off again and asks for a blinking bar.
  const asks = path.join(tmp, "asks.js");
  fs.writeFileSync(asks, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
process.stdout.write("\\x1b[4 q\\x1b[?1004h\\x1b=READY\\r\\n");
process.stdin.on("data", (d) => {
  process.stdout.write("GOT " + Buffer.from(d).toString("hex") + "\\r\\n");
  if (d.toString() === "z") process.stdout.write("\\x1b[5 q\\x1b[?1004l\\x1b>PLAIN\\r\\n");
});
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "asks"
program = ${toml(process.execPath)}
args = [${toml(asks)}]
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

const open = async (page) => {
  const info = await (await api("POST", "/api/sessions", { profile: "asks" })).json();
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  return info;
};
const got = async (page) => (await allText(page)).split(/\r?\n/).filter((l) => l.startsWith("GOT ")).map((l) => l.slice(4).trim());
const keypad = (page, code, key) => page.evaluate(([code, key]) => {
  const e = new KeyboardEvent("keydown", { key, code, location: 3, bubbles: true, cancelable: true });
  document.getElementById("ime").dispatchEvent(e);
  return e.defaultPrevented;
}, [code, key]);

test("the cursor has the shape the program asks for", async ({ page }) => {
  await open(page);
  await expect(page.locator("#termwrap")).toHaveAttribute("data-cur", "underline steady");
  await page.locator("#ime").focus();
  const cur = () => page.locator("#term .cur").first().evaluate((el) => { const cs = getComputedStyle(el); return { bg: cs.backgroundColor, shadow: cs.boxShadow, animation: cs.animationName }; });
  const underline = await cur();
  expect(underline.bg).toBe("rgba(0, 0, 0, 0)");
  expect(underline.shadow).toMatch(/0px -2px 0px 0px inset/);
  expect(underline.animation).toBe("none");
  await page.screenshot({ path: test.info().outputPath("cursor-underline.png") });
  // A blinking bar.
  await page.keyboard.type("z");
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("PLAIN");
  await expect(page.locator("#termwrap")).toHaveAttribute("data-cur", "bar");
  const bar = await cur();
  expect(bar.animation).toBe("curblinkline");
  // (The shadow is the bar while it is on show; off, it is none.)
  expect(bar.shadow === "none" || /2px 0px 0px 0px inset/.test(bar.shadow)).toBe(true);
  // A reset: the block that blinks.
  await page.evaluate(() => { term.feed("\x1bc"); requestRender(); });
  await expect(page.locator("#termwrap")).toHaveAttribute("data-cur", "block");
  expect((await cur()).animation).toBe("curblink");
});

test("a program that asks is told when the window loses and gets the focus", async ({ page }) => {
  await open(page);
  await expect.poll(() => page.evaluate(() => term.focusReport)).toBe(true);
  await page.evaluate(() => window.dispatchEvent(new Event("blur")));
  await expect.poll(() => got(page), { timeout: 30000 }).toEqual(["1b5b4f"]);
  // (Told once for each change.)
  await page.evaluate(() => { window.dispatchEvent(new Event("blur")); window.dispatchEvent(new Event("focus")); window.dispatchEvent(new Event("focus")); });
  await expect.poll(() => got(page), { timeout: 30000 }).toEqual(["1b5b4f", "1b5b49"]);
  // No longer asked for: nothing is said.
  await page.locator("#ime").focus();
  await page.keyboard.type("z");
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("PLAIN");
  await page.evaluate(() => { window.dispatchEvent(new Event("blur")); window.dispatchEvent(new Event("focus")); });
  await page.keyboard.type("y");
  await expect.poll(() => got(page), { timeout: 30000 }).toEqual(["1b5b4f", "1b5b49", "7a", "79"]);
});

test("in the application keypad mode the keypad's keys send their own sequences", async ({ page }) => {
  await open(page);
  await expect.poll(() => page.evaluate(() => term.appKeypad)).toBe(true);
  expect(await keypad(page, "Numpad5", "5")).toBe(true);
  expect(await keypad(page, "NumpadEnter", "Enter")).toBe(true);
  expect(await keypad(page, "NumpadAdd", "+")).toBe(true);
  // (ESC O u, ESC O M, ESC O k.)
  await expect.poll(async () => (await got(page)).join(""), { timeout: 30000 }).toBe("1b4f751b4f4d1b4f6b");
  // With NumLock off the 8 is the up arrow, as on the main keyboard.
  expect(await keypad(page, "Numpad8", "ArrowUp")).toBe(true);
  await expect.poll(async () => (await got(page)).join(""), { timeout: 30000 }).toBe("1b4f751b4f4d1b4f6b1b5b41");
  // The mode is left: Enter on the keypad is Enter.
  await page.locator("#ime").focus();
  await page.keyboard.type("z");
  await expect.poll(() => page.evaluate(() => term.appKeypad), { timeout: 30000 }).toBe(false);
  expect(await keypad(page, "NumpadEnter", "Enter")).toBe(true);
  await expect.poll(async () => (await got(page)).join(""), { timeout: 30000 }).toBe("1b4f751b4f4d1b4f6b1b5b417a0d");
});
// The page's settings (Issue #180; BT-009 FR-28): a light theme for the
// whole page and the terminal, and the terminal's text size — kept in the
// browser.
//
// The "shell" is a Node program that writes coloured text and says the
// size it is given (a profile of the config). Against the Rust server
// built in rust/ (`cargo build`; BT_E2E_SERVER names another binary).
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
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-settings-"));
  const paints = path.join(tmp, "paints.js");
  fs.writeFileSync(paints, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
process.stdin.resume();
process.stdout.write("\\x1b[31mred\\x1b[0m \\x1b[33myellow\\x1b[0m \\x1b[97mwhite\\x1b[0m \\x1b[38;5;196mcube\\x1b[0m \\x1b[7mreversed\\x1b[0m plain READY\\r\\n");
process.stdout.on("resize", () => process.stdout.write("SIZE " + process.stdout.columns + "x" + process.stdout.rows + "\\r\\n"));
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "paints"
program = ${toml(process.execPath)}
args = [${toml(paints)}]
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
  const info = await (await api("POST", "/api/sessions", { profile: "paints" })).json();
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  return info;
};
const colorOf = (page, text) => page.locator("#term .trow span", { hasText: new RegExp("^" + text + " ?$") }).first().evaluate((el) => getComputedStyle(el).color);
const looks = (page) => page.evaluate(() => ({
  theme: document.documentElement.dataset.theme || "",
  ground: getComputedStyle(document.getElementById("termwrap")).backgroundColor,
  text: getComputedStyle(document.getElementById("term")).color,
  header: getComputedStyle(document.querySelector("header")).backgroundColor,
  button: getComputedStyle(document.getElementById("find")).color,
  asked: term.termBg + " " + term.termFg,
  stored: localStorage.getItem("bt.theme"),
}));

test("the light theme changes the whole page and the terminal, and is kept by the browser", async ({ page }) => {
  const info = await open(page);
  // As it always was: dark.
  const dark = await looks(page);
  expect([dark.theme, dark.ground, dark.text, dark.asked, dark.stored]).toEqual(["", "rgb(12, 15, 20)", "rgb(216, 222, 233)", "#0c0f14 #d8dee9", null]);
  expect(await colorOf(page, "red")).toBe("rgb(197, 15, 31)");
  // The panel: the theme on show is the one checked.
  await page.locator("#settings").click();
  await expect(page.locator("#setpanel")).toBeVisible();
  await expect(page.locator('#setpanel [data-theme-pick="dark"]')).toHaveAttribute("aria-checked", "true");
  await page.locator('#setpanel [data-theme-pick="light"]').click();
  await expect(page.locator('#setpanel [data-theme-pick="light"]')).toHaveAttribute("aria-checked", "true");
  const light = await looks(page);
  expect([light.theme, light.ground, light.text, light.asked, light.stored]).toEqual(["light", "rgb(255, 255, 255)", "rgb(31, 35, 40)", "#ffffff #1f2328", "light"]);
  expect(light.header).not.toBe(dark.header);
  await expect.poll(async () => (await looks(page)).button, { message: "the buttons too (their colour moves over a moment)" }).not.toBe(dark.button);
  // The terminal's named colours are the light theme's; a colour a program chose by number 196 is its own.
  await expect.poll(() => colorOf(page, "red")).toBe("rgb(207, 34, 46)"); // (painted at the next frame)
  expect(await colorOf(page, "yellow")).toBe("rgb(125, 78, 0)");
  expect(await colorOf(page, "white")).toBe("rgb(140, 149, 159)");
  expect(await colorOf(page, "cube")).toBe("rgb(255, 0, 0)");
  expect(await colorOf(page, "reversed")).toBe("rgb(255, 255, 255)");
  await page.screenshot({ path: test.info().outputPath("light-with-panel.png") });
  // Esc closes the panel; the keys are the terminal's again.
  await page.keyboard.press("Escape");
  await expect(page.locator("#setpanel")).toBeHidden();
  await page.screenshot({ path: test.info().outputPath("light.png") });
  // The screenshot the page makes is light too.
  const pixel = await page.evaluate(() => { const cv = screenToCanvas(); const d = cv.getContext("2d").getImageData(cv.width - 3, cv.height - 3, 1, 1).data; return [d[0], d[1], d[2]]; });
  expect(pixel).toEqual([255, 255, 255]);
  // Opened again: light from the first paint on.
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`); // (the page takes the token out of its address: opened anew, as a bookmark would)
  expect(await page.evaluate(() => document.documentElement.dataset.theme)).toBe("light");
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  expect((await looks(page)).ground).toBe("rgb(255, 255, 255)");
  expect(await colorOf(page, "red")).toBe("rgb(207, 34, 46)");
  // And back to dark.
  await page.locator("#settings").click();
  await page.locator('#setpanel [data-theme-pick="dark"]').click();
  const again = await looks(page);
  expect([again.theme, again.ground, again.asked, again.stored]).toEqual(["", "rgb(12, 15, 20)", "#0c0f14 #d8dee9", "dark"]);
  await expect.poll(() => colorOf(page, "red")).toBe("rgb(197, 15, 31)");
  // A click outside closes the panel.
  await page.locator("#termwrap").click({ position: { x: 300, y: 200 } });
  await expect(page.locator("#setpanel")).toBeHidden();
});

test("the text size changes the terminal's text only, the shell is told the new size, and the browser keeps it", async ({ page }) => {
  const info = await open(page);
  const sizes = () => page.evaluate(() => ({ font: getComputedStyle(document.getElementById("term")).fontSize, cols: term.cols, rows: term.rows,
    button: getComputedStyle(document.getElementById("find")).fontSize, stored: localStorage.getItem("bt.fontSize") }));
  const usual = await sizes();
  expect([usual.font, usual.stored]).toEqual(["14px", null]);
  await page.locator("#settings").click();
  await expect(page.locator("#fontnow")).toHaveText("14 px");
  await page.locator("#fontup").click();
  await page.locator("#fontup").click();
  await expect(page.locator("#fontnow")).toHaveText("18 px");
  const big = await sizes();
  expect([big.font, big.stored, big.button]).toEqual(["18px", "18", usual.button]);
  expect(big.cols).toBeLessThan(usual.cols);
  expect(big.rows).toBeLessThan(usual.rows);
  // The shell has the new size.
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain(`SIZE ${big.cols}x${big.rows}`);
  await page.screenshot({ path: test.info().outputPath("text-18.png") });
  // The largest: no further.
  await page.locator("#fontup").click();
  await expect(page.locator("#fontnow")).toHaveText("20 px");
  await expect(page.locator("#fontup")).toBeDisabled();
  // Opened again: the size is the one chosen.
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`); // (the page takes the token out of its address: opened anew, as a bookmark would)
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  expect((await sizes()).font).toBe("20px");
  // Down to the smallest.
  await page.locator("#settings").click();
  for (let i = 0; i < 5; i++) await page.locator("#fontdown").click();
  await expect(page.locator("#fontnow")).toHaveText("12 px");
  await expect(page.locator("#fontdown")).toBeDisabled();
  const small = await sizes();
  expect([small.font, small.stored]).toEqual(["12px", "12"]);
  expect(small.cols).toBeGreaterThan(usual.cols);
});

test("a value in the browser's storage that is no setting is the usual look", async ({ page }) => {
  await page.addInitScript(() => { try { localStorage.setItem("bt.theme", "pink"); localStorage.setItem("bt.fontSize", "999"); } catch (e) { /* */ } });
  await open(page);
  const seen = await page.evaluate(() => ({ theme: document.documentElement.dataset.theme || "", font: getComputedStyle(document.getElementById("term")).fontSize }));
  expect(seen).toEqual({ theme: "", font: "14px" });
  await page.locator("#settings").click();
  await expect(page.locator('#setpanel [data-theme-pick="dark"]')).toHaveAttribute("aria-checked", "true");
  await expect(page.locator("#fontnow")).toHaveText("14 px");
});

test("in the light theme the dialogs, the menus and the search are light too", async ({ page }) => {
  await page.addInitScript(() => { try { localStorage.setItem("bt.theme", "light"); } catch (e) { /* */ } });
  await open(page);
  // How light a colour is, 0 (black) to 1 (white); null: it has no colour of its own.
  const lightness = (selector) => page.evaluate((selector) => {
    const el = document.querySelector(selector);
    const m = /rgba?\((\d+), (\d+), (\d+)(?:, ([\d.]+))?\)/.exec(getComputedStyle(el).backgroundColor);
    return !m || m[4] === "0" ? null : (0.2126 * m[1] + 0.7152 * m[2] + 0.0722 * m[3]) / 255;
  }, selector);
  for (const selector of ["body", "header", "#termwrap", ".tabrow", "#tabs .tab.active"]) expect(await lightness(selector), selector).toBeGreaterThan(0.8);
  // The search.
  await page.locator("#find").click();
  await expect(page.locator("#findbar")).toBeVisible();
  await page.locator("#findq").fill("READY");
  expect(await lightness("#findbar")).toBeGreaterThan(0.8);
  expect(await lightness("#findq")).toBeGreaterThan(0.8);
  await page.screenshot({ path: test.info().outputPath("light-find.png") });
  await page.keyboard.press("Escape");
  // The menu of a tab, and the list of profiles.
  await page.locator("#tabs .tab.active").click({ button: "right" });
  await expect(page.locator("#tabmenu")).toBeVisible();
  expect(await lightness("#tabmenu")).toBeGreaterThan(0.8);
  await page.screenshot({ path: test.info().outputPath("light-tabmenu.png") });
  await page.keyboard.press("Escape");
  await page.locator("#newwith").click();
  await expect(page.locator("#profmenu")).toBeVisible();
  expect(await lightness("#profmenu")).toBeGreaterThan(0.8);
  await page.keyboard.press("Escape");
  // The past sessions: close the tab, open the dialog.
  await page.locator("#tabs .tab.active .tclose").click();
  await page.locator("#more").click();
  expect(await lightness("#moremenu")).toBeGreaterThan(0.8);
  await page.locator("#past").click();
  await expect(page.locator("#tabsdlg")).toBeVisible();
  expect(await lightness("#tabsdlg")).toBeGreaterThan(0.8);
  await page.screenshot({ path: test.info().outputPath("light-past.png") });
});
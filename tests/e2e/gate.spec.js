// The token gate (Issue #241; BT-006 FR-11 item 20): the page a browser
// gets until it has said the token. It looks like the product, in the
// theme the product's page is set to in this browser; it says why the
// token is asked for and where it is found on this machine — the tray's
// item, the command, the config file of this server by its real path —
// and never the token; it says when the token given was not the one.
//
// Against the Rust server built in rust/ (`cargo build`; BT_E2E_SERVER
// names another binary). BT_GATE_SHOTS=<dir> keeps a picture of the gate
// and of the page in each theme there.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
let server, tmp, base, cfg;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-gate-"));
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = false\n`);
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  // (With a relative --config: the gate says the path as it is on the machine.)
  server = spawn(program, ["--config", "config.toml"], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore" });
  base = `http://127.0.0.1:${port}`;
  const deadline = Date.now() + 20000;
  for (;;) {
    try {
      const res = await fetch(`${base}/version`, { headers: { Authorization: `Bearer ${TOKEN}` } });
      if (res.ok) break;
    } catch (e) { /* not listening yet */ }
    if (Date.now() > deadline) throw new Error("the server did not start");
    await new Promise((r) => setTimeout(r, 100));
  }
});

test.afterAll(async () => {
  if (server) server.kill();
  await new Promise((r) => setTimeout(r, 300));
  try { fs.rmSync(tmp, { recursive: true, force: true }); } catch (e) { /* in use */ }
});

const shots = process.env.BT_GATE_SHOTS;
const shot = async (page, name) => { if (shots) await page.screenshot({ path: path.join(shots, name) }); };
const colours = (page, selector) => page.evaluate((selector) => {
  const s = getComputedStyle(document.querySelector(selector));
  return { bg: s.backgroundColor, fg: s.color, font: s.fontFamily };
}, selector);

test("the gate says why, where the token is found here, and what was wrong — and no token", async ({ page }) => {
  const res = await page.goto(`${base}/?session=abc`);
  expect(res.status()).toBe(401);
  expect(await res.text()).not.toContain(TOKEN);

  // A card in the middle of the window.
  const card = page.locator("main");
  await expect(card).toBeVisible();
  const box = await card.boundingBox();
  const view = page.viewportSize();
  expect(Math.abs((box.x + box.width / 2) - view.width / 2)).toBeLessThan(2);
  expect(Math.abs((box.y + box.height / 2) - view.height / 2)).toBeLessThan(2);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("Access token required.");
  await expect(page.getByText("keeps other programs on this computer, and web pages, out of your terminal")).toBeVisible();

  // The field: focused, takes a paste, not completed by the browser.
  const field = page.locator("input[name=token]");
  await expect(field).toBeFocused();
  await expect(field).toHaveAttribute("autocomplete", "off");
  await expect(field).toHaveAttribute("type", "password");
  await page.evaluate(() => {
    const data = new DataTransfer();
    data.setData("text/plain", "pasted-text");
    document.activeElement.dispatchEvent(new ClipboardEvent("paste", { clipboardData: data, bubbles: true, cancelable: true }));
  });
  await page.keyboard.insertText("pasted-token");
  await expect(field).toHaveValue("pasted-token");
  // Shown and hidden again.
  await page.getByRole("button", { name: "Show" }).click();
  await expect(field).toHaveAttribute("type", "text");
  await expect(page.getByRole("button", { name: "Hide" })).toHaveAttribute("aria-pressed", "true");
  await page.getByRole("button", { name: "Hide" }).click();
  await expect(field).toHaveAttribute("type", "password");

  // Where the token is found: the config file of this server, by its
  // path on this machine (the server was started with a relative one);
  // the command where it works. (No tray in this test: not its item.)
  const where = page.locator(".where");
  await expect(where.getByRole("heading")).toHaveText("Where to find the token");
  await expect(where.locator("code.path")).toHaveText(fs.realpathSync(cfg));
  if (process.platform === "win32" || process.platform === "darwin") {
    await expect(where.getByText("browser-terminal copy-token")).toBeVisible();
  } else {
    await expect(where.getByText("copy-token")).toHaveCount(0);
  }
  await expect(where.getByText("Copy token")).toHaveCount(0);

  // A token that is not the one: said, the field is still there and
  // focused, and what was asked for is still carried.
  await expect(page.getByRole("alert")).toHaveCount(0);
  await field.fill("not-the-token");
  await page.getByRole("button", { name: "Open terminal" }).click();
  await expect(page.getByRole("alert")).toHaveText("That token did not match. Check it and try again.");
  await expect(page.locator("input[name=token]")).toBeFocused();
  await expect(page.locator("input[name=token]")).toHaveValue("");
  await expect(page.locator("input[name=token]")).toHaveAttribute("aria-invalid", "true");
  await expect(page.locator("input[name=next]")).toHaveValue("session=abc");
  expect(await page.content()).not.toContain("not-the-token");
  expect(await page.content()).not.toContain(TOKEN);
});

test("the gate is in the theme the page is set to, with the page's colours and type", async ({ browser }) => {
  for (const theme of ["dark", "light"]) {
    const context = await browser.newContext();
    const page = await context.newPage();
    // The product's page, in this theme (its settings are this browser's).
    await page.goto(`${base}/?token=${TOKEN}`);
    await expect(page.locator("#connection")).toBeVisible();
    await page.evaluate((theme) => localStorage.setItem("bt.theme", theme), theme);
    await page.reload();
    const product = { body: await colours(page, "body"), header: await colours(page, "header"), button: await colours(page, "#new") };
    await shot(page, `product-${theme}.png`);

    // The gate in the same browser (without what lets it in).
    await context.clearCookies();
    await page.goto(`${base}/`);
    await expect(page.locator("main")).toBeVisible();
    expect(await page.evaluate(() => document.documentElement.dataset.theme || "dark")).toBe(theme);
    const gate = { body: await colours(page, "body"), card: await colours(page, "main"), button: await colours(page, "button.open") };
    expect(gate.body).toEqual(product.body);
    expect(gate.card.bg).toBe(product.header.bg);
    expect({ bg: gate.button.bg, fg: gate.button.fg }).toEqual({ bg: product.button.bg, fg: product.button.fg });
    await shot(page, `gate-${theme}.png`);
    await page.locator("input[name=token]").fill("x");
    await page.getByRole("button", { name: "Open terminal" }).click();
    await expect(page.getByRole("alert")).toBeVisible();
    await shot(page, `gate-${theme}-refused.png`);
    await context.close();
  }
});

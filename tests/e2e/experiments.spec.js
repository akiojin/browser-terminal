// The experiments of Developer mode in the page (Issue #225; BT-005 FR-27,
// BT-006 FR-35): what belongs to one is in the page while it is on, and is
// not there at all while it is off — also in a page that is open when it is
// switched.
//
// The tray's items are picked through BT_DEBUG_TRAY_PICKS (a menu cannot be
// clicked from a test): the server has to be a debug build, as `cargo build`
// in rust/ makes it (BT_E2E_SERVER names another binary).
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const AUTH = { Authorization: `Bearer ${TOKEN}` };
let server, tmp, base, picks;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-experiments-"));
  const port = await freePort();
  const cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\n`);
  picks = path.join(tmp, "picks");
  fs.writeFileSync(picks, "");
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  base = `http://127.0.0.1:${port}`;
  server = spawn(program, ["--config", cfg], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1", BT_DEBUG_TRAY_PICKS: picks }, cwd: tmp, stdio: "ignore" });
  const deadline = Date.now() + 20000;
  for (;;) {
    try {
      const res = await fetch(`${base}/sessions`, { headers: AUTH });
      if (res.ok) break;
    } catch (e) { /* not listening yet */ }
    if (Date.now() > deadline) throw new Error("the server did not start");
    await new Promise((r) => setTimeout(r, 200));
  }
});
test.afterAll(async () => {
  if (server) server.kill();
  await new Promise((r) => setTimeout(r, 300));
  try { fs.rmSync(tmp, { recursive: true, force: true }); } catch (e) { /* a shell may still hold it */ }
});

const pick = (item) => fs.appendFileSync(picks, item + "\n");
const config = () => fs.readFileSync(path.join(tmp, "config.toml"), "utf8");
const open = async (page) => {
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#connection")).toContainText("connected — ");
  await page.locator("#settings").click();
  await expect(page.locator("#setpanel")).toBeVisible();
};

test("an experiment shows itself in the pages while it is on, and is not in them while it is off", async ({ page, context }) => {
  const sample = page.locator("#expsample");
  await open(page);
  await expect(sample).toHaveCount(0);

  // Developer mode alone shows nothing.
  pick("channel");
  await expect.poll(config).toContain('update_channel = "rc"');
  await page.waitForTimeout(500);
  await expect(sample).toHaveCount(0);

  // On: it comes up in the page that is open, as it is.
  pick("sample");
  await expect(sample).toBeVisible();
  await expect(sample).toHaveText("Sample experiment");
  await page.screenshot({ path: test.info().outputPath("sample-on.png") });

  // A page that is opened now has it from the start.
  const later = await context.newPage();
  await open(later);
  await expect(later.locator("#expsample")).toBeVisible();

  // Off by its own item: gone from both, not hidden.
  pick("sample");
  await expect(sample).toHaveCount(0);
  await expect(later.locator("#expsample")).toHaveCount(0);
  await expect(page.locator("#setpanel")).toBeVisible();

  // On again, and off with Developer mode.
  pick("sample");
  await expect(sample).toBeVisible();
  pick("channel");
  await expect(sample).toHaveCount(0);
  await expect(later.locator("#expsample")).toHaveCount(0);
});

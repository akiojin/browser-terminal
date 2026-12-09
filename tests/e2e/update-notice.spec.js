// The notice of an update that is about to be applied (Issue #129,
// BT-004 FR-23, FR-24).
//
// `update apply`, while something runs in a session, does not wait and
// does not refuse: it announces the update. Every open page is sent
// `{"type":"update-notice","version":…,"seconds":…}` — again every few
// seconds — and shows it: the version, the seconds left, what happens to
// the tabs, and a button that takes the update back. `update-cancelled`,
// or the update itself beginning, ends the notice.
//
// The messages are the server's; here they are handed to the page the way
// its socket hands them over (the server under test is not an installed
// copy and has no update to announce — the announcing itself is tested in
// rust/tests/update_e2e.rs).
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
let server, tmp, base;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-notice-"));
  const port = await freePort();
  const cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\n`);
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  server = spawn(program, ["--config", cfg], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore" });
  base = `http://127.0.0.1:${port}`;
  const deadline = Date.now() + 20000;
  for (;;) {
    try {
      const res = await fetch(`${base}/version`, { headers: { Authorization: `Bearer ${TOKEN}` } });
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

test("an announced update is shown with the time left, and its button asks the server to cancel it", async ({ page }) => {
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  const bar = page.locator("#updbar");
  await expect(bar).toBeHidden();

  // Announced.
  await page.evaluate(() => noteUpdateNotice({ type: "update-notice", version: "0.5.2", seconds: 30 }));
  await expect(bar).toBeVisible();
  await expect(page.locator("#updtext")).toContainText("Updating to v0.5.2 in 30 s");
  await expect(page.locator("#updtext")).toContainText("every open tab comes back");
  // The seconds in between are counted by the page.
  await expect(page.locator("#updtext")).toContainText(/in 2[0-8] s/, { timeout: 10000 });
  // Said again by the server: the page follows what it says.
  await page.evaluate(() => noteUpdateNotice({ type: "update-notice", version: "0.5.2", seconds: 12 }));
  await expect(page.locator("#updtext")).toContainText(/in 1[0-2] s/);
  // The terminal is as usable as before: nothing is frozen.
  await expect(page.locator("#tabs .tab.active")).toHaveCount(1);

  // The button asks the server — with the page's token — to take it back.
  const asked = page.waitForRequest((request) => new URL(request.url()).pathname === "/update/cancel");
  await page.locator("#updcancel").click();
  const request = await asked;
  expect(request.method()).toBe("POST");
  expect(new URL(request.url()).searchParams.get("token")).toBe(TOKEN);
  // The notice ends when the server says so, not before.
  await expect(bar).toBeVisible();
  await page.evaluate(() => noteUpdateNotice(null));
  await expect(bar).toBeHidden();

  // Something that is not a notice is not shown as one.
  await page.evaluate(() => noteUpdateNotice({ type: "update-notice", version: "0.5.2" }));
  await expect(bar).toBeHidden();
});

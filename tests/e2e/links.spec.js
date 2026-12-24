// Links (Issue #175; BT-009 FR-23): a URL on the screen, and text a
// program says is a link (OSC 8), can be opened from the page — with
// Ctrl+click, after the page has shown where it goes.
//
// The program prints its lines through a real PTY and then reads keys in
// raw mode ("m" makes it ask for the mouse). Against the Rust server built
// in rust/ (`cargo build`; BT_E2E_SERVER names another binary).
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
let server, tmp, base, reader;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-links-"));
  reader = path.join(tmp, "links.js").replace(/\\/g, "/");
  fs.writeFileSync(reader, `
const E = "\\x1b", ST = E + "\\\\";
const link = (url, text) => E + "]8;;" + url + ST + text + E + "]8;;" + ST;
process.stdin.setRawMode(true);
process.stdin.resume();
process.stdout.write("see https://example.com/docs/page, and more\\r\\n");
process.stdout.write("local: " + process.argv[2] + " end\\r\\n");
process.stdout.write("osc: " + link("https://real.example/target", "the docs") + " and " + link("https://real.example/other", "https://shown.example/") + " and " + link("file:///etc/passwd", "FILELINK") + "\\r\\n");
process.stdout.write("READY\\r\\n");
process.stdin.on("data", (d) => {
  if (d.length === 1 && d[0] === 0x6d) { process.stdout.write(E + "[?1000h" + E + "[?1006h" + "MOUSEON\\r\\n"); return; }
  if (d.length === 1 && d[0] === 4) process.exit(0); // Ctrl+D
});
`);  const port = await freePort();
  const cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = false\n`);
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

test.afterEach(async () => {
  const list = await (await fetch(`${base}/sessions`, { headers: { Authorization: `Bearer ${TOKEN}` } })).json();
  for (const s of list) await fetch(`${base}/sessions/${s.id}`, { method: "DELETE", headers: { Authorization: `Bearer ${TOKEN}` } });
});

const allText = (page) => page.evaluate(() => term.scrollbackText() + "\n" + term.screenText());

async function openWithProgram(page, real) {
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.waitForTimeout(1500); // the shell's line editor is up
  await page.keyboard.type(`node "${reader}" ${base}/version`);
  await page.keyboard.press("Enter");
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY\n");
  await page.waitForTimeout(300);
  // What the page opens is noted here, and nothing is opened.
  if (!real) await page.evaluate(() => { window.__opened = []; window.open = (...a) => { window.__opened.push(a); return null; }; });
}
const opened = (page) => page.evaluate(() => window.__opened);

// The middle of the cell `off` cells into the text `needle`, which is on
// the screen (in a line that begins with `line`).
async function cellOf(page, line, needle, off) {
  const at = await page.evaluate(([line, needle, off]) => {
    for (let y = term.rows - 1; y >= 0; y--) {
      const text = term.lineText(y);
      if (!text.startsWith(line)) continue;
      const x = text.indexOf(needle);
      if (x < 0) continue;
      const rect = document.getElementById("term").getBoundingClientRect();
      return { x: rect.left + termPadL + (x + off + 0.5) * charW, y: rect.top + termPadT + (y + 0.5) * lineH };
    }
    return null;
  }, [line, needle, off]);
  expect(at, `"${needle}" is on the screen`).not.toBeNull();
  return at;
}
const tip = (page) => page.locator("#linktip");

test("a URL on the screen: where it goes is shown under the pointer, and Ctrl+click opens it", async ({ page }) => {
  await openWithProgram(page);
  const on = await cellOf(page, "see ", "https://example.com", 10);
  // Under the pointer: underlined, and the destination — without the comma behind it.
  await page.mouse.move(on.x, on.y);
  await expect(tip(page)).toBeVisible();
  await expect(tip(page).locator(".lurl")).toHaveText("https://example.com/docs/page");
  await expect(tip(page).locator(".lhow")).toHaveText(/^(Ctrl|\u2318)\+click to open$/);
  await expect(page.locator("#linkmarks .lmark")).toHaveCount(1);
  const mark = await page.locator("#linkmarks .lmark").boundingBox();
  const cw = await page.evaluate(() => charW);
  expect(Math.round(mark.width / cw), "the underline is as long as the URL").toBe("https://example.com/docs/page".length);
  await page.screenshot({ path: test.info().outputPath("link-tip.png") });
  // The rows are as they were: the link is laid over them.
  expect(await page.locator("#term a").count()).toBe(0);
  // A click without the key opens nothing.
  await page.mouse.click(on.x, on.y);
  await page.waitForTimeout(200);
  expect(await opened(page)).toEqual([]);
  // Beside the URL there is no link.
  const beside = await cellOf(page, "see ", "see", 1);
  await page.mouse.move(beside.x, beside.y);
  await expect(tip(page)).toBeHidden();
  await expect(page.locator("#linkmarks .lmark")).toHaveCount(0);
  await page.keyboard.down("ControlOrMeta");
  await page.mouse.click(beside.x, beside.y);
  expect(await opened(page)).toEqual([]);
  // With the key the pointer says so, and the click opens it: a new tab that knows nothing of this page.
  await page.mouse.move(on.x, on.y);
  await expect(page.locator("#termwrap")).toHaveClass(/linkgo/);
  await page.mouse.click(on.x, on.y);
  await page.keyboard.up("ControlOrMeta");
  expect(await opened(page)).toEqual([["https://example.com/docs/page", "_blank", "noopener,noreferrer"]]);
  await expect(page.locator("#termwrap")).not.toHaveClass(/linkgo/);
  // A drag that only ends on the link opens nothing.
  await page.keyboard.down("ControlOrMeta");
  await page.mouse.move(beside.x, beside.y);
  await page.mouse.down();
  await page.mouse.move(on.x, on.y, { steps: 4 });
  await page.mouse.up();
  await page.keyboard.up("ControlOrMeta");
  expect((await opened(page)).length).toBe(1);
  // The pointer leaves the terminal: nothing is shown.
  await page.mouse.move(on.x, on.y);
  await expect(tip(page)).toBeVisible();
  await page.mouse.move(on.x, 5);
  await expect(tip(page)).toBeHidden();
});

test("Ctrl+click really opens the URL in another tab, which has no way back to this page", async ({ page, context }) => {
  await openWithProgram(page, true);
  const on = await cellOf(page, "local: ", "http://127.0.0.1", 8);
  await page.mouse.move(on.x, on.y);
  await expect(tip(page).locator(".lurl")).toHaveText(`${base}/version`);
  const coming = context.waitForEvent("page");
  // (Without the token the server answers 401: it is the request that is looked at.)
  const asked = context.waitForEvent("request", (r) => r.isNavigationRequest() && r.url().endsWith("/version"));
  await page.keyboard.down("ControlOrMeta");
  await page.mouse.click(on.x, on.y);
  await page.keyboard.up("ControlOrMeta");
  const other = await coming;
  expect((await asked).url()).toBe(`${base}/version`);
  await other.waitForLoadState("domcontentloaded").catch(() => {});
  expect(await other.evaluate(() => window.opener)).toBeNull();
  await other.close();
});

test("text a program says is a link (OSC 8): the real destination is shown and opened, and only http(s)", async ({ page }) => {
  await openWithProgram(page);
  expect(await page.evaluate(() => { for (let y = 0; y < term.rows; y++) if (term.lineText(y).startsWith("osc: ")) return term.lineText(y); return null; }),
    "the text is the text").toBe("osc: the docs and https://shown.example/ and FILELINK");
  const docs = await cellOf(page, "osc: ", "the docs", 2);
  await page.mouse.move(docs.x, docs.y);
  await expect(tip(page).locator(".lurl")).toHaveText("https://real.example/target");
  // Text that looks like one URL and links to another: the one it links to.
  const shown = await cellOf(page, "osc: ", "https://shown.example/", 12);
  await page.mouse.move(shown.x, shown.y);
  await expect(tip(page).locator(".lurl")).toHaveText("https://real.example/other");
  await page.screenshot({ path: test.info().outputPath("link-osc8.png") });
  await page.keyboard.down("ControlOrMeta");
  await page.mouse.click(shown.x, shown.y);
  expect(await opened(page)).toEqual([["https://real.example/other", "_blank", "noopener,noreferrer"]]);
  // A link to a file is none.
  const file = await cellOf(page, "osc: ", "FILELINK", 3);
  await page.mouse.move(file.x, file.y);
  await expect(tip(page)).toBeHidden();
  await page.mouse.click(file.x, file.y);
  await page.keyboard.up("ControlOrMeta");
  expect((await opened(page)).length).toBe(1);
});

test("while the program has the mouse, a link is opened with Shift as well; without it the click is the program's", async ({ page }) => {
  await openWithProgram(page);
  await page.keyboard.press("m");
  await expect.poll(() => allText(page), { timeout: 10000 }).toContain("MOUSEON");
  await expect.poll(() => page.evaluate(() => mouseTracking(term.mouseModes) !== null)).toBe(true);
  const on = await cellOf(page, "see ", "https://example.com", 10);
  await page.mouse.move(on.x, on.y);
  await expect(tip(page).locator(".lhow")).toHaveText(/^(Ctrl|\u2318)\+Shift\+click to open$/);
  await page.keyboard.down("ControlOrMeta");
  await page.mouse.click(on.x, on.y);
  await page.waitForTimeout(200);
  expect(await opened(page), "Ctrl+click is the program's").toEqual([]);
  await page.keyboard.down("Shift");
  await page.mouse.move(on.x + 1, on.y);
  await expect(page.locator("#termwrap")).toHaveClass(/linkgo/);
  await page.mouse.click(on.x, on.y);
  await page.keyboard.up("Shift");
  await page.keyboard.up("ControlOrMeta");
  expect(await opened(page)).toEqual([["https://example.com/docs/page", "_blank", "noopener,noreferrer"]]);
});

test("a URL that was wrapped is one link over its rows, and is one in the history too", async ({ page }) => {
  await openWithProgram(page);
  const url = await page.evaluate(() => {
    const url = "https://example.com/" + "long/".repeat(Math.ceil(term.cols / 5)) + "end";
    term.feed("\r\n" + url + " tail\r\n");
    requestRender();
    return url;
  });
  const cols = await page.evaluate(() => term.cols);
  expect(url.length).toBeGreaterThan(cols);
  const second = await cellOf(page, url.slice(cols, cols + 6), url.slice(cols, cols + 6), 2);
  await page.mouse.move(second.x, second.y);
  await expect(tip(page).locator(".lurl")).toHaveText(url);
  await expect(page.locator("#linkmarks .lmark")).toHaveCount(2);
  // Scrolled back into the history, the same URL is still a link where it is shown.
  await page.evaluate(() => { term.feed("\r\n".repeat(term.rows + 2)); requestRender(); });
  await page.mouse.move(second.x, 5);
  await page.locator("#termwrap").hover();
  await page.mouse.wheel(0, -3000);
  await expect.poll(() => page.evaluate(() => viewOffset)).toBeGreaterThan(0);
  const at = await page.evaluate((head) => {
    const from = term.scrollback.length - viewOffset;
    for (let y = 0; y < term.rows; y++) {
      const i = from + y;
      const row = i < term.scrollback.length ? term.scrollback[i] : term.grid[i - term.scrollback.length];
      if (term.rowText(row).startsWith(head)) {
        const rect = document.getElementById("term").getBoundingClientRect();
        return { x: rect.left + termPadL + 12.5 * charW, y: rect.top + termPadT + (y + 0.5) * lineH };
      }
    }
    return null;
  }, "https://example.com/long/");
  expect(at, "the URL is in view in the history").not.toBeNull();
  await page.mouse.move(at.x, at.y);
  await expect(tip(page).locator(".lurl")).toHaveText(url);
  await page.keyboard.down("ControlOrMeta");
  await page.mouse.click(at.x, at.y);
  await page.keyboard.up("ControlOrMeta");
  expect(await opened(page)).toEqual([[url, "_blank", "noopener,noreferrer"]]);
});
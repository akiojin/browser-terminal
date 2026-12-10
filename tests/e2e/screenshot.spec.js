// The Screenshot button: the picture of the screen goes to the system
// clipboard as image data, so that it can be pasted into an input of
// another page with the paste key (Issue #164, BT-009 FR-18).
//
// As a person does it: the button is pressed in the terminal's page, then
// an input of ANOTHER page (another origin, served by this file) gets the
// focus and the paste key is pressed — a real keystroke, the browser's own
// paste from the system clipboard, no synthetic paste event and no
// navigator.clipboard.read() in place of it. What the paste event carried
// is what is checked: a PNG file that decodes to the size and the pixels
// of the screen's picture.
//
// Which clipboard: the browser runs as the other suites run it (headless,
// no window). It is the installed browser's own code and its own handling
// of the paste key, but a headless Chrome or Edge keeps a clipboard of its
// own and does not touch the system's (measured 2026-12-10, Chrome 158 and
// Edge 158 on Windows: text the system holds is not what the page reads or
// pastes, and what the page writes is not what the system holds). So here
// the copy and the paste meet in the browser's clipboard, and the system's
// is left alone. When the browser is run with a window, it is the
// system's clipboard (the tests then replace what it held), and on Windows
// its formats are checked too: image data, and no file list. The tests
// find out which of the two it is by looking (putSentinel).
//
// Two origins, as in clipboard.spec.js: `http://127.0.0.1` is a secure
// context; `http://bt-plain.test` (mapped to 127.0.0.1 by a browser flag)
// is what a browser sees when the server is reached by a LAN address or a
// host name over plain http, where a page has no navigator.clipboard.
const { test, expect } = require("@playwright/test");
const { spawn, execFileSync } = require("child_process");
const fs = require("fs");
const http = require("http");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const PLAIN_HOST = "bt-plain.test";
const PRESS_PASTE = "ControlOrMeta+v";
const SENTINEL = "bt-screenshot-e2e: the clipboard before the button";
let server, target, tmp, base, plainBase, targetBase;

test.use({
  permissions: ["clipboard-read", "clipboard-write"],
  launchOptions: { args: [`--host-resolver-rules=MAP ${PLAIN_HOST} 127.0.0.1`] },
});

// The other page: an input that takes pasted pictures, as a chat box does
// (an editable element; what each paste carried is kept for the test).
const TARGET_PAGE = `<!doctype html><meta charset="utf-8"><title>paste target</title>
<div id="box" contenteditable="true" style="min-height:200px;border:1px solid #888"></div>
<script>
window.pastes = [];
document.getElementById("box").addEventListener("paste", (e) => {
  const cd = e.clipboardData;
  const rec = { types: [...cd.types], items: [...cd.items].map((i) => ({ kind: i.kind, type: i.type })), files: [] };
  window.pastes.push(rec);
  for (const f of cd.files) {
    const entry = { name: f.name, type: f.type, size: f.size, width: 0, height: 0, decoded: false };
    rec.files.push(entry);
    createImageBitmap(f).then((bmp) => { entry.width = bmp.width; entry.height = bmp.height; entry.decoded = true; }, (err) => { entry.decoded = String(err); });
  }
});
</script>`;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-shot-"));
  const port = await freePort();
  const cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = false\n`);
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  server = spawn(program, ["--config", cfg], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore" });
  base = `http://127.0.0.1:${port}`;
  plainBase = `http://${PLAIN_HOST}:${port}`;
  const deadline = Date.now() + 20000;
  for (;;) {
    try {
      const res = await fetch(`${base}/version`, { headers: { Authorization: `Bearer ${TOKEN}` } });
      if (res.ok) break;
    } catch (e) { /* not listening yet */ }
    if (Date.now() > deadline) throw new Error("the server did not start");
    await new Promise((r) => setTimeout(r, 200));
  }
  target = http.createServer((req, res) => { res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" }); res.end(TARGET_PAGE); });
  await new Promise((resolve) => target.listen(0, "127.0.0.1", resolve));
  targetBase = `http://127.0.0.1:${target.address().port}`;
});

test.afterAll(async () => {
  if (server) server.kill();
  if (target) target.close();
  await new Promise((r) => setTimeout(r, 300));
  try { fs.rmSync(tmp, { recursive: true, force: true }); } catch (e) { /* a shell may still hold it */ }
});

test.afterEach(async () => {
  const list = await (await fetch(`${base}/sessions`, { headers: { Authorization: `Bearer ${TOKEN}` } })).json();
  for (const s of list) await fetch(`${base}/sessions/${s.id}`, { method: "DELETE", headers: { Authorization: `Bearer ${TOKEN}` } });
});

// Text put on the clipboard before the button is pressed, through a page
// of its own: a button that puts nothing there leaves this text.
// Gives whether the browser's clipboard is the Windows clipboard (the
// system now holds that text): only then does windowsClipboard() say
// anything about what the browser did.
async function putSentinel(context) {
  const helper = await context.newPage();
  await helper.goto(`${base}/version?token=${TOKEN}`); // any document of the secure origin
  await helper.bringToFront();
  await helper.evaluate((t) => navigator.clipboard.writeText(t), SENTINEL);
  await helper.close();
  if (process.platform !== "win32") return false;
  const held = execFileSync("powershell.exe", ["-NoProfile", "-STA", "-Command", "Get-Clipboard -Raw"]).toString();
  return held.trim() === SENTINEL;
}

// What is on the Windows clipboard, as the system lists it (not through a
// browser).
function windowsClipboard() {
  const script = "Add-Type -AssemblyName System.Windows.Forms;"
    + "$d=[System.Windows.Forms.Clipboard]::GetDataObject();"
    + "$i=$null; if([System.Windows.Forms.Clipboard]::ContainsImage()){$i=[System.Windows.Forms.Clipboard]::GetImage()};"
    + "@{formats=@($d.GetFormats($false)); image=[System.Windows.Forms.Clipboard]::ContainsImage();"
    + "files=[System.Windows.Forms.Clipboard]::ContainsFileDropList(); text=[System.Windows.Forms.Clipboard]::ContainsText();"
    + "width=$(if($i){$i.Width}else{0}); height=$(if($i){$i.Height}else{0})} | ConvertTo-Json -Compress";
  return JSON.parse(execFileSync("powershell.exe", ["-NoProfile", "-STA", "-Command", script]).toString());
}

async function openTerminal(page, origin) {
  await page.goto(`${origin || base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.bringToFront();
}

// The button is pressed; what it then says (its label changes for a
// second), or "" if it said nothing within 3 s.
async function pressScreenshot(page) {
  const btn = page.locator("#shot");
  await btn.click();
  const deadline = Date.now() + 3000;
  while (Date.now() < deadline) {
    const label = (await btn.textContent()).trim();
    if (label !== "Screenshot") return label;
    await page.waitForTimeout(50);
  }
  return "";
}

// The other page, its input focused by a click, and the paste key pressed.
// Gives what that paste carried.
async function pasteIntoOtherPage(context) {
  const other = await context.newPage();
  await other.goto(targetBase);
  await other.bringToFront();
  await other.locator("#box").click();
  await other.keyboard.press(PRESS_PASTE);
  await expect.poll(() => other.evaluate(() => window.pastes.length), { message: "the paste key gave the input a paste" }).toBe(1);
  // Decoding the picture takes a moment.
  await expect.poll(() => other.evaluate(() => window.pastes[0].files.every((f) => f.decoded !== false))).toBe(true);
  const paste = await other.evaluate(() => window.pastes[0]);
  const text = await other.locator("#box").innerText();
  const pictures = await other.locator("#box img").count();
  return { paste, text, pictures, page: other };
}

test("Screenshot, then the paste key in an input of another page: the picture of the screen is pasted", async ({ page, context }) => {
  const systemClipboard = await putSentinel(context);
  await openTerminal(page);
  const size = await page.evaluate(() => { const cv = screenToCanvas(); return { width: cv.width, height: cv.height }; });
  expect(size.width).toBeGreaterThan(100);
  expect(size.height).toBeGreaterThan(100);

  const said = await pressScreenshot(page);

  const { paste, text, pictures } = await pasteIntoOtherPage(context);
  expect(text, "the paste is the picture, not what the clipboard held before the button").not.toContain(SENTINEL);
  expect(paste.files.length, `the paste carries a file (it carried: ${JSON.stringify(paste)})`).toBe(1);
  const file = paste.files[0];
  expect(file.type).toBe("image/png");
  expect(file.size).toBeGreaterThan(0);
  expect(file.decoded, "the pasted file is a picture that can be read").toBe(true);
  expect({ width: file.width, height: file.height }).toEqual(size);
  expect(pictures, "the input shows the picture").toBe(1);

  if (systemClipboard) {
    const os = windowsClipboard();
    expect(os.image, `image data on the clipboard (formats: ${os.formats.join(", ")})`).toBe(true);
    expect(os.files, "not a file list").toBe(false);
    expect({ width: os.width, height: os.height }).toEqual(size);
  }

  expect(said).toBe("Copied");
  await expect(page.locator("#clipnote")).toBeHidden();
  expect(await page.evaluate(() => document.activeElement === ime), "the focus is back in the terminal").toBe(true);
});

test("the picture is of what the screen shows when the button is pressed", async ({ page, context }) => {
  await openTerminal(page);
  await page.waitForTimeout(1500); // the shell's line editor is up
  await page.keyboard.type("echo bt-shot-marker");
  await page.keyboard.press("Enter");
  await expect.poll(() => page.evaluate(() => term.screenText())).toContain("bt-shot-marker");
  await page.waitForTimeout(500);
  // The picture the page draws now, as PNG pixels.
  const drawn = await page.evaluate(() => {
    const cv = screenToCanvas();
    const d = cv.getContext("2d").getImageData(0, 0, cv.width, cv.height).data;
    let sum = 0;
    for (let i = 0; i < d.length; i += 4) sum = (sum + d[i] * 3 + d[i + 1] * 5 + d[i + 2] * 7) >>> 0;
    return { width: cv.width, height: cv.height, sum };
  });
  expect(await pressScreenshot(page)).toBe("Copied");
  const { page: other } = await pasteIntoOtherPage(context);
  // The pasted picture, read back pixel by pixel in the other page.
  const pasted = await other.evaluate(async () => {
    const img = document.querySelector("#box img");
    await img.decode();
    const cv = document.createElement("canvas");
    cv.width = img.naturalWidth; cv.height = img.naturalHeight;
    const ctx = cv.getContext("2d");
    ctx.drawImage(img, 0, 0);
    const d = ctx.getImageData(0, 0, cv.width, cv.height).data;
    let sum = 0;
    for (let i = 0; i < d.length; i += 4) sum = (sum + d[i] * 3 + d[i + 1] * 5 + d[i + 2] * 7) >>> 0;
    return { width: cv.width, height: cv.height, sum };
  });
  expect(pasted).toEqual(drawn);
});

test("where the browser refuses the write: nothing is put on the clipboard, the picture is saved as a file, and a note that stays says so", async ({ page, context }) => {
  await putSentinel(context);
  await openTerminal(page);
  // The refusal itself is put in place of the browser's: this browser
  // cannot be made to refuse a write from the page it shows (a denied
  // permission does not stop a write that follows a click; see
  // clipboard.spec.js). Everything after the refusal is the page's own.
  await page.evaluate(() => {
    navigator.clipboard.write = () => Promise.reject(new DOMException("refused", "NotAllowedError"));
  });
  const download = page.waitForEvent("download");
  const said = await pressScreenshot(page);
  expect(said).toBe("Saved");
  expect((await download).suggestedFilename()).toMatch(/^browser-terminal-.*\.png$/);
  await expect(page.locator("#clipnotetext")).toContainText("not copied");
  await expect(page.locator("#clipnotetext")).toContainText("saved as a file");
  await page.waitForTimeout(1500); // the note stays after the button's label is back
  await expect(page.locator("#clipnote")).toBeVisible();
  await expect(page.locator("#clipnotetext")).toContainText("NotAllowedError");
  // The clipboard still holds what it held.
  const { paste, text } = await pasteIntoOtherPage(context);
  expect(paste.files.length).toBe(0);
  expect(text).toContain(SENTINEL);
});

test("plain http that is not localhost (no clipboard for a page): the picture is saved as a file, and a note that stays says it is not on the clipboard and why", async ({ page, context }) => {
  const systemClipboard = await putSentinel(context);
  await openTerminal(page, plainBase);
  expect(await page.evaluate(() => window.isSecureContext)).toBe(false);
  expect(await page.evaluate(() => !!navigator.clipboard)).toBe(false);
  const download = page.waitForEvent("download");
  const said = await pressScreenshot(page);
  expect(said).toBe("Saved");
  expect((await download).suggestedFilename()).toMatch(/^browser-terminal-.*\.png$/);
  await expect(page.locator("#clipnotetext")).toContainText("not copied");
  await expect(page.locator("#clipnotetext")).toContainText("https or localhost");
  await page.waitForTimeout(1500);
  await expect(page.locator("#clipnote")).toBeVisible();
  if (systemClipboard) {
    const os = windowsClipboard();
    expect(os.image).toBe(false);
    expect(os.files, "no file list is put there in place of the picture").toBe(false);
  }
  const { paste, text } = await pasteIntoOtherPage(context);
  expect(paste.files.length).toBe(0);
  expect(text).toContain(SENTINEL);
});

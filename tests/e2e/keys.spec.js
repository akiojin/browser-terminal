// Keys pressed in the page reach the program in the shell: the arrow keys
// and Ctrl+R (shell history) as well as text, in every state the page
// gets into in ordinary use — after a tab was chosen, opened, closed or
// renamed, after a header button, after text was selected on the screen,
// after the connection was made again.
//
// The program is a raw-mode reader (as a TUI or a line editor reads its
// keys) that prints the bytes it gets, so the test does not depend on the
// shell or on its history. Against the Rust server built in rust/
// (`cargo build`; BT_E2E_SERVER names another binary).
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
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-keys-"));
  reader = path.join(tmp, "rawkeys.js").replace(/\\/g, "/");
  fs.writeFileSync(reader, `
process.stdin.setRawMode(true);
process.stdin.resume();
process.stdout.write("READY\\r\\n");
process.stdin.on("data", (d) => {
  process.stdout.write("GOT<" + [...d].map((b) => b.toString(16).padStart(2, "0")).join(" ") + ">\\r\\n");
  if (d.length === 1 && d[0] === 4) process.exit(0); // Ctrl+D
});
`);
  const port = await freePort();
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

// Everything the session printed, scrollback included.
const allText = (page) => page.evaluate(() => term.scrollbackText() + "\n" + term.screenText());
const got = async (page) => [...(await allText(page)).matchAll(/GOT<([0-9a-f ]*)>/g)].map((m) => m[1]);

// A page with one session, the reader running in it. Nothing is clicked
// after the reader was started by typing.
async function openWithReader(page) {
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.waitForTimeout(1500); // the shell's line editor is up
  await page.keyboard.type(`node "${reader}"`);
  await page.keyboard.press("Enter");
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
}

// Press the history keys and a letter as a person does, and see that the
// program got exactly them.
async function historyKeysArrive(page, where) {
  const before = (await got(page)).length;
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Control+r");
  await page.keyboard.press("x");
  await expect.poll(async () => (await got(page)).slice(before).join(" "), { timeout: 5000, message: where })
    .toBe("1b 5b 41 1b 5b 42 12 78");
}

test("the history keys reach the program right after the page is opened, with no click", async ({ page }) => {
  await openWithReader(page);
  await historyKeysArrive(page, "after the page was opened");
});

test("the history keys reach the program after tabs were chosen, opened, closed and renamed", async ({ page }) => {
  await openWithReader(page);
  const first = page.locator("#tabs .tab").first();

  await page.locator("#termwrap").click();
  await historyKeysArrive(page, "after a click on the terminal");

  // Another tab is opened, and the first one is chosen again.
  await page.locator("#new").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  await expect(page.locator("#connection")).toHaveText(/^connected/);
  await first.click();
  await expect(first).toHaveClass(/active/);
  await expect.poll(() => allText(page)).toContain("READY");
  await page.waitForTimeout(1700); // past the guard on stray text after a switch
  await historyKeysArrive(page, "after going to another tab and back");

  // The other tab is closed with its ×.
  await page.locator("#tabs .tab").nth(1).hover();
  await page.locator("#tabs .tab").nth(1).locator(".tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await historyKeysArrive(page, "after another tab was closed");

  // Renamed in the tab, and a rename given up.
  await first.dblclick();
  await expect(page.locator("#renameinput")).toBeFocused();
  await page.keyboard.type("keys");
  await page.keyboard.press("Enter");
  await expect(page.locator("#renameinput")).toBeHidden();
  await historyKeysArrive(page, "after a rename");
  await first.dblclick();
  await expect(page.locator("#renameinput")).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(page.locator("#renameinput")).toBeHidden();
  await historyKeysArrive(page, "after a rename that was given up");
});

test("the history keys reach the program after header buttons, a selection and a scroll", async ({ page }) => {
  await openWithReader(page);
  await page.locator("#more").click();
  await page.locator("#clear").click();
  await historyKeysArrive(page, "after Clear");

  // Text selected on the screen with the mouse (a drag), as for a copy.
  const box = await page.locator("#term").boundingBox();
  const select = async () => {
    await page.mouse.move(box.x + 10, box.y + 8);
    await page.mouse.down();
    await page.mouse.move(box.x + 160, box.y + 8, { steps: 4 });
    await page.mouse.up();
  };
  const selected = () => page.evaluate(() => String(window.getSelection()));
  await select();
  expect((await selected()).length).toBeGreaterThan(0);
  // Ctrl+C is the copy while text is selected: the page copies (and then
  // lets the selection go, as it always did), and the program gets no key.
  await page.evaluate(() => document.addEventListener("copy", () => { window.copied = (window.copied || 0) + 1; }));
  const before = (await got(page)).length;
  await page.keyboard.press("ControlOrMeta+c");
  await expect.poll(() => page.evaluate(() => window.copied || 0)).toBe(1);
  await page.waitForTimeout(300);
  expect((await got(page)).length).toBe(before);
  // Selected again, and now the keys: they are for the program.
  await select();
  expect((await selected()).length).toBeGreaterThan(0);
  await historyKeysArrive(page, "with text selected on the screen");
  // A letter as the first key in that state: its own key press gives the
  // field the focus, and its text lands there — once.
  await select();
  expect(await page.evaluate(() => document.activeElement === document.body)).toBe(true);
  const letters = (await got(page)).length;
  await page.keyboard.press("y");
  await expect.poll(async () => (await got(page)).slice(letters).join(" ")).toBe("79");
  await page.waitForTimeout(400);
  expect((await got(page)).slice(letters).join(" "), "the letter arrives once").toBe("79");

  // The view scrolled up with the wheel.
  await page.locator("#termwrap").hover();
  await page.mouse.wheel(0, -300);
  await historyKeysArrive(page, "after the view was scrolled");

  // A click somewhere on the page that is no control (the header's empty part).
  const header = await page.locator("header").boundingBox();
  await page.mouse.click(header.x + header.width - 4, header.y + header.height - 3);
  await historyKeysArrive(page, "after a click on the header's empty part");
});

test("the history keys reach the program after the connection was made again", async ({ page }) => {
  await openWithReader(page);
  await page.evaluate(() => ws.close());
  await expect(page.locator("#connection")).not.toHaveText(/^connected/);
  await expect(page.locator("#connection")).toHaveText(/^connected/, { timeout: 20000 });
  await expect.poll(() => allText(page)).toContain("READY");
  await page.waitForTimeout(1700);
  await historyKeysArrive(page, "after a reconnect");
});

// Issue #173, BT-009 FR-21: the keys that are not text say their
// modifiers the xterm way — through the real PTY, to the program.
test("the arrow keys and their kin reach the program with their modifiers", async ({ page }) => {
  await openWithReader(page);
  const hex = (s) => [...Buffer.from(s, "latin1")].map((b) => b.toString(16).padStart(2, "0")).join(" ");
  const cases = [
    ["Control+ArrowRight", "\x1b[1;5C"],
    ["Control+ArrowLeft", "\x1b[1;5D"],
    ["Shift+ArrowUp", "\x1b[1;2A"],
    ["Alt+ArrowLeft", "\x1b[1;3D"], // (the browser's "back": the page stays)
    ["Alt+ArrowRight", "\x1b[1;3C"],
    ["Control+Shift+ArrowDown", "\x1b[1;6B"],
    ["Control+Home", "\x1b[1;5H"],
    ["Shift+End", "\x1b[1;2F"],
    ["Control+Delete", "\x1b[3;5~"],
    ["Shift+F5", "\x1b[15;2~"],
    ["Control+F2", "\x1b[1;5Q"],
    ["ArrowLeft", "\x1b[D"],
    ["Home", "\x1b[H"],
  ];
  for (const [key, seq] of cases) {
    const before = (await got(page)).length;
    await page.keyboard.press(key);
    await expect.poll(async () => (await got(page)).slice(before).join(" "), { timeout: 5000, message: key }).toBe(hex(seq));
  }
  // The page is the one it was: no key took the browser anywhere.
  expect(new URL(page.url()).origin).toBe(base);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect(page.locator("#connection")).toHaveText(/^connected/);
  // Shift+PageUp is the view's, as before: nothing is sent.
  const before = (await got(page)).length;
  await page.keyboard.press("Shift+PageUp");
  await page.keyboard.press("Shift+PageDown");
  await page.keyboard.press("x");
  await expect.poll(async () => (await got(page)).slice(before).join(" "), { timeout: 5000 }).toBe("78");
});
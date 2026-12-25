// The keys of the page, and changing them (Issue #196; BT-009 FR-43), in a
// real browser. The "shell" is a Node script that writes down every key it
// gets, so a key the page took is told from one the program got.
//
// In CI by the workflow Page E2E (as the other browser tests); by hand,
//   npx playwright test tests/e2e/keymap.spec.js
// after `cargo build` in rust/.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const AUTH = { Authorization: `Bearer ${TOKEN}` };
// The name of that key on the keyboard of the machine the browser runs on (Issue #246).
const ALT = process.platform === "darwin" ? "Option" : "Alt";
let server, tmp, base, cfg, program;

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
  tmp = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-keys-")));
  const reader = path.join(tmp, "reader.js");
  fs.writeFileSync(reader, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
process.stdout.write("READY\\r\\n");
process.stdin.on("data", (d) => process.stdout.write("GOT<" + [...d].map((b) => b.toString(16).padStart(2, "0")).join(" ") + ">\\r\\n"));
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = false\napi_enabled = true\n
[[profiles]]
name = "reader"
program = ${toml(process.execPath)}
args = [${toml(reader)}]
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

// What the program of the session got, as the server has it.
const got = async (id) => ((await (await fetch(`${base}/api/transcript?session=${id}&since=0`, { headers: AUTH })).json()).text.match(/GOT<[^>]*>/g) || []).join(" ");
async function opened(page) {
  const info = await (await api("POST", "/api/sessions", { profile: "reader" })).json();
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  await page.waitForTimeout(1000); // (keys are held for a moment after a tab comes on show)
  return info;
}
const keyOf = (page, action) => page.locator(`#keylist .keyset[data-action="${action}"]`);
const resetOf = (page, action) => page.locator(`#keylist .keyback[data-action="${action}"]`);
// Out of the settings, the terminal has the focus.
async function toTerminal(page) {
  await page.keyboard.press("Escape");
  await expect(page.locator("#setpanel")).toBeHidden();
  await page.locator("#termwrap").click();
  await page.waitForTimeout(300);
}

test("the settings list the keys of the page; a key that is changed does it, and the old one is the program's again", async ({ page }) => {
  const info = await opened(page);
  await page.locator("#settings").click();
  expect(await page.locator("#keylist .keyrow").evaluateAll((rows) => rows.map((r) => r.querySelector(".keyname").textContent + " = " + r.querySelector(".keyset").textContent))).toEqual([
    `New tab = ${ALT}+Shift+T`, `Previous tab = ${ALT}+Shift+\u2190`, `Next tab = ${ALT}+Shift+\u2192`, `Previous group = ${ALT}+Shift+\u2191`, `Next group = ${ALT}+Shift+\u2193`, `Show or hide the sidebar = ${ALT}+Shift+B`, `Find a tab = ${ALT}+Shift+F`, `The other pane (when split) = ${ALT}+Shift+P`,
    "Search the output = Ctrl+Shift+F / Shift+Cmd+F", "Scroll up a page = Shift+PageUp", "Scroll down a page = Shift+PageDown", "Previous prompt = Ctrl+Shift+\u2191", "Next prompt = Ctrl+Shift+\u2193",
    "Copy the selection = Ctrl+Shift+C / Shift+Cmd+C", "Paste = Ctrl+Shift+V / Shift+Cmd+V",
  ]);
  await expect(resetOf(page, "new")).toBeDisabled();
  await expect(page.locator("#keysreset")).toBeDisabled();
  // Asked for, and pressed.
  await keyOf(page, "new").click();
  await expect(keyOf(page, "new")).toHaveText("Press keys\u2026");
  await page.keyboard.press("Control+Alt+N");
  await expect(keyOf(page, "new")).toHaveText(`Ctrl+${ALT}+N`);
  await expect(keyOf(page, "new")).toBeFocused();
  await expect(resetOf(page, "new")).toBeEnabled();
  await expect(page.locator("#tabs .tab")).toHaveCount(1); // (the press was the answer, not the action)
  await expect(page.locator("#new")).toHaveAttribute("title", `New session (Ctrl+${ALT}+N)`);
  await expect(page.locator("#new")).toHaveAttribute("aria-keyshortcuts", "Control+Alt+N");
  expect(await page.evaluate(() => localStorage.getItem("bt.keys"))).toBe('{"new":"Ctrl+Alt+N"}');
  // Still said when the row of the tabs is painted again (#347).
  await page.evaluate(() => paintView());
  await expect(page.locator("#new")).toHaveAttribute("title", `New session (Ctrl+${ALT}+N)`);
  await toTerminal(page);
  // The old key is the program's: Alt+Shift+T is ESC T.
  await page.keyboard.press("Alt+Shift+T");
  await expect.poll(() => got(info.id)).toContain("GOT<1b 54>");
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  // The new one opens a tab, and the program does not get it.
  const before = await got(info.id);
  await page.keyboard.press("Control+Alt+N");
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  await page.waitForTimeout(500);
  expect(await got(info.id)).toBe(before);
});

test("what may not be a key is refused and said; Esc leaves the key as it was", async ({ page }) => {
  await opened(page);
  await page.locator("#settings").click();
  await keyOf(page, "new").click();
  const err = page.locator("#keyerr");
  await page.keyboard.press("a");
  await expect(err).toContainText("typing");
  await expect(keyOf(page, "new")).toHaveText("Press keys\u2026");
  await page.keyboard.press("Enter");
  await expect(err).toContainText("the program needs this key");
  await page.keyboard.press("Control+C");
  await expect(err).toContainText("copy and paste");
  await page.keyboard.press("Alt+Shift+F");
  await expect(err).toContainText("Find a tab");
  await expect(page.locator("#tabsdlg")).toBeHidden(); // (the press did not open the list of the tabs)
  // Esc: no longer asked; the panel stays.
  await page.keyboard.press("Escape");
  await expect(keyOf(page, "new")).toHaveText(`${ALT}+Shift+T`);
  await expect(err).toBeHidden();
  await expect(page.locator("#setpanel")).toBeVisible();
  expect(await page.evaluate(() => localStorage.getItem("bt.keys"))).toBeNull();
});

test("an action can be without a key; Reset and Reset all give the keys back; the keys are kept", async ({ page }) => {
  const info = await opened(page);
  await page.locator("#settings").click();
  await keyOf(page, "new").click();
  await page.keyboard.press("Backspace");
  await expect(keyOf(page, "new")).toHaveText("None");
  await expect(page.locator("#new")).toHaveAttribute("title", "New session");
  // The search gets another key.
  await keyOf(page, "search").click();
  await page.keyboard.press("Control+Alt+S");
  await expect(keyOf(page, "search")).toHaveText(`Ctrl+${ALT}+S`);
  await toTerminal(page);
  await page.keyboard.press("Alt+Shift+T");
  await expect.poll(() => got(info.id)).toContain("GOT<1b 54>");
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await page.keyboard.press("Control+Shift+F"); // (the program's now: Ctrl+F)
  await expect.poll(() => got(info.id)).toContain("GOT<06>");
  await expect(page.locator("#findbar")).toBeHidden();
  await page.keyboard.press("Control+Alt+S");
  await expect(page.locator("#findbar")).toBeVisible();
  await page.keyboard.press("Escape");
  // Opened again: the keys are as they were set.
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page).catch(() => ""), { timeout: 30000 }).toContain("READY");
  await page.waitForTimeout(1000);
  await page.locator("#settings").click();
  await expect(keyOf(page, "new")).toHaveText("None");
  await expect(keyOf(page, "search")).toHaveText(`Ctrl+${ALT}+S`);
  // Reset one, then all.
  await resetOf(page, "new").click();
  await expect(keyOf(page, "new")).toHaveText(`${ALT}+Shift+T`);
  await expect(resetOf(page, "new")).toBeDisabled();
  await page.locator("#keysreset").click();
  await expect(keyOf(page, "search")).toHaveText("Ctrl+Shift+F / Shift+Cmd+F");
  expect(await page.evaluate(() => localStorage.getItem("bt.keys"))).toBe("{}");
  await toTerminal(page);
  await page.keyboard.press("Alt+Shift+T");
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
});

test("keys that were exchanged are there after a reload; Find says its key; a key of the page is the page's on a selection too", async ({ page }) => {
  // (PR #236, review.)
  const info = await opened(page);
  await page.evaluate(() => localStorage.setItem("bt.keys", JSON.stringify({ new: "Alt+Shift+ArrowLeft", prev: "Alt+Shift+T", search: "Ctrl+Alt+S", pageup: "Ctrl+Alt+C" })));
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`); // (the page is read again)
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  expect(await page.evaluate(() => [keysOf(pageKeys, "new")[0], keysOf(pageKeys, "prev")[0]])).toEqual(["Alt+Shift+ArrowLeft", "Alt+Shift+T"]);
  // The button says the key that is set, to the eye and to who cannot see it — and none when there is none.
  await expect(page.locator("#find")).toHaveAttribute("aria-keyshortcuts", "Control+Alt+S");
  await expect(page.locator("#find")).toHaveAttribute("title", new RegExp(`\\(Ctrl\\+${ALT}\\+S\\)$`));
  await page.evaluate(() => { const r = keySet(pageKeys, "search", ""); pageKeys = r.keys; paintKeyHints(); });
  expect(await page.locator("#find").getAttribute("aria-keyshortcuts")).toBeNull();
  // Ctrl+Alt+C scrolls up a page — with text selected as without, wherever the focus is.
  const sent = (target) => page.evaluate((target) => {
    if (target === "body") document.activeElement.blur(); else ime.focus();
    const range = document.createRange();
    range.selectNodeContents(document.getElementById("term"));
    const sel = window.getSelection();
    sel.removeAllRanges(); sel.addRange(range);
    if (!selectionText()) throw new Error("nothing is selected");
    const e = new KeyboardEvent("keydown", { key: "c", code: "KeyC", ctrlKey: true, altKey: true, bubbles: true, cancelable: true });
    (target === "body" ? document.body : ime).dispatchEvent(e);
    return e.defaultPrevented;
  }, target);
  expect(await sent("ime"), "from the terminal's field").toBe(true);
  expect(await sent("body"), "from the page").toBe(true);
  // The plain Ctrl+C on a selection is the browser's copy, as it was.
  expect(await page.evaluate(() => {
    ime.focus();
    const range = document.createRange();
    range.selectNodeContents(document.getElementById("term"));
    const sel = window.getSelection();
    sel.removeAllRanges(); sel.addRange(range);
    if (!selectionText()) throw new Error("nothing is selected");
    const e = new KeyboardEvent("keydown", { key: "c", code: "KeyC", ctrlKey: true, bubbles: true, cancelable: true });
    ime.dispatchEvent(e);
    return e.defaultPrevented;
  })).toBe(false);
  // The key that copies (Ctrl+Shift+C): the text is copied and is selected no more — the next Ctrl+C is the program's.
  await page.context().grantPermissions(["clipboard-read", "clipboard-write"]);
  const copied = await page.evaluate(async () => {
    ime.focus();
    const range = document.createRange();
    range.selectNodeContents(document.getElementById("term"));
    const sel = window.getSelection();
    sel.removeAllRanges(); sel.addRange(range);
    const e = new KeyboardEvent("keydown", { key: "C", code: "KeyC", ctrlKey: true, shiftKey: true, bubbles: true, cancelable: true });
    ime.dispatchEvent(e);
    for (let i = 0; i < 40 && selectionText(); i++) await new Promise((r) => setTimeout(r, 50));
    return [e.defaultPrevented, selectionText(), (await navigator.clipboard.readText()).includes("READY")];
  });
  expect(copied).toEqual([true, "", true]);
  await page.evaluate(() => localStorage.removeItem("bt.keys"));
});

// --- the names of the keys are those of the keyboard (Issue #246) -----------
// A Mac's keyboard has no key named Alt: the same key is Option there. The
// page shows the names of the keyboard it is used with; what a key does,
// and how it is written and kept ("Alt+Shift+T"), is the same everywhere.
// (The keyboard is told by navigator.platform, which the test sets.)

// The page as on a machine whose navigator.platform is `platform`.
async function openedOn(page, platform) {
  await page.addInitScript((p) => Object.defineProperty(navigator, "platform", { get: () => p }), platform);
  return opened(page);
}
const keyRows = (page) => page.locator("#keylist .keyrow").evaluateAll((rows) => rows.map((r) => r.querySelector(".keyname").textContent + " = " + r.querySelector(".keyset").textContent));
// Every place of the page that can name a key: the text of every element
// (shown or not yet), its tooltip, its label, and the key a menu entry
// names. (aria-keyshortcuts is not one: it takes the names of the keydown
// event, "Alt" on every keyboard.)
const keyNamesSaid = (page) => page.evaluate(() => {
  const said = [];
  for (const el of document.querySelectorAll("body *")) {
    if (el.id === "term" || el.closest("#term") || el.tagName === "SCRIPT" || el.tagName === "STYLE") continue;
    for (const attr of ["title", "aria-label", "data-key", "placeholder"]) if (el.hasAttribute(attr)) said.push(el.getAttribute(attr));
    for (const node of el.childNodes) if (node.nodeType === 3 && node.textContent.trim()) said.push(node.textContent.trim());
  }
  return said;
});

test("on a Mac the keys are shown with the Mac's names: Option, and no Alt anywhere", async ({ page }) => {
  const info = await openedOn(page, "MacIntel");
  // The tooltips and the menu, before the settings were ever opened.
  await expect(page.locator("#new")).toHaveAttribute("title", "New session (Option+Shift+T)");
  await expect(page.locator("#alltabs")).toHaveAttribute("title", /\(Option\+Shift\+F\)$/);
  await expect(page.locator('#moremenu [data-action="alltabs"]')).toHaveAttribute("data-key", "Option+Shift+F");
  await expect(page.locator('#moremenu [data-action="paste"]')).toHaveAttribute("data-key", "Ctrl+Shift+V");
  await expect(page.locator("#new")).toHaveAttribute("aria-keyshortcuts", "Alt+Shift+T");
  // The list of the keys in the settings.
  await page.locator("#settings").click();
  expect(await keyRows(page)).toEqual([
    "New tab = Option+Shift+T", "Previous tab = Option+Shift+←", "Next tab = Option+Shift+→", "Previous group = Option+Shift+↑", "Next group = Option+Shift+↓", "Show or hide the sidebar = Option+Shift+B", "Find a tab = Option+Shift+F", "The other pane (when split) = Option+Shift+P",
    "Search the output = Ctrl+Shift+F / Shift+Cmd+F", "Scroll up a page = Shift+PageUp", "Scroll down a page = Shift+PageDown", "Previous prompt = Ctrl+Shift+↑", "Next prompt = Ctrl+Shift+↓",
    "Copy the selection = Ctrl+Shift+C / Shift+Cmd+C", "Paste = Ctrl+Shift+V / Shift+Cmd+V",
  ]);
  await expect(keyOf(page, "new")).toHaveAttribute("aria-label", "New tab: Option+Shift+T. Change");
  await page.screenshot({ path: test.info().outputPath("keys-mac.png") });
  // What is said about a key that may not be one, and about one that is taken.
  await keyOf(page, "new").click();
  const err = page.locator("#keyerr");
  await page.keyboard.press("a");
  await expect(err).toContainText("Ctrl, Option or Cmd");
  await page.keyboard.press("Enter");
  await expect(err).toContainText("add Ctrl, Option or Cmd");
  await page.keyboard.press("Alt+Shift+F");
  await expect(err).toContainText("Option+Shift+F is the key of");
  expect((await keyNamesSaid(page)).filter((s) => /\bAlt\b/.test(s))).toEqual([]);
  // A key that is set with Option is shown with it — and kept as it is written everywhere.
  await page.keyboard.press("Control+Alt+N");
  await expect(keyOf(page, "new")).toHaveText("Ctrl+Option+N");
  await expect(page.locator("#new")).toHaveAttribute("title", "New session (Ctrl+Option+N)");
  expect(await page.evaluate(() => localStorage.getItem("bt.keys"))).toBe('{"new":"Ctrl+Alt+N"}');
  await page.locator("#keysreset").click();
  await expect(keyOf(page, "new")).toHaveText("Option+Shift+T");
  // Nowhere on the page is a key named Alt.
  expect((await keyNamesSaid(page)).filter((s) => /\bAlt\b/.test(s))).toEqual([]);
  // The key itself is the one it was: the Option key (Alt, to the keydown
  // event) with Shift and T opens a tab, and the program does not get it.
  await toTerminal(page);
  const before = await got(info.id);
  await page.keyboard.press("Alt+Shift+T");
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  await page.waitForTimeout(500);
  expect(await got(info.id)).toBe(before);
  await page.evaluate(() => localStorage.removeItem("bt.keys"));
});

for (const platform of ["Win32", "Linux x86_64"]) {
  test(`on ${platform} the keys are shown as they were: Alt`, async ({ page }) => {
    await openedOn(page, platform);
    await expect(page.locator("#new")).toHaveAttribute("title", "New session (Alt+Shift+T)");
    await expect(page.locator("#alltabs")).toHaveAttribute("title", /\(Alt\+Shift\+F\)$/);
    await expect(page.locator('#moremenu [data-action="alltabs"]')).toHaveAttribute("data-key", "Alt+Shift+F");
    await expect(page.locator('#moremenu [data-action="paste"]')).toHaveAttribute("data-key", "Ctrl+Shift+V");
    await expect(page.locator('#moremenu [data-action="find"]')).toHaveAttribute("data-key", "Ctrl+Shift+F");
    await page.locator("#settings").click();
    expect(await keyRows(page)).toEqual([
      "New tab = Alt+Shift+T", "Previous tab = Alt+Shift+←", "Next tab = Alt+Shift+→", "Previous group = Alt+Shift+↑", "Next group = Alt+Shift+↓", "Show or hide the sidebar = Alt+Shift+B", "Find a tab = Alt+Shift+F", "The other pane (when split) = Alt+Shift+P",
      "Search the output = Ctrl+Shift+F / Shift+Cmd+F", "Scroll up a page = Shift+PageUp", "Scroll down a page = Shift+PageDown", "Previous prompt = Ctrl+Shift+↑", "Next prompt = Ctrl+Shift+↓",
      "Copy the selection = Ctrl+Shift+C / Shift+Cmd+C", "Paste = Ctrl+Shift+V / Shift+Cmd+V",
    ]);
    await keyOf(page, "new").click();
    await page.keyboard.press("a");
    await expect(page.locator("#keyerr")).toContainText("Ctrl, Alt or Cmd");
    expect((await keyNamesSaid(page)).filter((s) => /\bOption\b/.test(s))).toEqual([]);
  });
}

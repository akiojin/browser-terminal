// Copy and paste between the page and the system clipboard.
//
// Every check here goes through the real clipboard: what the page copied
// is read back from the clipboard, and what is pasted was put on the
// clipboard first — no synthetic copy or paste events. (The tests
// therefore replace whatever the machine's clipboard held.)
//
// The program in the shell is a raw-mode reader that prints the bytes it
// gets (a few per line, so that no line wraps), so "what arrived" is
// exact: a paste that came twice shows twice.
//
// Two origins are used. `http://127.0.0.1` is a secure context: the page
// has navigator.clipboard. `http://bt-plain.test` (mapped to 127.0.0.1 by
// a browser flag) is not — that is what a browser sees when the server is
// reached by a LAN address or host name over plain http — and there the
// page has no navigator.clipboard at all.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const PLAIN_HOST = "bt-plain.test";
// The paste key as the page names it (its PASTE_KEY) and as it is pressed.
const PASTE_KEY = process.platform === "darwin" ? "\u2318V" : "Ctrl+V";
const PRESS_PASTE = "ControlOrMeta+v", PRESS_COPY = "ControlOrMeta+c", PRESS_ALL = "ControlOrMeta+a";
let server, tmp, base, plainBase, reader;

test.use({
  permissions: ["clipboard-read", "clipboard-write"],
  launchOptions: { args: [`--host-resolver-rules=MAP ${PLAIN_HOST} 127.0.0.1`] },
});

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-clip-"));
  reader = path.join(tmp, "rawkeys.js").replace(/\\/g, "/");
  fs.writeFileSync(reader, `
process.stdin.setRawMode(true);
process.stdin.resume();
process.stdout.write("READY\\r\\n");
process.stdin.on("data", (d) => {
  for (let i = 0; i < d.length; i += 16) {
    process.stdout.write("GOT<" + [...d.subarray(i, i + 16)].map((b) => b.toString(16).padStart(2, "0")).join(" ") + ">\\r\\n");
  }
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

// --- the system clipboard, through a page of its own ------------------------
// A second tab on the secure origin reads and writes the clipboard, so
// the page under test is never asked about what it did.
async function clipboardOf(context) {
  const helper = await context.newPage();
  await helper.goto(`${base}/version?token=${TOKEN}`); // any document of the secure origin
  return {
    async write(text) {
      await helper.bringToFront();
      await helper.evaluate((t) => navigator.clipboard.writeText(t), text);
    },
    async read() {
      await helper.bringToFront();
      return helper.evaluate(() => navigator.clipboard.readText());
    },
  };
}

const allText = (page) => page.evaluate(() => term.scrollbackText() + "\n" + term.screenText());
// The bytes the reader got, one entry per line it printed.
const got = async (page) => [...(await allText(page)).matchAll(/GOT<([0-9a-f ]*)>/g)]
  .map((m) => Buffer.from(m[1].split(" ").filter(Boolean).map((h) => parseInt(h, 16))));
// What arrived after the first `from` entries, as text.
const arrived = async (page, from) => Buffer.concat((await got(page)).slice(from)).toString("utf8");

// Deny one clipboard permission to the page's origin, really (the
// browser then refuses the API call), as a person can in the site's
// settings.
async function deny(context, page, name) {
  await context.clearPermissions(); // the grant of this file's settings would win
  const cdp = await context.newCDPSession(page);
  await cdp.send("Browser.setPermission", { permission: { name }, setting: "denied", origin: base });
}

async function openWithReader(page, origin) {
  await page.goto(`${origin || base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.waitForTimeout(1500); // the shell's line editor is up
  await page.keyboard.type(`node "${reader}"`);
  await page.keyboard.press("Enter");
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
}

// What was pasted arrives once: the text, and after a pause still only it.
async function arrivesOnce(page, from, text, where) {
  await expect.poll(() => arrived(page, from), { timeout: 5000, message: where }).toBe(text);
  await page.waitForTimeout(700); // a second delivery would have come by now
  expect(await arrived(page, from), `${where}: delivered more than once`).toBe(text);
}

// Issue #177, BT-009 FR-22: a paste of several lines into a program that
// has not turned bracketed paste on is asked about before anything is sent.
test.describe("a paste of several lines", () => {
  const LINES = "echo one\necho two\r\necho three\n";
  const dlg = (page) => page.locator("#pastedlg");

  test("is asked about with its number of lines; Paste sends it once, Cancel and Esc send nothing", async ({ page, context }) => {
    const clipboard = await clipboardOf(context);
    await openWithReader(page);
    await clipboard.write(LINES);
    await page.bringToFront();
    const from = (await got(page)).length;

    // The paste key: the question, and nothing sent.
    await page.locator("#termwrap").click();
    await page.keyboard.press(PRESS_PASTE);
    await expect(dlg(page)).toBeVisible();
    await expect(page.locator("#pastetitle")).toHaveText("Paste 3 lines?");
    await expect(page.locator("#pastetext")).toHaveText("echo one\necho two\necho three");
    await page.screenshot({ path: test.info().outputPath("paste-question.png") });
    // Esc: not pasted. Keys typed while it was asked went nowhere.
    await page.keyboard.press("Escape");
    await expect(dlg(page)).toBeHidden();
    await expect(page.locator("#ime")).toBeFocused();
    await page.waitForTimeout(500);
    expect(await arrived(page, from)).toBe("");

    // The Paste button of the header: asked as well; Cancel sends nothing.
    await page.locator("#paste").click();
    await expect(dlg(page)).toBeVisible();
    await expect(page.locator("#prognote")).not.toHaveText("Pasted");
    // (A second paste while one is asked about is not a second question, and is not sent.)
    await page.keyboard.press(PRESS_PASTE);
    await page.locator("#pastecancel").click();
    await expect(dlg(page)).toBeHidden();
    await page.waitForTimeout(500);
    expect(await arrived(page, from)).toBe("");

    // Ctrl+Shift+V, answered with Paste (it has the focus: Enter): sent
    // once, each line with its Enter.
    await page.keyboard.press("Control+Shift+V");
    await expect(dlg(page)).toBeVisible();
    await expect(page.locator("#pasteok")).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(dlg(page)).toBeHidden();
    await arrivesOnce(page, from, "echo one\recho two\recho three\r", "after Paste");
    await expect(page.locator("#ime")).toBeFocused();

    // One line that ends in a line break runs as it is pasted: asked about.
    await clipboard.write("rm -rf nothing\n");
    await page.bringToFront();
    await page.locator("#termwrap").click();
    await page.keyboard.press(PRESS_PASTE);
    await expect(page.locator("#pastetitle")).toHaveText("Paste 1 line and run it?");
    await page.keyboard.press("Escape");
  });

  test("is not asked about when it runs nothing by itself: one line, or a program that takes pastes as pastes", async ({ page, context }) => {
    const clipboard = await clipboardOf(context);
    await openWithReader(page);
    // One line without a line break.
    let from = (await got(page)).length;
    await clipboard.write("just-one-line");
    await page.bringToFront();
    await page.locator("#termwrap").click();
    await page.keyboard.press(PRESS_PASTE);
    await arrivesOnce(page, from, "just-one-line", "one line");
    await expect(dlg(page)).toBeHidden();
    // The program has turned bracketed paste on (as a shell's line editor
    // does): the lines arrive as one paste, between the markers.
    await page.evaluate(() => term.feed("\x1b[?2004h"));
    from = (await got(page)).length;
    await clipboard.write(LINES);
    await page.bringToFront();
    await page.locator("#termwrap").click();
    await page.keyboard.press(PRESS_PASTE);
    await expect.poll(() => arrived(page, from), { timeout: 5000 }).toContain("echo three");
    await expect(dlg(page)).toBeHidden();
    expect((await arrived(page, from)).replace(/\x1b\[20[01]~/g, "").replace(/\r/g, "\n")).toBe("echo one\necho two\necho three\n");
  });

  test("that is asked about is dropped when its session goes away", async ({ page, context }) => {
    const clipboard = await clipboardOf(context);
    await openWithReader(page);
    await clipboard.write(LINES);
    await page.bringToFront();
    await page.locator("#termwrap").click();
    await page.keyboard.press(PRESS_PASTE);
    await expect(dlg(page)).toBeVisible();
    // The tab is closed elsewhere while the question is open.
    const list = await (await fetch(`${base}/sessions`, { headers: { Authorization: `Bearer ${TOKEN}` } })).json();
    await fetch(`${base}/sessions/${list[0].id}`, { method: "DELETE", headers: { Authorization: `Bearer ${TOKEN}` } });
    await expect(dlg(page)).toBeHidden();
  });
});
test.describe("on a secure origin (navigator.clipboard is there)", () => {
  test("Copy screen puts the screen's text on the clipboard, with no blank lines after it", async ({ page, context }) => {
    const clipboard = await clipboardOf(context);
    await clipboard.write("before-the-copy");
    await openWithReader(page);
    await page.bringToFront();
    await page.locator("#more").click();
    await page.locator("#copyscreen").click();
    await expect(page.locator("#prognote")).toHaveText("Copied");
    const text = await clipboard.read();
    expect(text).toContain("READY");
    expect(text).not.toContain("before-the-copy");
    expect(text, "the copy ends with the last line that has text").toMatch(/READY$/);
  });

  test("the Paste button delivers the clipboard's text, once", async ({ page, context }) => {
    const clipboard = await clipboardOf(context);
    await openWithReader(page);
    const from = (await got(page)).length;
    await clipboard.write("paste-by-button");
    await page.bringToFront();
    await page.locator("#paste").click();
    await arrivesOnce(page, from, "paste-by-button", "the Paste button");
    await expect(page.locator("#ime")).toBeFocused();
  });

  test("Ctrl+V delivers the clipboard's text once, wherever the focus is", async ({ page, context }) => {
    const clipboard = await clipboardOf(context);
    await openWithReader(page);

    // In the terminal's input field.
    let from = (await got(page)).length;
    await clipboard.write("paste-A");
    await page.bringToFront();
    await page.locator("#termwrap").click();
    await expect(page.locator("#ime")).toBeFocused();
    await page.keyboard.press(PRESS_PASTE);
    await arrivesOnce(page, from, "paste-A", "Ctrl+V in the terminal");

    // With nothing focused (as after selecting text with the mouse).
    from = (await got(page)).length;
    await clipboard.write("paste-B");
    await page.bringToFront();
    await page.evaluate(() => document.activeElement.blur());
    await page.keyboard.press(PRESS_PASTE);
    await arrivesOnce(page, from, "paste-B", "Ctrl+V with nothing focused");

    // Ctrl+Shift+V.
    from = (await got(page)).length;
    await clipboard.write("paste-C");
    await page.bringToFront();
    await page.locator("#termwrap").click();
    await page.keyboard.press("ControlOrMeta+Shift+V");
    await arrivesOnce(page, from, "paste-C", "Ctrl+Shift+V");
  });

  test("lines are pasted as they are on the clipboard: no line is added", async ({ page, context }) => {
    const clipboard = await clipboardOf(context);
    await openWithReader(page);
    const from = (await got(page)).length;
    await clipboard.write("one\r\ntwo\nthree");
    await page.bringToFront();
    await page.locator("#termwrap").click();
    await page.keyboard.press(PRESS_PASTE);
    // (Several lines, and the reader takes them as typing: asked about first.)
    await expect(page.locator("#pastetitle")).toHaveText("Paste 3 lines?");
    await page.locator("#pasteok").click();
    // The reader has not asked for bracketed paste: each line end is one CR.
    await arrivesOnce(page, from, "one\rtwo\rthree", "three lines");
  });

  test("what Copy screen copied pastes back without a run of empty lines", async ({ page, context }) => {
    const clipboard = await clipboardOf(context);
    await openWithReader(page);
    await page.bringToFront();
    await page.locator("#more").click();
    await page.locator("#copyscreen").click();
    await expect(page.locator("#prognote")).toHaveText("Copied");
    const copied = await clipboard.read();
    const from = (await got(page)).length;
    await page.bringToFront();
    await page.locator("#paste").click();
    await page.locator("#pasteok").click(); // (several lines: asked about first)
    await expect.poll(() => arrived(page, from), { timeout: 5000 }).toContain("READY");
    await page.waitForTimeout(700);
    const pasted = await arrived(page, from);
    expect(pasted).toBe(copied.replace(/\r?\n/g, "\r"));
    expect(pasted, "no line end after the last line").not.toMatch(/\r$/);
  });

  test("a paste into the tab's name field goes into that field, not to the program", async ({ page, context }) => {
    const clipboard = await clipboardOf(context);
    await openWithReader(page);
    const from = (await got(page)).length;
    await clipboard.write("a-name");
    await page.bringToFront();
    await page.locator("#tabs .tab").first().dblclick();
    await expect(page.locator("#renameinput")).toBeFocused();
    await page.keyboard.press(PRESS_ALL);
    await page.keyboard.press(PRESS_PASTE);
    await expect(page.locator("#renameinput")).toHaveValue("a-name");
    await page.keyboard.press("Escape");
    await page.waitForTimeout(500);
    expect(await arrived(page, from)).toBe("");
  });

  test("when nothing reaches the clipboard, Copy screen does not say Copied", async ({ page, context }) => {
    // The one failure here that is put in by hand: this browser cannot be
    // made to refuse a write from a page it shows (a denied permission
    // and a document without the focus were both tried). So the page's
    // two ways of copying are made to fail as they fail elsewhere:
    // writeText rejects, and the copy command reports success without
    // copying (what it does when it has nothing selected). What is
    // checked is real: the clipboard still holds what it held.
    const clipboard = await clipboardOf(context);
    await openWithReader(page);
    await clipboard.write("before-the-copy");
    await page.bringToFront();
    await page.evaluate(() => {
      navigator.clipboard.writeText = () => Promise.reject(new DOMException("refused", "NotAllowedError"));
      document.execCommand = () => true;
    });
    await page.locator("#more").click();
    await page.locator("#copyscreen").click();
    await expect(page.locator("#prognote")).toHaveText("Copy failed");
    await expect(page.locator("#clipnote")).toContainText("nothing was copied");
    expect(await clipboard.read()).toBe("before-the-copy");

    // The note's advice is followed — the text is selected and copied
    // with the browser's own copy — and that works: the note goes.
    await expect(page.locator("#term")).toContainText("READY");
    await page.evaluate(() => {
      const range = document.createRange();
      range.selectNodeContents(document.getElementById("term"));
      const selection = window.getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
    });
    await page.keyboard.press(PRESS_COPY);
    await expect(page.locator("#clipnote")).toBeHidden();
    expect(await clipboard.read()).toMatch(/READY$/);
  });

  test("when the browser refuses the page's clipboard read, the Paste button says so, and Ctrl+V still pastes", async ({ page, context }) => {
    const clipboard = await clipboardOf(context);
    await openWithReader(page);
    const from = (await got(page)).length;
    await clipboard.write("paste-refused");
    await page.bringToFront();
    await deny(context, page, "clipboard-read");
    await page.locator("#paste").click();
    const note = page.locator("#clipnote");
    await expect(note).toBeVisible();
    await expect(note).toContainText("did not let this page read the clipboard");
    await expect(note).toContainText(PASTE_KEY);
    await page.waitForTimeout(1500); // it does not flash by
    await expect(note).toBeVisible();
    expect(await arrived(page, from)).toBe("");
    await expect(page.locator("#ime")).toBeFocused();
    await page.keyboard.press(PRESS_PASTE);
    await arrivesOnce(page, from, "paste-refused", "Ctrl+V after the refusal");
    await expect(note).toBeHidden();
  });

  test("a selection copied with Ctrl+C is the selected text, with no blank lines after it", async ({ page, context }) => {
    const clipboard = await clipboardOf(context);
    await clipboard.write("before-the-copy");
    await openWithReader(page);
    await page.bringToFront();
    // (The page draws on animation frames, and had none while the
    // clipboard's tab was in front.)
    await expect(page.locator("#term")).toContainText("READY");
    // Everything on the screen is selected, the empty rows below the text
    // included (as a drag to the bottom of the window selects them).
    await page.evaluate(() => {
      const range = document.createRange();
      range.selectNodeContents(document.getElementById("term"));
      const selection = window.getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
    });
    const from = (await got(page)).length;
    await page.keyboard.press(PRESS_COPY);
    await expect.poll(() => clipboard.read(), { timeout: 5000 }).toMatch(/READY$/);
    await page.bringToFront();
    expect(await arrived(page, from), "Ctrl+C on a selection copies and is not sent to the program").toBe("");
  });
});

test.describe("on a plain-http origin that is not this machine's own name (no navigator.clipboard)", () => {
  test("the page has no clipboard API there", async ({ page }) => {
    await page.goto(`${plainBase}/?token=${TOKEN}&session=new`);
    expect(await page.evaluate(() => window.isSecureContext)).toBe(false);
    expect(await page.evaluate(() => !!navigator.clipboard)).toBe(false);
  });

  test("Copy screen still puts the screen's text on the clipboard", async ({ page, context }) => {
    const clipboard = await clipboardOf(context);
    await clipboard.write("before-the-copy");
    await openWithReader(page, plainBase);
    await page.bringToFront();
    await page.locator("#more").click();
    await page.locator("#copyscreen").click();
    await expect(page.locator("#prognote")).toHaveText("Copied");
    expect(await clipboard.read()).toMatch(/READY$/);
  });

  test("Ctrl+V still delivers the clipboard's text, once", async ({ page, context }) => {
    const clipboard = await clipboardOf(context);
    await openWithReader(page, plainBase);
    const from = (await got(page)).length;
    await clipboard.write("paste-plain");
    await page.bringToFront();
    await page.locator("#termwrap").click();
    await page.keyboard.press(PRESS_PASTE);
    await arrivesOnce(page, from, "paste-plain", "Ctrl+V on a plain-http origin");
  });

  test("the Paste button cannot read the clipboard there, and says so and what to do instead", async ({ page, context }) => {
    const clipboard = await clipboardOf(context);
    await openWithReader(page, plainBase);
    const from = (await got(page)).length;
    await clipboard.write("paste-by-button");
    await page.bringToFront();
    await page.locator("#paste").click();
    // It stays on the page (not a label that flashes by), names the cause
    // and the key that works.
    const note = page.locator("#clipnote");
    await expect(note).toBeVisible();
    await expect(note).toContainText(PASTE_KEY);
    await page.waitForTimeout(1500);
    await expect(note).toBeVisible();
    expect(await arrived(page, from)).toBe("");
    // The focus is in the terminal, so that Ctrl+V does it at once.
    await expect(page.locator("#ime")).toBeFocused();
    await page.keyboard.press(PRESS_PASTE);
    await arrivesOnce(page, from, "paste-by-button", "Ctrl+V after the note");
    await expect(note).toBeHidden();
  });
});

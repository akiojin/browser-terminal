// The screen is a grid: every character sits in its own cell, at
// column × cell width, whatever width the font gives its glyph.
//
// A local terminal draws that way. A page that lets text flow does not:
// a glyph that comes from another font (block elements, box drawing,
// Japanese) has that font's width, and everything after it on the line
// is shifted — which is how the Claude Code logo, three rows of block
// elements, came out distorted.
//
// The program in the shell prints fixed lines; the checks measure where
// the browser really put each character.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
let server, tmp, base, printer;

// The logo as Claude Code prints it at its start (block elements only),
// then lines of other kinds of characters.
const LOGO = [
  " ▐▛███▜▌   Claude Code",
  "▝▜█████▛▘  Fable",
  "  ▘▘ ▝▝    here",
];
const LINES = [
  ...LOGO,
  "0123456789abcdefghij|end",
  "┌──┐ box │ └──┘|end",
  "日本語 abc テスト|end",
  "░▒▓█ ▁▂▃▄▅▆▇ ▏▎▍▌▋▊▉|end",
  "✻ ⏵⏵ ❯ ●|end",
];

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-grid-"));
  printer = path.join(tmp, "print.js").replace(/\\/g, "/");
  fs.writeFileSync(printer, `
process.stdout.write("\\x1b[2J\\x1b[H");
for (const line of ${JSON.stringify(LINES)}) process.stdout.write(line + "\\r\\n");
process.stdout.write("PRINTED\\r\\n");
setInterval(() => {}, 1000); // stay: the prompt does not come back over the lines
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

async function openWithLines(page) {
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.waitForTimeout(1500); // the shell's line editor is up
  await page.keyboard.type(`node "${printer}"`);
  await page.keyboard.press("Enter");
  await expect(page.locator("#term")).toContainText("PRINTED", { timeout: 30000 });
  await page.waitForTimeout(300);
}

// What a test feeds to the page alone, the session does not know of. The
// console of Windows answers a change of size with its own screen (BT-009
// FR-9), and that would take the place of it: from here on the page's
// screen hears nothing from the session.
const cutOff = (page) => page.evaluate(() => { term.feed = () => {}; });

// Where the browser put every character of the screen's first rows:
// for each row, [{ ch, col, cells, left, right }] with left and right
// relative to the row's left edge, in CSS pixels. `col` comes from the
// terminal's own grid (a wide character takes two cells).
const placed = (page, rows) => page.evaluate((rows) => {
  const out = [];
  const rowEls = [...document.querySelectorAll("#term .trow")];
  for (let y = 0; y < rows; y++) {
    const rowEl = rowEls[y];
    const origin = rowEl.getBoundingClientRect().left;
    const cells = [];
    for (let x = 0; x < term.cols; x++) { const c = term.grid[y][x]; if (c && c.w !== 0) cells.push({ col: x, cells: c.w, ch: c.t }); }
    // The characters the row shows, in order, each with its box.
    const shown = [];
    const walker = document.createTreeWalker(rowEl, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      let at = 0;
      for (const ch of node.data) {
        const range = document.createRange();
        range.setStart(node, at); range.setEnd(node, at + ch.length);
        const box = range.getBoundingClientRect();
        shown.push({ ch, left: box.left - origin, right: box.right - origin });
        at += ch.length;
      }
    }
    out.push(cells.map((cell, i) => ({ ...cell, shown: shown[i] ? shown[i].ch : null, left: shown[i] ? shown[i].left : null, right: shown[i] ? shown[i].right : null })));
  }
  return { rows: out, cellWidth: charW, rowHeight: lineH, dpr: window.devicePixelRatio };
}, rows);

test("every character starts at its column, whatever its glyph's width", async ({ page }) => {
  await openWithLines(page);
  const { rows, cellWidth } = await placed(page, LINES.length);
  const off = [];
  rows.forEach((row, y) => {
    for (const cell of row) {
      if (cell.ch === " ") continue; // a space has nothing to be out of place
      expect(cell.shown, `row ${y}, column ${cell.col}`).toBe(cell.ch);
      // The glyph may be narrower or wider than its cell (it is centred
      // in it); its middle is the cell's middle.
      const middle = (cell.left + cell.right) / 2;
      const want = (cell.col + cell.cells / 2) * cellWidth;
      if (Math.abs(middle - want) > 1) off.push(`row ${y} col ${cell.col} ${JSON.stringify(cell.ch)}: middle at ${middle.toFixed(2)}, cell's at ${want.toFixed(2)}`);
    }
  });
  expect(off, "characters that are not in their cells").toEqual([]);
});

test("the text after the logo's blocks starts in the same column the terminal has it in", async ({ page }) => {
  await openWithLines(page);
  const { rows, cellWidth } = await placed(page, 3);
  const startOf = (row, word) => {
    const text = row.map((c) => c.ch).join("");
    const cell = row[[...text].length - [...text.slice(text.indexOf(word))].length];
    return { col: cell.col, left: cell.left };
  };
  for (const [y, word] of [[0, "Claude"], [1, "Fable"], [2, "here"]]) {
    const at = startOf(rows[y], word);
    expect(Math.abs(at.left - at.col * cellWidth), `row ${y}: "${word}" is ${(at.left - at.col * cellWidth).toFixed(2)}px from column ${at.col}`).toBeLessThanOrEqual(1);
  }
});

test("a cell is a whole number of device pixels wide and high, so blocks meet without seams", async ({ page }) => {
  await openWithLines(page);
  const { cellWidth, rowHeight, dpr } = await placed(page, 1);
  expect(Math.abs(cellWidth * dpr - Math.round(cellWidth * dpr))).toBeLessThan(0.01);
  expect(Math.abs(rowHeight * dpr - Math.round(rowHeight * dpr))).toBeLessThan(0.01);
  // The rows really are that high, and the ruler line really is that wide.
  const measured = await page.evaluate(() => {
    const rowEls = [...document.querySelectorAll("#term .trow")];
    return { rowStep: rowEls[1].getBoundingClientRect().top - rowEls[0].getBoundingClientRect().top };
  });
  expect(Math.abs(measured.rowStep - rowHeight)).toBeLessThan(0.01);
});

test("the logo's blocks are drawn cell by cell: full blocks touch their neighbours on every side", async ({ page }) => {
  await openWithLines(page);
  // What is painted for the block elements of the first two rows.
  const blocks = await page.evaluate(() => {
    const rowEls = [...document.querySelectorAll("#term .trow")];
    return [0, 1].map((y) => {
      const origin = rowEls[y].getBoundingClientRect();
      return [...rowEls[y].querySelectorAll(".blkseg")].map((el) => {
        const b = el.getBoundingClientRect();
        return { left: b.left - origin.left, right: b.right - origin.left, top: b.top - origin.top, bottom: b.bottom - origin.top, rowTop: origin.top, rowBottom: origin.bottom };
      });
    });
  });
  const { cellWidth, rowHeight } = await placed(page, 1);
  expect(blocks[0].length, "row 0 paints its block elements").toBeGreaterThan(0);
  // Row 1 is "▝▜█████▛▘": its five full blocks are columns 2 – 6, each
  // one painted from its cell's left edge to its right edge and from the
  // row's top to its bottom.
  for (let col = 2; col <= 6; col++) {
    const cell = blocks[1].find((b) => Math.abs(b.left - col * cellWidth) < 0.01 && Math.abs(b.right - (col + 1) * cellWidth) < 0.01);
    expect(cell, `row 1, column ${col}: a block from ${col * cellWidth} to ${(col + 1) * cellWidth}`).toBeTruthy();
    expect(Math.abs(cell.top)).toBeLessThan(0.01);
    expect(Math.abs(cell.bottom - rowHeight)).toBeLessThan(0.01);
  }
});

test("copying the logo still gives its characters", async ({ page }) => {
  await openWithLines(page);
  const text = await page.evaluate(() => term.screenText());
  for (const line of LOGO) expect(text).toContain(line.trimEnd());
  // And the row's own text (what a selection takes) has them too.
  const rowText = await page.evaluate(() => document.querySelectorAll("#term .trow")[1].textContent);
  expect(rowText.trimEnd()).toBe(LOGO[1]);
});

// Issue #179 (BT-009 FR-27): concealed text is there and not seen; blinking text blinks.
test("concealed text is not seen but is still the row's text, and blinking text blinks", async ({ page }) => {
  await openWithLines(page);
  await page.evaluate(() => { term.feed("\x1b[2J\x1b[Hseen \x1b[8mhidden\x1b[28m after \x1b[5mblinks\x1b[0m end"); requestRender(); });
  const span = (text) => page.locator("#term .trow span", { hasText: new RegExp("^" + text + "$") }).first();
  await expect(span("hidden")).toHaveCount(1);
  const painted = (text) => span(text).evaluate((el) => { const cs = getComputedStyle(el); return { color: cs.color, animation: cs.animationName }; });
  expect((await painted("hidden")).color).toBe("rgba(0, 0, 0, 0)");
  expect((await painted("blinks")).animation).toBe("tblink");
  expect((await painted("hidden")).animation).toBe("none");
  const row = await page.evaluate(() => document.querySelectorAll("#term .trow")[0].textContent);
  expect(row.trimEnd()).toBe("seen hidden after blinks end");
  expect(await page.evaluate(() => term.screenText().split("\n")[0])).toBe("seen hidden after blinks end");
  // A block element is drawn as a shape of its own: the shape blinks too.
  await page.evaluate(() => { term.feed("\r\n\x1b[5m\u2588\x1b[0m\u2588"); requestRender(); });
  const shapes = () => page.evaluate(() => Array.from(document.querySelectorAll("#term .trow")[1].querySelectorAll(".blkseg")).map((el) => getComputedStyle(el).animationName));
  await expect.poll(shapes).toEqual(["tblink", "none"]);
  // With less motion asked for, nothing blinks.
  await page.emulateMedia({ reducedMotion: "reduce" });
  expect((await painted("blinks")).animation).toBe("none");
  expect(await shapes()).toEqual(["none", "none"]);
});

// Issue #179 (BT-009 FR-27 item 9): what follows a wide character is in its column.
test("the character after an emoji is in the column the grid gives it", async ({ page }) => {
  await openWithLines(page);
  const lines = ["abx", "\u3042x", "\u{1F680}x", "\u2705x", "\u{1FAE0}x", "\u231Ax", "\u{1F468}\u200D\u{1F469}\u200D\u{1F467}x", "\u{1F1EF}\u{1F1F5}x", "\u{1F44D}\u{1F3FD}x"];
  await page.evaluate((lines) => { term.feed("\x1b[2J\x1b[H" + lines.join("\r\n")); requestRender(); }, lines);
  await page.waitForTimeout(300);
  const measured = await page.evaluate(() => {
    const out = [];
    for (const row of document.querySelectorAll("#term .trow")) {
      const walker = document.createTreeWalker(row, NodeFilter.SHOW_TEXT);
      let found = null;
      for (let n = walker.nextNode(); n && found === null; n = walker.nextNode()) {
        const at = n.nodeValue.indexOf("x");
        if (at >= 0) { const r = document.createRange(); r.setStart(n, at); r.setEnd(n, at + 1); found = r.getBoundingClientRect().left - row.getBoundingClientRect().left; }
      }
      if (found !== null) out.push(found);
    }
    return { xs: out, charW };
  });
  await page.screenshot({ path: test.info().outputPath("emoji-columns.png") });
  expect(measured.xs.length).toBe(lines.length);
  // The columns: 2, 2, 2, 2, 2, 2, 6 (three emoji), 2 (a flag), 4 (an emoji and its tone).
  const columns = [2, 2, 2, 2, 2, 2, 6, 2, 4];
  const pad = measured.xs[0] - 2 * measured.charW;
  measured.xs.forEach((x, i) => expect(Math.abs(x - pad - columns[i] * measured.charW), `row ${i}: x at column ${columns[i]}`).toBeLessThan(1));
});

// Issue #324: the idle program sends no replacement text on resize.
test("narrowing the window repaints the entire line without fresh output", async ({ page }) => {
  await openWithLines(page);
  const wide = page.viewportSize();
  const line = await page.evaluate(() => {
    const text = "x".repeat(term.cols - 5) + "TAIL";
    term.feed("\x1b[2J\x1b[H" + text);
    requestRender();
    return text;
  });
  const rows = page.locator("#term .trow");
  const drawn = () => rows.evaluateAll(els => els.map(el => el.textContent.trimEnd()).filter(Boolean));
  await expect.poll(drawn).toEqual([line]);
  await cutOff(page);
  await page.setViewportSize({ ...wide, width: 780 });
  await expect.poll(() => page.evaluate(() => term.cols)).toBeLessThan(line.length);
  const cols = await page.evaluate(() => term.cols);
  const wrapped = [];
  for (let i = 0; i < line.length; i += cols) wrapped.push(line.slice(i, i + cols));
  await expect.poll(drawn).toEqual(wrapped);
  await page.setViewportSize(wide);
  await expect.poll(drawn).toEqual([line]);
});

test("resizing repaints the background of a compact history row", async ({ page }) => {
  await openWithLines(page);
  await page.evaluate(() => {
    term.feed("\x1b[2J\x1b[H\x1b[41mX\x1b[0m" + "\r\n".repeat(term.rows));
    viewOffset = 1;
    requestRender();
  });
  const width = () => page.locator("#term .trow").first().locator(".bgseg").evaluate(el => el.getBoundingClientRect().width);
  const before = await width();
  await page.setViewportSize({ ...page.viewportSize(), width: 780 });
  await expect.poll(width).toBeLessThan(before);
  expect(await width()).toBeCloseTo(await page.evaluate(() => term.cols * charW), 0);
});

test("a narrower window folds the history too: scrolled up, the end of a long line is shown (#326)", async ({ page }) => {
  await openWithLines(page);
  const wide = page.viewportSize();
  const line = await page.evaluate(() => {
    const text = "HEAD" + "x".repeat(term.cols - 10) + "TAIL";
    // Long lines above and below it, so that the view has to move with it.
    const other = ("y".repeat(term.cols - 5) + "\r\n").repeat(30);
    term.feed("\x1b[2J\x1b[H" + other + text + "\r\n" + other + "\r\n".repeat(term.rows));
    const at = term.scrollback.findIndex((row) => term.rowText(row) === text);
    term.sbAdded = 0; // (the view is put there after they came)
    viewOffset = term.scrollback.length - at;
    requestRender();
    return text;
  });
  const rows = page.locator("#term .trow");
  const top = (n) => rows.evaluateAll((els, n) => els.slice(0, n).map((el) => el.textContent.trimEnd()).join(""), n);
  await expect.poll(() => top(1)).toBe(line);
  await page.setViewportSize({ ...wide, width: 780 });
  await expect.poll(() => page.evaluate(() => term.cols)).toBeLessThan(line.length);
  const folded = await page.evaluate((n) => Math.ceil(n / term.cols), line.length);
  await expect.poll(() => top(folded)).toBe(line);
  await page.setViewportSize(wide);
  await expect.poll(() => top(1)).toBe(line);
});

test("the current match of the search stays the same one when the window's width changes (#326)", async ({ page }) => {
  await openWithLines(page);
  const wide = page.viewportSize();
  await page.evaluate(() => {
    let out = "\x1b[2J\x1b[H";
    for (let i = 0; i < 40; i++) out += "z".repeat(term.cols - 12) + "needle" + i + "\r\n";
    term.feed(out + "\r\n".repeat(term.rows));
    requestRender();
  });
  await page.keyboard.press("Control+Shift+F");
  await page.locator("#findq").fill("needle");
  const count = page.locator("#findcount");
  await expect(count).toHaveText("40 / 40");
  for (let i = 0; i < 15; i++) await page.keyboard.press("Enter");
  await expect(count).toHaveText("25 / 40");
  const cols = await page.evaluate(() => term.cols);
  await page.setViewportSize({ ...wide, width: 780 });
  await expect.poll(() => page.evaluate(() => term.cols)).toBeLessThan(cols);
  await expect(count).toHaveText("25 / 40");
  await page.setViewportSize(wide);
  await expect.poll(() => page.evaluate(() => term.cols)).toBe(cols);
  await expect(count).toHaveText("25 / 40");
});

test("a match on the screen stays the current one when the window's width changes (#333)", async ({ page }) => {
  await openWithLines(page);
  const wide = page.viewportSize();
  await page.evaluate(() => {
    let out = "\x1b[2J\x1b[H";
    for (let i = 0; i < 12; i++) out += "z".repeat(term.cols - 12) + "needle" + i + "\r\n";
    term.feed(out);
    requestRender();
  });
  await page.keyboard.press("Control+Shift+F");
  await page.locator("#findq").fill("needle");
  const count = page.locator("#findcount");
  await expect(count).toHaveText("12 / 12");
  for (let i = 0; i < 6; i++) await page.keyboard.press("Enter");
  await expect(count).toHaveText("6 / 12");
  await cutOff(page);
  const cols = await page.evaluate(() => term.cols);
  for (const width of [780, 1000, 780]) {
    await page.setViewportSize({ ...wide, width });
    await expect.poll(() => page.evaluate(() => term.cols)).toBeLessThan(cols);
    await page.waitForTimeout(400); // (the window has settled, and was painted)
    await expect(count).toHaveText("6 / 12");
  }
  await page.setViewportSize(wide);
  await expect.poll(() => page.evaluate(() => term.cols)).toBe(cols);
  await expect(count).toHaveText("6 / 12");
});

test("zsh's prompt does not join output that ended without a newline when the window gets wider (#333)", async ({ page }) => {
  test.skip(!fs.existsSync("/bin/zsh"), "needs zsh");
  const wide = page.viewportSize();
  await page.setViewportSize({ ...wide, width: 780 });
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  const lines = () => page.evaluate(() => [...term.scrollback, ...term.grid].map((row) => term.rowText(row).trimEnd()));
  await expect.poll(async () => (await lines()).join("").length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.waitForTimeout(1500); // the shell's line editor is up
  await page.keyboard.type("PS1='P> ' exec /bin/zsh -f");
  await page.keyboard.press("Enter");
  await expect.poll(async () => (await lines()).includes("P>"), { timeout: 30000 }).toBe(true);
  const cols = await page.evaluate(() => term.cols);
  const resize = async (size, wider) => {
    await page.setViewportSize(size);
    await expect.poll(() => page.evaluate((cols) => term.cols > cols, cols)).toBe(wider);
    await page.waitForTimeout(800); // (zsh has painted its prompt again)
  };
  await page.keyboard.type("printf abc");
  await page.keyboard.press("Enter");
  await expect.poll(lines).toContain("abc%");
  await resize(wide, true); // the output is right above the prompt
  expect(await lines()).toContain("abc%");
  await resize({ ...wide, width: 780 }, false);
  await page.keyboard.type("printf def");
  await page.keyboard.press("Enter");
  await expect.poll(lines).toContain("def%");
  await page.keyboard.type("echo AFTER; seq 1 60");
  await page.keyboard.press("Enter");
  await expect.poll(lines).toContain("60");
  await resize(wide, true); // … and it is in the history
  expect(await lines()).toEqual(expect.arrayContaining(["def%", "P> echo AFTER; seq 1 60"]));
});

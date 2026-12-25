// The mouse reaches a program that asked for mouse reports (Issue #112),
// in a real browser against the Rust server (built in rust/: `cargo build`;
// BT_E2E_SERVER names another binary):
//  - a click on something the program drew works (the program here draws
//    a "Back to bottom" button, as Codex does, and acts on a click on it);
//  - presses, releases and moves are reported by the mode the program
//    asked for (?1000 / ?1002 / ?1003), in its encoding (?1006 or the old
//    one), for the left, middle and right buttons;
//  - the wheel is still reported;
//  - without such a request, and with Shift held, the mouse selects text
//    in the page and the program hears nothing.
//
// The program is a raw-mode reader that sets the modes it is started
// with and appends every chunk of input it gets to a file, so the test
// reads exactly the bytes that arrived.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
let server, tmp, base, app, log;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

// The button the program draws: row 3, columns 5 to 22.
const BUTTON = { row: 3, col: 5, text: "[ Back to bottom ]" };

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-mouse-"));
  app = path.join(tmp, "mouseapp.js").replace(/\\/g, "/");
  log = path.join(tmp, "mouse.log");
  fs.writeFileSync(app, `
const fs = require("fs");
const modes = process.argv.slice(2);              // e.g. 1000 1006
const out = (s) => process.stdout.write(s);
const BUTTON = ${JSON.stringify(BUTTON)};
let clicks = 0, down = false;
function draw() {
  out("\\x1b[" + BUTTON.row + ";" + BUTTON.col + "H" + BUTTON.text);
  out("\\x1b[5;1H\\x1b[2Kclicks on the button: " + clicks + (clicks ? "  AT-BOTTOM-" + clicks : ""));
}
process.stdin.setRawMode(true);
process.stdin.resume();
out("\\x1b[?1049h\\x1b[2J\\x1b[1;1HMOUSEAPP " + (modes.join("+") || "plain"));
for (const m of modes) out("\\x1b[?" + m + "h");
draw();
out("\\x1b[7;1HREADY");
process.stdin.on("data", (d) => {
  fs.appendFileSync(${JSON.stringify(log)}, [...d].map((b) => b.toString(16).padStart(2, "0")).join(" ") + "\\n");
  const s = d.toString("latin1");
  if (s === "q") {
    for (const m of modes) out("\\x1b[?" + m + "l");
    out("\\x1b[?1049l");
    process.exit(0);
  }
  // A click on the button: the left button pressed and let go on it.
  for (const m of s.matchAll(/\\x1b\\[<(\\d+);(\\d+);(\\d+)([Mm])/g)) {
    const on = +m[3] === BUTTON.row && +m[2] >= BUTTON.col && +m[2] < BUTTON.col + BUTTON.text.length;
    if (+m[1] === 0 && m[4] === "M") down = on;
    else if (+m[1] === 0 && m[4] === "m") { if (down && on) { clicks++; draw(); } down = false; }
  }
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

const screen = (page) => page.evaluate(() => term.screenText());
// What the program got since the log was last cleared, as hex bytes.
const gotHex = () => (fs.existsSync(log) ? fs.readFileSync(log, "utf8") : "").split("\n").filter(Boolean).join(" ");
const hex = (s) => [...Buffer.from(s, "latin1")].map((b) => b.toString(16).padStart(2, "0")).join(" ");
const clearLog = () => { try { fs.rmSync(log, { force: true }); } catch (e) { /* not there */ } };
async function expectGot(text, message) {
  await expect.poll(gotHex, { timeout: 5000, message }).toBe(hex(text));
}
// Nothing arrives: checked after input sent behind it has arrived.
async function expectNothingGot(page, message) {
  await page.keyboard.press("z");
  await expect.poll(gotHex, { timeout: 5000, message }).toBe(hex("z"));
  clearLog();
}

// A page with one session, the program running in it with these modes.
async function openWithApp(page, modes) {
  clearLog();
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.waitForTimeout(1500); // the shell's line editor is up
  await page.keyboard.type(`node "${app}" ${modes.join(" ")}`);
  await page.keyboard.press("Enter");
  await expect.poll(() => screen(page), { timeout: 30000 }).toContain("READY");
  await expect.poll(() => page.evaluate(() => [...term.mouseModes].sort().join(" "))).toBe([...modes].sort().join(" "));
}

// A point in a cell (1-based), in page pixels: its middle, or `inX` of the
// way across it.
const at = (page, col, row, inX = 0.5) => page.evaluate(([c, r, f]) => {
  const el = document.getElementById("term");
  const rect = el.getBoundingClientRect();
  const cs = getComputedStyle(el);
  return { x: rect.left + parseFloat(cs.paddingLeft) + (c - 1 + f) * charW, y: rect.top + parseFloat(cs.paddingTop) + (r - 0.5) * lineH };
}, [col, row, inX]);
async function moveTo(page, col, row, opts) { const p = await at(page, col, row); await page.mouse.move(p.x, p.y, opts); }
// A drag that selects text in the page: from the left edge of one cell to
// the left edge of another. (Chrome starts no selection from a press at
// the exact middle of a glyph when the pointer is driven by a test.)
async function dragSelect(page, col1, row1, col2, row2) {
  const from = await at(page, col1, row1, 0.2), to = await at(page, col2, row2, 0.2);
  await page.mouse.move(from.x, from.y);
  await page.mouse.down();
  await page.mouse.move(to.x, to.y, { steps: 8 });
  await page.mouse.up();
}
const selection = (page) => page.evaluate(() => String(window.getSelection()));

test("a click on what the program drew works: the Back to bottom button", async ({ page }) => {
  await openWithApp(page, [1000, 1006]);
  expect(await screen(page)).toContain(BUTTON.text);
  expect(await screen(page)).not.toContain("AT-BOTTOM");

  await moveTo(page, BUTTON.col + 3, BUTTON.row);
  await page.mouse.down();
  await page.mouse.up();
  await expect.poll(() => screen(page), { timeout: 5000 }).toContain("AT-BOTTOM-1");
  await expectGot(`\x1b[<0;${BUTTON.col + 3};${BUTTON.row}M\x1b[<0;${BUTTON.col + 3};${BUTTON.row}m`, "the click on the button");
  // The press selected nothing in the page, and typing still goes to the program.
  expect(await selection(page)).toBe("");
  clearLog();
  await expectNothingGot(page, "a key after the click");

  // Again, on the button's last cell; and beside it, which is not a click on it.
  await moveTo(page, BUTTON.col + BUTTON.text.length - 1, BUTTON.row);
  await page.mouse.down();
  await page.mouse.up();
  await expect.poll(() => screen(page), { timeout: 5000 }).toContain("AT-BOTTOM-2");
  clearLog();
  await moveTo(page, BUTTON.col + BUTTON.text.length, BUTTON.row);
  await page.mouse.down();
  await page.mouse.up();
  await expectGot(`\x1b[<0;${BUTTON.col + BUTTON.text.length};${BUTTON.row}M\x1b[<0;${BUTTON.col + BUTTON.text.length};${BUTTON.row}m`, "the click beside the button");
  expect(await screen(page)).toContain("AT-BOTTOM-2");
});

test("?1000 with ?1006: presses and releases of the three buttons, and no moves", async ({ page }) => {
  await openWithApp(page, [1000, 1006]);
  await moveTo(page, 10, 9);
  for (const [button, code] of [["left", 0], ["middle", 1], ["right", 2]]) {
    clearLog();
    await page.mouse.down({ button });
    await page.mouse.up({ button });
    await expectGot(`\x1b[<${code};10;9M\x1b[<${code};10;9m`, `the ${button} button`);
  }
  // A drag: the press where it began, the release where it ended, nothing between.
  clearLog();
  await page.mouse.down();
  await moveTo(page, 20, 12, { steps: 6 });
  await page.mouse.up();
  await expectGot("\x1b[<0;10;9M\x1b[<0;20;12m", "a drag under ?1000");
  // A move with no button says nothing.
  clearLog();
  await moveTo(page, 30, 4, { steps: 4 });
  await expectNothingGot(page, "a move under ?1000");
  // Ctrl and Alt are told to the program.
  await moveTo(page, 2, 2);
  await page.keyboard.down("Alt");
  await page.mouse.down();
  await page.mouse.up();
  await page.keyboard.up("Alt");
  await expectGot("\x1b[<8;2;2M\x1b[<8;2;2m", "a click with Alt");
});

test("?1000 in the old encoding: three bytes, and a release that names no button", async ({ page }) => {
  await openWithApp(page, [1000]);
  await moveTo(page, 12, 5);
  await page.mouse.down();
  await page.mouse.up();
  await expectGot("\x1b[M" + String.fromCharCode(32, 44, 37) + "\x1b[M" + String.fromCharCode(35, 44, 37), "the left button");
  clearLog();
  await page.mouse.down({ button: "right" });
  await page.mouse.up({ button: "right" });
  await expectGot("\x1b[M" + String.fromCharCode(34, 44, 37) + "\x1b[M" + String.fromCharCode(35, 44, 37), "the right button");
});

test("?1002: a drag is reported cell by cell; a move with no button is not", async ({ page }) => {
  await openWithApp(page, [1002, 1006]);
  await moveTo(page, 10, 9);
  await page.mouse.down();
  await moveTo(page, 11, 9);
  await moveTo(page, 12, 9);
  await moveTo(page, 12, 10);
  // A move inside the same cell says nothing new.
  const p = await at(page, 12, 10);
  await page.mouse.move(p.x + 1, p.y + 1);
  await page.mouse.up();
  await expectGot("\x1b[<0;10;9M\x1b[<32;11;9M\x1b[<32;12;9M\x1b[<32;12;10M\x1b[<0;12;10m", "a left drag under ?1002");
  expect(await selection(page)).toBe("");
  clearLog();
  await moveTo(page, 20, 4, { steps: 4 });
  await expectNothingGot(page, "a move with no button under ?1002");
  // The right button's drag carries its own code.
  await moveTo(page, 3, 3);
  await page.mouse.down({ button: "right" });
  await moveTo(page, 4, 3);
  await page.mouse.up({ button: "right" });
  await expectGot("\x1b[<2;3;3M\x1b[<34;4;3M\x1b[<2;4;3m", "a right drag under ?1002");
});

test("?1003: moves are reported with no button held, too", async ({ page }) => {
  await openWithApp(page, [1003, 1006]);
  await moveTo(page, 10, 9);
  await expectGot("\x1b[<35;10;9M", "the move onto the terminal");
  clearLog();
  await moveTo(page, 11, 9);
  await moveTo(page, 12, 9);
  await page.mouse.down();
  await moveTo(page, 13, 9);
  await page.mouse.up();
  await moveTo(page, 14, 9);
  await expectGot("\x1b[<35;11;9M\x1b[<35;12;9M\x1b[<0;12;9M\x1b[<32;13;9M\x1b[<0;13;9m\x1b[<35;14;9M", "moves and a drag under ?1003");
});

test("the wheel is still reported to a program with mouse reports", async ({ page }) => {
  await openWithApp(page, [1000, 1006]);
  await moveTo(page, 10, 9);
  await page.mouse.wheel(0, 400);
  await expect.poll(gotHex, { timeout: 5000 }).toContain(hex("\x1b[<65;10;9M"));
  await page.waitForTimeout(500);
  expect(gotHex().split(hex("\x1b[<65;10;9M")).join("").trim(), "wheel-down reports and nothing else").toBe("");
  clearLog();
  await page.mouse.wheel(0, -400);
  await expect.poll(gotHex, { timeout: 5000 }).toContain(hex("\x1b[<64;10;9M"));
});

test("with Shift held the mouse selects text in the page, and the program hears nothing", async ({ page }) => {
  await openWithApp(page, [1002, 1006]);
  await page.keyboard.down("Shift");
  await dragSelect(page, BUTTON.col, BUTTON.row, BUTTON.col + BUTTON.text.length, BUTTON.row);
  await page.keyboard.up("Shift");
  expect(await selection(page)).toContain("Back to bottom");
  expect(gotHex(), "what the program got of a Shift drag").toBe("");
  expect(await screen(page)).not.toContain("AT-BOTTOM");
  // The next plain click is the program's again, and the selection goes.
  await moveTo(page, 40, 10);
  await page.mouse.down();
  await page.mouse.up();
  await expectGot("\x1b[<0;40;10M\x1b[<0;40;10m", "the click after the selection");
  expect(await selection(page)).toBe("");
});

test("without a request for mouse reports the mouse selects text, as before", async ({ page }) => {
  await openWithApp(page, []);
  await dragSelect(page, BUTTON.col, BUTTON.row, BUTTON.col + BUTTON.text.length, BUTTON.row);
  expect(await selection(page)).toContain("Back to bottom");
  await page.mouse.down({ button: "middle" });
  await page.mouse.up({ button: "middle" });
  // (On Linux the middle button pastes what is selected; no report is that.)
  const pasted = process.platform === "linux" ? [hex(BUTTON.text)] : [];
  await page.waitForTimeout(300);
  expect(["", ...pasted], "what the program got of the mouse").toContain(gotHex());
  // ?1006 alone asks for nothing either.
  await page.keyboard.press("q");
  await expect.poll(() => page.evaluate(() => term.mouseModes.size)).toBe(0);
});

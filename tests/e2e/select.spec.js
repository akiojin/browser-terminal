// Selections: a box (Alt + drag), copy on select, copy with colours
// (Issue #192; BT-009 FR-40).
//
// The tabs' "shell" is a Node program that draws lines of known text, some
// of it coloured, and says what it was sent (profiles of the config; one
// of them asks for mouse reports). Against the Rust server built in rust/
// (`cargo build`; BT_E2E_SERVER names another binary).
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const AUTH = { Authorization: `Bearer ${TOKEN}` };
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
  tmp = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-select-")));
  const drawn = path.join(tmp, "drawn.js");
  fs.writeFileSync(drawn, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
const E = "\\x1b";
let out = E + "[2J" + E + "[H";
out += "alpha  one  1\\r\\n";
out += "beta   two  2\\r\\n";
out += "gamma  tri  3\\r\\n";
out += E + "[31mred" + E + "[0m " + E + "[1;38;2;16;32;48mbold" + E + "[0m <i>&\\r\\n";
out += "\\u65e5\\u672c\\u8a9e wide\\r\\n";
if (process.argv[2] === "mouse") out += E + "[?1000h" + E + "[?1006h";
process.stdout.write(out + "READY\\r\\n");
let n = 0;
process.stdin.on("data", (d) => process.stdout.write("GOT " + (++n) + " " + Buffer.from(d).toString("hex") + "\\r\\n"));
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "drawn"
program = ${toml(process.execPath)}
args = [${toml(drawn)}]

[[profiles]]
name = "mouse"
program = ${toml(process.execPath)}
args = [${toml(drawn)}, "mouse"]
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
const transcript = async (id) => (await (await fetch(`${base}/api/transcript?session=${id}&since=0`, { headers: AUTH })).json()).text;


const clipText = async (page) => (await page.evaluate(() => navigator.clipboard.readText())).replace(/\r\n/g, "\n"); // (Windows gives its own line ends back)
const clipHtml = (page) => page.evaluate(async () => {
  for (const item of await navigator.clipboard.read()) if (item.types.includes("text/html")) return (await item.getType("text/html")).text();
  return "";
});
const got = async (id) => {
  const by = new Map();
  for (const m of (await transcript(id)).matchAll(/GOT (\d+) ([0-9a-f]+)/g)) by.set(Number(m[1]), m[2]);
  return Array.from(by.keys()).sort((x, y) => x - y).map((n) => by.get(n)).join("");
};
async function opened(page, context, profile) {
  await context.grantPermissions(["clipboard-read", "clipboard-write"]);
  const info = await (await api("POST", "/api/sessions", { profile })).json();
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  await page.evaluate(() => navigator.clipboard.writeText("nothing yet"));
  await page.waitForTimeout(1500); // (the console has drawn all it draws at its start: a row painted again lets a selection go)
  return info;
}
// A point of the cell at (col, row) of the screen, both from 0: `part` of
// the way across it (0.5: its middle). In whole pixels (a press at a
// fraction of a pixel begins no selection in this browser).
async function cellAt(page, col, row, part = 0.5) {
  return page.evaluate(({ col, row, part }) => {
    const rect = termEl.getBoundingClientRect(), cs = getComputedStyle(termEl);
    return { x: Math.round(rect.left + parseFloat(cs.paddingLeft) + (col + part) * charW), y: Math.round(rect.top + parseFloat(cs.paddingTop) + (row + 0.5) * lineH) };
  }, { col, row, part });
}
// A drag from the cell `from` to the cell `to` ([col, row]), with `keys`
// held. A box (Alt) goes from middle to middle; text that flows is selected
// from the first cell's left edge to the last cell's right edge.
async function drag(page, from, to, keys) {
  const box = keys.includes("Alt");
  const a = await cellAt(page, from[0], from[1], box ? 0.5 : 0.1), b = await cellAt(page, to[0], to[1], box ? 0.5 : 0.9);
  for (const k of keys) await page.keyboard.down(k);
  await page.mouse.move(a.x, a.y);
  await page.mouse.down();
  await page.mouse.move((a.x + b.x) / 2, (a.y + b.y) / 2, { steps: 3 });
  await page.mouse.move(b.x, b.y, { steps: 3 });
  await page.mouse.up();
  for (const k of keys.slice().reverse()) await page.keyboard.up(k);
}
async function setting(page, id, on) {
  await page.locator("#settings").click();
  const sw = page.locator("#" + id);
  if ((await sw.getAttribute("aria-checked")) !== String(on)) await sw.click();
  await expect(sw).toHaveAttribute("aria-checked", String(on));
  await page.keyboard.press("Escape");
}

test("Alt + drag selects a box; it is copied as the text of its columns, and goes when something is typed", async ({ page, context }) => {
  const info = await opened(page, context, "drawn");
  // Columns 7…9 of the first three rows: "one", "two", "tri".
  await drag(page, [7, 0], [9, 2], ["Alt"]);
  const box = page.locator("#boxsel");
  await expect(box).toBeVisible();
  const size = await page.evaluate(() => { const r = document.getElementById("boxsel").getBoundingClientRect(); return [Math.round(r.width / charW), Math.round(r.height / lineH)]; });
  expect(size).toEqual([3, 3]);
  await page.screenshot({ path: test.info().outputPath("box.png") });
  // Ctrl+C copies it (and is not sent to the program); the box goes, as a selection does.
  await page.keyboard.press("ControlOrMeta+c");
  await expect.poll(() => clipText(page)).toBe("one\ntwo\ntri");
  await expect(box).toBeHidden();
  expect(await clipHtml(page)).toBe(""); // ("Copy with colours" is off)
  // From the other corner, over a wide character: it is in where it begins.
  // (Columns 1…3: of "red", "ed" and a space; of the three wide characters, the one that begins at column 2.)
  await drag(page, [3, 4], [1, 3], ["Alt"]);
  await page.keyboard.press("ControlOrMeta+c");
  await expect.poll(() => clipText(page)).toBe("ed\n\u672c");
  await expect(box).toBeHidden();
  // Esc takes a box away and is not sent; so does a click; a key that is typed takes it away and is sent.
  await drag(page, [0, 0], [4, 1], ["Alt"]);
  await expect(box).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(box).toBeHidden();
  await drag(page, [0, 0], [4, 1], ["Alt"]);
  await expect(box).toBeVisible();
  const at = await cellAt(page, 20, 8);
  await page.mouse.click(at.x, at.y);
  await expect(box).toBeHidden();
  await drag(page, [0, 0], [4, 1], ["Alt"]);
  await page.locator("#ime").focus();
  await page.keyboard.type("x");
  await expect(box).toBeHidden();
  await expect.poll(() => got(info.id)).toBe("78"); // (x alone: no Ctrl-C, no Esc)
  // An Alt + click selects nothing.
  await page.keyboard.down("Alt");
  await page.mouse.click(at.x, at.y);
  await page.keyboard.up("Alt");
  await expect(box).toBeHidden();
});

test("while the program has the mouse, Alt + drag is the program's and Shift + Alt + drag selects a box", async ({ page, context }) => {
  const info = await opened(page, context, "mouse");
  await drag(page, [7, 0], [9, 2], ["Alt"]);
  await expect(page.locator("#boxsel")).toBeHidden();
  // (A press and a release with Alt, in SGR form: ESC [ < 8 ; 8 ; 1 M …)
  await expect.poll(() => got(info.id)).toContain(Buffer.from("\x1b[<8;8;1M").toString("hex"));
  await drag(page, [7, 0], [9, 2], ["Shift", "Alt"]);
  await expect(page.locator("#boxsel")).toBeVisible();
  const before = await got(info.id);
  await page.keyboard.press("ControlOrMeta+c");
  await expect.poll(() => clipText(page)).toBe("one\ntwo\ntri");
  await page.waitForTimeout(300);
  expect(await got(info.id)).toBe(before);
});

test("Copy on select copies what the mouse selected when the button is let go; it is off at first", async ({ page, context }) => {
  const info = await opened(page, context, "drawn");
  // Off: a selection is a selection, nothing is copied.
  await drag(page, [0, 1], [3, 1], []);
  await page.waitForTimeout(300);
  expect(await clipText(page)).toBe("nothing yet");
  await page.mouse.click((await cellAt(page, 30, 10)).x, (await cellAt(page, 30, 10)).y);
  await setting(page, "selcopy", true);
  // On: the flowing selection, and the box.
  await drag(page, [0, 1], [3, 1], []);
  await expect.poll(() => clipText(page)).toBe("beta");
  expect(await page.evaluate(() => String(window.getSelection()))).toContain("beta"); // (it stays selected)
  await drag(page, [7, 1], [9, 2], ["Alt"]);
  await expect.poll(() => clipText(page)).toBe("two\ntri");
  await expect(page.locator("#boxsel")).toBeVisible();
  // Kept over a reload (a setting of this browser).
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  await drag(page, [0, 0], [4, 0], []);
  await expect.poll(() => clipText(page)).toBe("alpha");
  expect(await got(info.id)).toBe("");
});

test("Copy with colours puts HTML beside the text: the colours, the text as text", async ({ page, context }) => {
  await opened(page, context, "drawn");
  await setting(page, "selhtml", true);
  // The fourth row, whole: "red bold <i>&" — red is the theme's red, bold has its own colour.
  await drag(page, [0, 3], [12, 3], []);
  await page.keyboard.press("ControlOrMeta+c");
  await expect.poll(() => clipText(page)).toBe("red bold <i>&");
  const html = await clipHtml(page);
  expect(html).toContain("<pre");
  // (The space after "red" is red or plain, as the console passes it on.)
  expect(html).toMatch(/<span style="color:#[0-9a-f]{6};">red ?<\/span> ?<span/i);
  expect(html).toMatch(/<span style="color:(#102030|rgb\(16, ?32, ?48\));font-weight:bold;">bold<\/span>/i);
  expect(html).toContain("&lt;i&gt;&amp;");
  expect(html).not.toContain("<i>");
  // A box carries its colours too.
  await drag(page, [0, 3], [2, 3], ["Alt"]);
  await page.keyboard.press("ControlOrMeta+c");
  await expect.poll(() => clipText(page)).toBe("red");
  expect(await clipHtml(page)).toMatch(/<span style="color:#[0-9a-f]{6};">red<\/span><\/pre>/i);
  // Off again: text alone.
  await setting(page, "selhtml", false);
  await drag(page, [0, 0], [4, 0], []);
  await page.keyboard.press("ControlOrMeta+c");
  await expect.poll(() => clipText(page)).toBe("alpha");
  expect(await clipHtml(page)).toBe("");
});

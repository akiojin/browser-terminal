// Images (Issue #188; BT-003 FR-80, BT-009 FR-45): a program shows an
// image with iTerm2's inline image sequence; the server keeps the file
// apart and the page draws it on the cells it takes.
//
// The "shell" is a Node program that writes an image when it is sent a
// key (a profile of the config). Against the Rust server built in rust/
// (`cargo build`; BT_E2E_SERVER names another binary).
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const AUTH = { Authorization: `Bearer ${TOKEN}` };
let server, tmp, base, cfg, program, work;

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

// A PNG of `w` x `h` pixels, all of one color.
function png(w, h, rgb) {
  const zlib = require("zlib");
  const crcTable = Array.from({ length: 256 }, (_, n) => { let c = n; for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1; return c >>> 0; });
  const crc = (buf) => { let c = 0xffffffff; for (const x of buf) c = crcTable[(c ^ x) & 0xff] ^ (c >>> 8); return (c ^ 0xffffffff) >>> 0; };
  const chunk = (type, data) => {
    const head = Buffer.alloc(4); head.writeUInt32BE(data.length);
    const body = Buffer.concat([Buffer.from(type, "latin1"), data]);
    const tail = Buffer.alloc(4); tail.writeUInt32BE(crc(body));
    return Buffer.concat([head, body, tail]);
  };
  const ihdr = Buffer.alloc(13); ihdr.writeUInt32BE(w, 0); ihdr.writeUInt32BE(h, 4); ihdr[8] = 8; ihdr[9] = 2;
  const line = Buffer.concat([Buffer.from([0]), Buffer.concat(Array.from({ length: w }, () => Buffer.from(rgb)))]);
  const raw = Buffer.concat(Array.from({ length: h }, () => line));
  return Buffer.concat([Buffer.from("\x89PNG\r\n\x1a\n", "latin1"), chunk("IHDR", ihdr), chunk("IDAT", zlib.deflateSync(raw)), chunk("IEND", Buffer.alloc(0))]);
}
const RED = png(200, 100, [220, 40, 40]);

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-images-"));
  fs.writeFileSync(path.join(tmp, "red.png"), RED);
  const shower = path.join(tmp, "shower.js");
  fs.writeFileSync(shower, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
const fs = require("fs"), path = require("path");
const show = (args, file) => process.stdout.write("\\x1b]1337;File=" + args + ":" + file.toString("base64") + "\\x07");
const red = fs.readFileSync(path.join(__dirname, "red.png"));
process.stdout.write("READY\\r\\n");
process.stdin.on("data", (d) => {
  const key = d.toString();
  if (key === "i") { process.stdout.write("pic:"); show("inline=1;size=" + red.length, red); process.stdout.write("\\r\\nAFTER\\r\\n"); }
  else if (key === "w") { show("inline=1;width=10;height=2;preserveAspectRatio=0", red); process.stdout.write("\\r\\nWIDE\\r\\n"); }
  else if (key === "s") { show("inline=1", Buffer.from("<svg xmlns='http://www.w3.org/2000/svg'/>")); process.stdout.write("SVG\\r\\n"); }
  else if (key === "n") { for (let i = 0; i < 60; i++) process.stdout.write("line " + i + "\\r\\n"); }
  else process.stdout.write("GOT " + Buffer.from(d).toString("hex") + "\\r\\n");
});
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "shower"
program = ${toml(process.execPath)}
args = [${toml(shower)}]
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

const key = async (page, k) => { await page.locator("#ime").focus(); await page.waitForTimeout(1000); await page.keyboard.type(k); };
// The images on show: where they are, and whether the browser has drawn them.
const images = (page) => page.evaluate(() => Array.from(document.querySelectorAll("#termimages .timg")).map((el) => {
  const img = el.querySelector("img"), box = el.getBoundingClientRect(), wrap = document.getElementById("termwrap").getBoundingClientRect();
  return { id: el.dataset.image, gone: el.classList.contains("gone"), drawn: !!img && img.complete && img.naturalWidth, natural: img ? img.naturalWidth + "x" + img.naturalHeight : "",
           x: Math.round(box.left - wrap.left), y: Math.round(box.top - wrap.top), w: Math.round(box.width), h: Math.round(box.height) };
}));
const cell = (page) => page.evaluate(() => { const r = document.querySelector("#term .trow").getBoundingClientRect(); return { h: r.height, w: charW }; }); // (charW: the page's own width of a cell)

test("an image a program shows is drawn on its cells, kept apart from the history, and there again after a reload", async ({ page }) => {
  const info = await (await api("POST", "/api/sessions", { profile: "shower" })).json();
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  await page.locator("#term").click();
  await key(page, "i");
  await expect.poll(() => allText(page), { timeout: 20000 }).toContain("AFTER");
  // The image is drawn: the file as the program gave it, on the cells it takes.
  await expect.poll(async () => (await images(page)).map((im) => im.drawn + " " + im.natural), { timeout: 20000 }).toEqual(["200 200x100"]);
  const [im] = await images(page);
  const { h } = await cell(page);
  const rows = Math.ceil(100 / h - 1e-6);
  expect(im.h).toBe(Math.round(rows * h));
  expect(im.w).toBeGreaterThanOrEqual(200);
  expect(im.w).toBeLessThan(200 + 12);
  await page.screenshot({ path: test.info().outputPath("image.png") });
  // The text is beside it and below it, not under it.
  const lines = (await allText(page)).split("\n");
  const at = lines.findIndex((l) => l.startsWith("pic:"));
  expect(at).toBeGreaterThanOrEqual(0);
  expect(lines.slice(at + 1, at + rows).every((l) => l.trim() === "")).toBe(true);
  // The server gives the file, to the one who may ask, and says what it is.
  const number = im.id;
  const got = await fetch(`${base}/sessions/${info.id}/images/${number}`, { headers: AUTH });
  expect([got.status, got.headers.get("content-type"), got.headers.get("x-content-type-options")]).toEqual([200, "image/png", "nosniff"]);
  expect(Buffer.from(await got.arrayBuffer()).equals(RED)).toBe(true);
  expect((await fetch(`${base}/sessions/${info.id}/images/${number}`)).status).toBe(401);
  expect((await fetch(`${base}/sessions/${info.id}/images/1`, { headers: AUTH })).status).toBe(404);
  expect((await fetch(`${base}/sessions/nope/images/${number}`, { headers: AUTH })).status).toBe(404);
  // In the plain text it is said in words; the data is nowhere in it.
  const text = await transcript(info.id);
  expect(text).toContain("pic:[image 200x100]");
  expect(text).not.toContain(RED.toString("base64").slice(0, 40));
  // Opened anew: the history has the reference, and the image is drawn again.
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("AFTER");
  await expect.poll(async () => (await images(page)).map((im) => im.drawn + " " + im.natural), { timeout: 20000 }).toEqual(["200 200x100"]);
  expect((await images(page))[0].id).toBe(number);
  // It goes with its row: scrolled out by new output, and back when the view goes back.
  const before = (await images(page))[0].y;
  await page.locator("#term").click();
  await key(page, "n");
  await expect.poll(() => allText(page), { timeout: 20000 }).toContain("line 59");
  await expect.poll(async () => (await images(page)).length, { timeout: 10000 }).toBe(0);
  await page.mouse.move(300, 300);
  for (let i = 0; i < 40 && (await images(page)).length === 0; i++) await page.mouse.wheel(0, -200);
  await expect.poll(async () => (await images(page)).length, { timeout: 10000 }).toBe(1);
  expect(typeof before).toBe("number");
});

test("a size asked for in cells is taken; what is not an image is not shown, and the page says so", async ({ page }) => {
  const info = await (await api("POST", "/api/sessions", { profile: "shower" })).json();
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  await page.locator("#term").click();
  await key(page, "w");
  await expect.poll(() => allText(page), { timeout: 20000 }).toContain("WIDE");
  await expect.poll(async () => (await images(page)).length, { timeout: 20000 }).toBe(1);
  const [im] = await images(page);
  const { h, w } = await cell(page);
  expect(im.h).toBe(Math.round(2 * h));
  // (Ten cells wide, by the width of a cell — not by the image's own width.)
  expect(w).toBeGreaterThan(0);
  expect(Math.abs(im.w - 10 * w)).toBeLessThan(1);
  expect(await page.locator("#termimages .timg").first().getAttribute("class")).toContain("fill");
  // An SVG is not shown.
  await key(page, "s");
  await expect.poll(() => allText(page), { timeout: 20000 }).toContain("SVG");
  await expect(page.locator("#prognote")).toHaveText("An image was not shown: it is not a PNG, JPEG, GIF or WebP image.");
  expect((await images(page)).length).toBe(1);
});

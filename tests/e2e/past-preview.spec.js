// The previews in the Past sessions dialog (Issue #161; BT-003 FR-58).
//
// Each entry shows, under its name and its times, the last lines of the
// session — without the session being opened again. The server makes the
// lines (GET /past-sessions/<id>/preview); the page asks for them one at
// a time while the dialog is open, once each, and puts them in as text.
//
// The product is started on a store that was made up for the test: past
// sessions whose histories end in plain lines, in markup, inside a
// full-screen program, in a prompt alone, and in nothing at all. One more
// is made by the test itself, with a real shell.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const auth = { Authorization: `Bearer ${TOKEN}` };
let server, tmp, base;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

// What a Windows console sends for a page that attaches: its screen
// again, from the top row, each row as `text ESC[K CR LF`.
const again = "\x1b[?25l\x1b[HPS> dir\x1b[K\r\none.txt\x1b[K\r\ntwo.txt\x1b[K\r\nPS>\x1b[K\x1b[1C\x1b[?25h";
let frames = "\x1b[?1049h\x1b[H\x1b[2J";
for (let n = 1; frames.length < 400 * 1024; n++) {
  for (let row = 1; row <= 24; row++) frames += `\x1b[${row};1H\x1b[2Kframe-${n} row ${row} of the program`;
}
let long = "";
for (let n = 1; n <= 40; n++) long += `output line ${n}\r\n`;

// The past sessions of the store, the one closed first at the top.
const PAST = {
  plain: { id: "bbbb0001", text: long + "\r\n\r\nPS C:\\work> " },
  markup: { id: "bbbb0002", text: "PS> type page.html\r\n<img src=x onerror=\"window.__pwned=1\">\r\n<script>window.__pwned=2</script>\r\n<b>bold</b> &amp; \x1b[31mred\x1b[0m\r\nPS> " },
  fullScreen: { id: "bbbb0003", text: "PS> echo before-the-program\r\nbefore-the-program\r\nPS> vim notes.txt\r\n" + frames },
  prompt: { id: "bbbb0004", text: "\x1b]0;C:\\work\x07PS C:\\work> " },
  empty: { id: "bbbb0005", text: "" },
  drawnAgain: { id: "bbbb0006", text: "PS> dir\r\none.txt\r\ntwo.txt\r\nPS> " + again + again },
};
const COUNT = Object.keys(PAST).length;

test.beforeAll(async () => {
  test.setTimeout(120000);
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-preview-"));
  const port = await freePort();
  const cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\n`);
  const closed = Date.now() - 3600 * 1000;
  const record = (s, i) => ({
    id: s.id, name: `shell-${i + 1}`, user_name: null, cwd: null, created_at: null, last_active_at: null,
    closed_at: new Date(closed + i * 1000).toISOString(), scrollback: Buffer.from(s.text, "latin1").toString("base64"),
  });
  fs.writeFileSync(path.join(tmp, "sessions.json"), JSON.stringify({ version: 1, sessions: [], past_sessions: Object.values(PAST).map(record) }));
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  server = spawn(program, ["--config", cfg], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore" });
  base = `http://127.0.0.1:${port}`;
  const deadline = Date.now() + 60000;
  for (;;) {
    try {
      const res = await fetch(`${base}/past-sessions`, { headers: auth });
      if (res.ok && (await res.json()).sessions.length === COUNT) break;
    } catch (e) { /* not listening yet */ }
    if (Date.now() > deadline) throw new Error("the server did not read its past sessions");
    await new Promise((r) => setTimeout(r, 200));
  }
});

test.afterAll(async () => {
  if (server) server.kill();
  await new Promise((r) => setTimeout(r, 300));
  try { fs.rmSync(tmp, { recursive: true, force: true }); } catch (e) { /* a shell may still hold it */ }
});

test.afterEach(async () => {
  for (const s of await (await fetch(`${base}/sessions`, { headers: auth })).json()) {
    await fetch(`${base}/sessions/${s.id}`, { method: "DELETE", headers: auth });
  }
});

const sessions = async () => (await fetch(`${base}/sessions`, { headers: auth })).json();
const past = async () => (await (await fetch(`${base}/past-sessions`, { headers: auth })).json()).sessions;
const preview = (page, id) => page.locator(`#pastlist .prow[data-id="${id}"] .ppreview`);
// The lines of an entry's preview, as the page shows them.
const lines = (page, id) => preview(page, id).locator("div").allInnerTexts();

// The requests the page makes for previews: each one, and how many were
// under way at once at most.
function watchPreviews(page) {
  const seen = { asked: [], atOnce: 0, most: 0, other: [] };
  const isPreview = (url) => /\/past-sessions\/[^/]+\/preview/.test(url);
  page.on("request", (req) => {
    const url = new URL(req.url());
    if (isPreview(url.pathname)) { seen.asked.push(url.pathname.split("/")[2]); seen.most = Math.max(seen.most, ++seen.atOnce); }
    else if (/\/reopen$/.test(url.pathname) || req.method() !== "GET") seen.other.push(req.method() + " " + url.pathname);
  });
  const done = (req) => { if (isPreview(new URL(req.url()).pathname)) seen.atOnce--; };
  page.on("requestfinished", done);
  page.on("requestfailed", done);
  return seen;
}

// The page without a session, and the dialog opened from it.
async function openDialog(page) {
  await page.goto(`${base}/?token=${TOKEN}`);
  await page.locator("#more").click();
  await page.locator("#past").click();
  await expect(page.locator("#pastlist .prow")).toHaveCount(COUNT);
}

test("each past session shows its last lines under its name, and none is opened for that", async ({ page }) => {
  const seen = watchPreviews(page);
  await openDialog(page);

  // Plain output: the last six lines that are not blank, the oldest first.
  await expect.poll(() => lines(page, PAST.plain.id)).toEqual(
    ["output line 36", "output line 37", "output line 38", "output line 39", "output line 40", "PS C:\\work>"]);
  // The preview is in the entry, under the name and the line of times.
  const order = await page.locator(`#pastlist .prow[data-id="${PAST.plain.id}"] .pinfo > *`).evaluateAll((els) => els.map((el) => el.className));
  expect(order).toEqual(["pname", "pmeta", "ppreview"]);
  // A screen the console drew again, twice: its lines once.
  await expect.poll(() => lines(page, PAST.drawnAgain.id)).toEqual(["PS> dir", "one.txt", "two.txt", "PS>"]);
  // A prompt alone is a preview of one line; no output is said, not left blank.
  await expect.poll(() => lines(page, PAST.prompt.id)).toEqual(["PS C:\\work>"]);
  await expect(preview(page, PAST.empty.id)).toHaveText("(nothing to preview)");
  await expect(preview(page, PAST.empty.id)).toHaveClass(/none/);

  // Every entry has its preview: asked for once each, one at a time.
  await expect(page.locator("#pastlist .ppreview:not([hidden])")).toHaveCount(COUNT);
  expect([...seen.asked].sort()).toEqual(Object.values(PAST).map((s) => s.id).sort());
  expect(seen.most).toBe(1);
  // In the order shown: the entry at the top first.
  expect(seen.asked).toEqual((await past()).map((s) => s.id));

  // Nothing was opened or changed for it: no tab, no reopen, the same list.
  expect(await sessions()).toEqual([]);
  expect(seen.other).toEqual([]);
  expect(await past()).toHaveLength(COUNT);
  await expect(page.locator("#tabs .tab")).toHaveCount(0);

  // Closed and opened again, and a poll of the list later: the previews
  // are there at once, and none is asked for again.
  await page.locator("#tabsclose").click();
  await page.locator("#more").click();
  await page.locator("#past").click();
  expect(await lines(page, PAST.plain.id)).toHaveLength(6);
  await page.waitForTimeout(6000); // (the list is asked for every five seconds)
  expect(seen.asked).toHaveLength(COUNT);
});

test("what a session wrote is shown as text, never as markup", async ({ page }) => {
  await openDialog(page);
  await expect.poll(() => lines(page, PAST.markup.id)).toEqual([
    "PS> type page.html",
    "<img src=x onerror=\"window.__pwned=1\">",
    "<script>window.__pwned=2</script>",
    "<b>bold</b> &amp; red",
    "PS>",
  ]);
  // The preview holds lines of text and nothing else: no element came
  // out of what the session wrote, and nothing of it ran.
  const made = await preview(page, PAST.markup.id).evaluate((el) => ({
    elements: [...el.querySelectorAll("*")].map((e) => e.tagName + ":" + e.childElementCount),
    html: el.innerHTML,
  }));
  expect(made.elements).toEqual(["DIV:0", "DIV:0", "DIV:0", "DIV:0", "DIV:0"]);
  expect(made.html).toContain("&lt;img src=x onerror=\"window.__pwned=1\"&gt;");
  expect(await page.locator("#tabsdlg img, #tabsdlg script, #tabsdlg b").count()).toBe(0);
  await page.waitForTimeout(300);
  expect(await page.evaluate(() => window.__pwned)).toBeUndefined();
  // The server sends it as JSON text, not as a page.
  const res = await fetch(`${base}/past-sessions/${PAST.markup.id}/preview`, { headers: auth });
  expect(res.headers.get("content-type")).toContain("application/json");
  expect((await res.json()).lines[1]).toBe("<img src=x onerror=\"window.__pwned=1\">");
});

test("a session closed inside a full-screen program shows what was on the screen before the program", async ({ page }) => {
  await openDialog(page);
  await expect.poll(() => lines(page, PAST.fullScreen.id)).toEqual(["PS> echo before-the-program", "before-the-program", "PS> vim notes.txt"]);
  // Nothing the program drew is in it.
  expect(await preview(page, PAST.fullScreen.id).innerText()).not.toContain("frame-");
});

test("the preview route answers like the other past-session routes", async () => {
  const url = `${base}/past-sessions/${PAST.plain.id}/preview`;
  expect((await fetch(url)).status).toBe(401);
  expect((await fetch(url + "?token=wrong")).status).toBe(401);
  expect((await fetch(`${base}/past-sessions/nosuchid/preview`, { headers: auth })).status).toBe(404);
  const res = await fetch(url + `?token=${TOKEN}`);
  expect(res.status).toBe(200);
  const body = await res.json();
  expect(Object.keys(body)).toEqual(["lines"]);
  expect(body.lines).toHaveLength(6);
  // The list itself is as it was: no preview in it.
  for (const s of await past()) expect(Object.keys(s)).toEqual(["id", "name", "user_name", "created_at", "last_active_at", "closed_at", "cwd", "bytes"]);
});

test("a preview that got no answer leaves its entry as it was, and is asked for again when the dialog is opened again", async ({ page }) => {
  const seen = watchPreviews(page);
  let failed = 0;
  await page.route(`**/past-sessions/${PAST.plain.id}/preview*`, (route) => (failed++ === 0 ? route.fulfill({ status: 500, body: "" }) : route.continue()));
  await openDialog(page);
  // The others have theirs; this one shows no preview, and nothing else.
  await expect(page.locator("#pastlist .ppreview:not([hidden])")).toHaveCount(COUNT - 1);
  await expect(preview(page, PAST.plain.id)).toBeHidden();
  await expect(page.locator(`#pastlist .prow[data-id="${PAST.plain.id}"] .pname`)).toHaveText("shell-1");
  await expect(page.locator("#pasterr")).toBeHidden();
  // Not asked again while the dialog stays open (the list is polled).
  await page.waitForTimeout(6000);
  expect(seen.asked.filter((id) => id === PAST.plain.id)).toHaveLength(1);
  expect(seen.asked).toHaveLength(COUNT);

  await page.locator("#tabsclose").click();
  await page.locator("#more").click();
  await page.locator("#past").click();
  await expect.poll(() => lines(page, PAST.plain.id)).toHaveLength(6);
  // Only the one that failed was asked for again.
  expect(seen.asked).toHaveLength(COUNT + 1);
  expect(seen.asked[COUNT]).toBe(PAST.plain.id);
});

test("against a server without previews the list is as it was before, and the page stops asking", async ({ page }) => {
  // (An older server: the route is not there, and that is a 404.)
  const seen = watchPreviews(page);
  await page.route("**/past-sessions/*/preview*", (route) => route.fulfill({ status: 404, body: "" }));
  await openDialog(page);
  await page.waitForTimeout(1500);
  expect(seen.asked).toHaveLength(1);
  await expect(page.locator("#pastlist .ppreview:not([hidden])")).toHaveCount(0);
  await expect(page.locator("#pastlist .prow .pname")).toHaveCount(COUNT);
  await expect(page.locator("#pastlist .prow .preopen")).toHaveCount(COUNT);
  await expect(page.locator("#pasterr")).toBeHidden();
  // Opened again: still none asked for.
  await page.locator("#tabsclose").click();
  await page.locator("#more").click();
  await page.locator("#past").click();
  await page.waitForTimeout(1000);
  expect(seen.asked).toHaveLength(1);
});

test("a tab that is closed has its preview at once: what its shell last showed", async ({ page }) => {
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  const [{ id }] = await sessions();
  await page.locator("#termwrap").click();
  await page.keyboard.type("echo preview-of-a-live-tab");
  await page.keyboard.press("Enter");
  // Twice: once as typed, once as printed.
  await expect.poll(async () => ((await page.locator("#term").innerText()).match(/preview-of-a-live-tab/g) || []).length, { timeout: 30000 }).toBeGreaterThanOrEqual(2);
  await page.locator("#tabs .tab .tclose").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(0);

  await page.locator("#more").click();
  await page.locator("#past").click();
  await expect(page.locator("#pastlist .prow")).toHaveCount(COUNT + 1);
  // The newest is at the top; its preview has the command and its output.
  expect(await page.locator("#pastlist .prow").first().getAttribute("data-id")).toBe(id);
  await expect.poll(async () => (await lines(page, id)).filter((l) => l.includes("preview-of-a-live-tab")).length, { timeout: 15000 }).toBeGreaterThanOrEqual(2);
  expect((await lines(page, id)).length).toBeLessThanOrEqual(6);

  // Deleted: the entry and its preview go; the others keep theirs.
  await page.locator(`#pastlist .prow[data-id="${id}"] .pdelete`).click();
  await page.locator(`#pastlist .prow[data-id="${id}"] .pdelete`).click();
  await expect(page.locator("#pastlist .prow")).toHaveCount(COUNT);
  expect(await lines(page, PAST.plain.id)).toHaveLength(6);
  expect((await fetch(`${base}/past-sessions/${id}/preview`, { headers: auth })).status).toBe(404);
});

// The reading view (Issue #183; BT-009 FR-31): the output of a tab as a
// document, its Markdown drawn.
//
// The "shells" are Node programs that write Markdown (profiles of the
// config), and say the bytes they are sent. Against the Rust server
// built in rust/ (`cargo build`; BT_E2E_SERVER names another binary).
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

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-reading-"));
  const doc = path.join(tmp, "doc.js");
  fs.writeFileSync(doc, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
const say = (lines) => process.stdout.write(lines.join("\\r\\n") + "\\r\\n");
say([
  "# Report of the build",
  "",
  "Some **bold** prose with \`inline code\` and a [link](https://example.com/docs).",
  "A second line of it, with https://example.com/bare in it.",
  "",
  "## Steps",
  "",
  "- first",
  "- second",
  "  - inner",
  "1. one",
  "2. two",
  "",
  "| Name | Count |",
  "|------|------:|",
  "| alpha | 1 |",
  "| beta | 22 |",
  "",
  "\\x1b[32m\`\`\`js\\x1b[0m",
  "const x = 1;",
  "# not a heading",
  "\`\`\`",
  "",
  "> quoted words",
  "",
  "total 2",
  "drwxr-xr-x  2 me  staff   64 dir",
  "-rw-r--r--  1 me  staff  120 file",
  "",
  "<script>window.hacked = 1</script> <b>not bold</b> [bad](javascript:alert(1))",
  "",
  "READY " + process.argv[2],
]);
if (process.argv[3] === "later") setTimeout(() => say(["", "## Later", "", "came after"]), 3000);
if (process.argv[3] === "long") {
  const line = "row ".repeat(17);
  for (let n = 0; n < 10000; n++) process.stdout.write(String(n).padStart(6, "0") + " " + line + "\\r\\n");
  say(["", "# The end", "", "LONG DONE"]);
}
process.stdin.on("data", (d) => process.stdout.write("GOT " + Buffer.from(d).toString("hex") + "\\r\\n"));
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "doc"
program = ${toml(process.execPath)}
args = [${toml(doc)}, "doc"]

[[profiles]]
name = "later"
program = ${toml(process.execPath)}
args = [${toml(doc)}, "later", "later"]

[[profiles]]
name = "long"
program = ${toml(process.execPath)}
args = [${toml(doc)}, "long", "long"]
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

const open = async (page, profile, ready) => {
  const info = await (await api("POST", "/api/sessions", { profile })).json();
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 60000 }).toContain(ready || "READY " + profile);
  return info;
};
const body = (page) => page.locator("#mdbody");

test("Read shows the output as a document: headings, lists, a table, code, links; HTML stays text; Esc goes back", async ({ page }) => {
  const info = await open(page, "doc");
  await expect(page.locator("#mdview")).toBeHidden();
  await page.locator("#more").click();
  await page.locator("#readview").click();
  await expect(page.locator("#mdview")).toBeVisible();
  await expect(page.locator("#readview")).toHaveAttribute("aria-pressed", "true");
  await expect(body(page).locator("h1")).toHaveText("Report of the build");
  await expect(body(page).locator("h2")).toHaveText(["Steps"]);
  // Prose: the marks are drawn, the lines stay lines.
  const prose = body(page).locator("p").first();
  await expect(prose.locator("strong")).toHaveText("bold");
  await expect(prose.locator("code")).toHaveText("inline code");
  await expect(prose.locator("br")).toHaveCount(1);
  const links = prose.locator("a");
  await expect(links).toHaveCount(2);
  expect(await links.evaluateAll((els) => els.map((a) => [a.textContent, a.getAttribute("href"), a.target, a.rel]))).toEqual([
    ["link", "https://example.com/docs", "_blank", "noopener noreferrer"],
    ["https://example.com/bare", "https://example.com/bare", "_blank", "noopener noreferrer"],
  ]);
  // Lists.
  expect(await body(page).locator("ul").first().evaluate((ul) => Array.from(ul.children).map((li) => li.firstElementChild.textContent))).toEqual(["first", "second"]);
  await expect(body(page).locator("ul ul li")).toHaveText(["inner"]);
  await expect(body(page).locator("ol li")).toHaveText(["one", "two"]);
  // The table.
  await expect(body(page).locator("th")).toHaveText(["Name", "Count"]);
  await expect(body(page).locator("td")).toHaveText(["alpha", "1", "beta", "22"]);
  expect(await body(page).locator("td").nth(1).evaluate((td) => getComputedStyle(td).textAlign)).toBe("right");
  // The fenced block: as it was written (and the colour around its fence is not in the text).
  await expect(body(page).locator("pre code")).toHaveText("const x = 1;\n# not a heading");
  expect(await body(page).locator("pre").getAttribute("data-lang")).toBe("js");
  await expect(body(page).locator("blockquote")).toHaveText("quoted words");
  // Lines set in columns stay so, in the terminal's font.
  const columns = body(page).locator(".mdpre").first();
  await expect(columns).toContainText("drwxr-xr-x  2 me  staff   64 dir\n-rw-r--r--  1 me  staff  120 file");
  expect(await columns.evaluate((el) => getComputedStyle(el).whiteSpace)).toBe("pre");
  const fonts = await page.evaluate(() => ["#term", "#mdbody .mdpre", "#mdbody pre", "#mdbody pre code", "#mdbody p code", "#mdbody p"].map((s) => getComputedStyle(document.querySelector(s)).fontFamily));
  expect(fonts.slice(1, 5)).toEqual([fonts[0], fonts[0], fonts[0], fonts[0]]);
  expect(fonts[5]).not.toBe(fonts[0]);
  // HTML and an address that is no web address: text.
  await expect(body(page)).toContainText("<script>window.hacked = 1</script> <b>not bold</b> [bad](javascript:alert(1))");
  expect(await page.evaluate(() => [window.hacked, document.querySelectorAll("#mdbody script, #mdbody b").length, Array.from(document.querySelectorAll("#mdbody a")).filter((a) => !/^https?:/.test(a.getAttribute("href") || "")).length])).toEqual([undefined, 0, 0]);
  await page.screenshot({ path: test.info().outputPath("reading.png") });
  // Typing here does not go to the program.
  await page.keyboard.type("abc");
  await page.keyboard.press("Enter");
  await page.waitForTimeout(500);
  expect(await transcript(info.id)).not.toContain("GOT ");
  // A click in the view does not give the terminal the focus either.
  await body(page).locator("h1").click();
  await page.keyboard.type("z");
  await page.waitForTimeout(300);
  expect(await transcript(info.id)).not.toContain("GOT ");
  // Esc: the terminal again, and typing goes to the program.
  await page.keyboard.press("Escape");
  await expect(page.locator("#mdview")).toBeHidden();
  await expect(page.locator("#readview")).toHaveAttribute("aria-pressed", "false");
  await expect(page.locator("#ime")).toBeFocused();
  await page.keyboard.type("q");
  await expect.poll(() => transcript(info.id), { timeout: 30000 }).toContain("GOT 71");
  // The button of the view, and the toolbar's pressed again.
  await page.locator("#more").click();
  await page.locator("#readview").click();
  await expect(page.locator("#mdview")).toBeVisible();
  await page.locator("#mdback").click();
  await expect(page.locator("#mdview")).toBeHidden();
  await page.locator("#more").click();
  await page.locator("#readview").click();
  await page.locator("#more").click();
  await page.locator("#readview").click();
  await expect(page.locator("#mdview")).toBeHidden();
  await expect(page.locator("#ime")).toBeFocused();
});

test("the view follows the output, and shows the tab that is shown", async ({ page }) => {
  const later = await open(page, "later");
  await page.locator("#more").click();
  await page.locator("#readview").click();
  await expect(body(page).locator("h1")).toHaveText("Report of the build");
  // What the program writes afterwards comes without anything being done.
  await expect(body(page).locator("h2")).toHaveText(["Steps", "Later"], { timeout: 20000 });
  await expect(body(page)).toContainText("came after");
  // At the end, it stays at the end.
  expect(await body(page).evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight)).toBeLessThan(40);
  // Another tab (Alt+Shift+T opens one with the shell of +; then back): the view is of the tab shown.
  const doc = await (await api("POST", "/api/sessions", { profile: "doc" })).json();
  await expect(page.locator("#tabs .tab")).toHaveCount(2, { timeout: 15000 });
  await page.locator(`#tabs .tab[data-id="${doc.id}"]`).click();
  await expect(page.locator("#mdview")).toBeVisible();
  await expect(body(page).locator("h2")).toHaveText(["Steps"], { timeout: 20000 });
  await expect(body(page)).toContainText("READY doc");
  await page.locator(`#tabs .tab[data-id="${later.id}"]`).click();
  await expect(body(page).locator("h2")).toHaveText(["Steps", "Later"], { timeout: 20000 });
  // Typing went to neither program.
  await page.keyboard.type("x");
  await page.waitForTimeout(400);
  for (const id of [later.id, doc.id]) expect(await transcript(id), id).not.toContain("GOT ");
});

test("of a long history the end is read, and the view says so; the light theme draws it light", async ({ page }) => {
  await page.addInitScript(() => { try { localStorage.setItem("bt.theme", "light"); } catch (e) { /* */ } });
  await open(page, "long", "LONG DONE");
  await page.locator("#more").click();
  await page.locator("#readview").click();
  await expect(body(page).locator("h1")).toHaveText(["The end"], { timeout: 30000 });
  await expect(body(page).locator(".mdnote")).toContainText("Earlier output is not shown here");
  await expect(body(page)).toContainText("009999 row row");
  expect(await body(page).evaluate((el) => el.textContent.includes("000000 row"))).toBe(false);
  expect(await body(page).evaluate((el) => el.textContent.length)).toBeLessThan(600 * 1024);
  expect(await body(page).evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight)).toBeLessThan(40);
  const ground = await page.locator("#mdview").evaluate((el) => getComputedStyle(el).backgroundColor);
  expect(ground).toBe("rgb(255, 255, 255)");
  await page.screenshot({ path: test.info().outputPath("reading-light-long.png") });
});

test("read in the middle, the same text stays at the top when lines leave the front of what is read", async ({ page }) => {
  // (Review of PR #211. The page is given two texts, as two readings of a
  // history that is longer than what is read: the second has lost its
  // first paragraphs and has more at its end.)
  const info = await (await api("POST", "/api/sessions", { profile: "doc" })).json();
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  await page.locator("#more").click();
  await page.locator("#readview").click();
  await expect(page.locator("#mdview")).toBeVisible();
  await expect(body(page).locator("h1").first()).toBeVisible({ timeout: 15000 });
  const seen = await page.evaluate(() => {
    const para = (i) => "Paragraph " + i + (i % 3 ? "" : "\nwith a second line") + (i % 7 ? "" : "\nand a third");
    const text = (from, to) => Array.from({ length: to - from }, (_, k) => para(from + k)).join("\n\n") + "\n";
    const top = () => {
      const base = mdBody.getBoundingClientRect().top;
      const el = Array.from(mdBody.children).find((c) => c.getBoundingClientRect().bottom - base > 0.5);
      return [(/^Paragraph \d+/.exec(el.textContent) || [el.textContent])[0], Math.round(base - el.getBoundingClientRect().top)];
    };
    mdPaint(text(0, 200), true);
    // Into the middle of paragraph 84 (three lines: a few pixels into it).
    const at = Array.from(mdBody.children).find((c) => /^Paragraph 84(\D|$)/.test(c.textContent));
    mdBody.scrollTop += at.getBoundingClientRect().top - mdBody.getBoundingClientRect().top + 9;
    const before = top();
    mdPaint(text(37, 230), true);
    const after = top();
    // At the end, it stays at the end.
    mdBody.scrollTop = mdBody.scrollHeight;
    mdPaint(text(60, 260), true);
    const end = mdBody.scrollHeight - mdBody.scrollTop - mdBody.clientHeight;
    return { before, after, end };
  });
  // (Scroll positions are whole pixels: a pixel either way.)
  expect(seen.before[0]).toBe("Paragraph 84");
  expect(Math.abs(seen.before[1] - 9)).toBeLessThanOrEqual(1);
  expect(seen.after[0]).toBe("Paragraph 84");
  expect(Math.abs(seen.after[1] - seen.before[1])).toBeLessThanOrEqual(1);
  expect(seen.end).toBeLessThan(2);
});

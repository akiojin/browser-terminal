// How a control sequence ends, and how it is cut off (Issue #362; BT-009
// FR-54), from a real program to the screen and the tab: the inputs that the
// unit tests of the page and of the server read (tests/sequence-ends.json),
// one on each row. In both themes, and without an error in the page.
//
// Against the Rust server built in rust/ (`cargo build`; BT_E2E_SERVER
// names another binary).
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

// (What a program prints goes through the console of Windows, which reads the sequences itself.)
test.skip(process.platform === "win32", "the page gets what the console of Windows makes of them");

const INPUTS = JSON.parse(fs.readFileSync(path.join(__dirname, "..", "sequence-ends.json"), "utf8"));
const TITLES = INPUTS.flatMap((input) => input.said).filter((osc) => /^[02];/.test(osc)).map((osc) => osc.slice(2));

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-ends-"));
  const ends = path.join(tmp, "ends.js");
  // (Behind them all a title that is cut off: it is none.)
  const out = INPUTS.map((input) => input.text + "\x1b(B\r\n").join("") + "\x1b]2;cut off\x1b[mREADY\r\n";
  fs.writeFileSync(ends, `process.stdout.write(${JSON.stringify(out)});\nprocess.stdin.on("data", () => {});\n`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "ends"
program = ${toml(process.execPath)}
args = [${toml(ends)}]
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

const api = (method, url, body) => fetch(`${base}${url}`, { method, headers: { ...AUTH, "Content-Type": "application/json" }, body: body === undefined ? undefined : JSON.stringify(body) });
const allText = (page) => page.evaluate(() => term.scrollbackText() + "\n" + term.screenText());
const listed = async (id) => (await (await fetch(`${base}/sessions`, { headers: AUTH })).json()).find((s) => s.id === id);

for (const theme of ["dark", "light"]) test.describe(theme, () => {
  test.use({ colorScheme: theme });
  test(`a sequence ends on the screen and for the tab where it ends (${theme})`, async ({ page }) => {
    const failed = [];
    page.on("pageerror", (e) => failed.push(String(e)));
    // (The browser asks for an icon by itself, and the server has none.)
    page.on("console", (m) => { if (m.type() === "error" && m.location().url !== `${base}/favicon.ico`) failed.push(`${m.text()} ${m.location().url}`); });
    await page.addInitScript((name) => { try { localStorage.setItem("bt.theme", name); } catch (e) { /* (not this page's) */ } }, theme);
    const { id } = await (await api("POST", "/api/sessions", { profile: "ends" })).json();
    await page.goto(`${base}/?token=${TOKEN}&session=${id}`);
    const shown = async () => (await allText(page)).split("\n").map((row) => row.trimEnd()).filter(Boolean);
    await expect.poll(shown, { timeout: 30000 }).toContain("READY");
    expect(await shown()).toEqual([...INPUTS.map((input) => input.row), "READY"]);
    // The server took the last title that ended as one, and the tab shows it.
    expect((await listed(id)).title).toBe(TITLES.at(-1));
    await expect(page.locator(`#tabs .tab[data-id="${id}"] .ttitle`)).toHaveText(TITLES.at(-1), { timeout: 15000 });
    expect(await page.evaluate(() => document.documentElement.dataset.theme || "dark")).toBe(theme);
    await page.screenshot({ path: test.info().outputPath(`sequence-ends-${theme}.png`) });
    // The page that comes later reads the same out of the history.
    await page.reload();
    await expect.poll(shown, { timeout: 30000 }).toEqual([...INPUTS.map((input) => input.row), "READY"]);
    expect(failed).toEqual([]);
  });
});

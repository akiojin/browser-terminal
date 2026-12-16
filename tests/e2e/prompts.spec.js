// Shell integration (Issue #178; BT-003 FR-71, BT-009 FR-26): a shell that
// marks its prompts and commands (OSC 133) — the agent API tells each
// command with its exit code, and the page marks the prompts and goes
// from one to the next.
//
// The "shell" is a Node program that says the marks a shell set up for
// them says (a profile of the config), so the test is the same on every
// platform. Against the Rust server built in rust/ (`cargo build`;
// BT_E2E_SERVER names another binary).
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
  const gone = new Promise((r) => server.once("exit", r));
  server.kill();
  await gone;
  server = null;
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-prompts-"));
  // A shell with the marks: a prompt, a line read, the command "run".
  const marked = path.join(tmp, "marked.js");
  fs.writeFileSync(marked, `
const out = (s) => process.stdout.write(s);
const prompt = () => out("\\x1b]133;A\\x07marked> \\x1b]133;B\\x07");
let pending = "";
process.stdin.setEncoding("utf8");
process.stdin.on("data", (d) => {
  pending += d;
  for (;;) {
    const at = pending.search(/[\\r\\n]/);
    if (at < 0) break;
    const line = pending.slice(0, at).trim();
    pending = pending.slice(at + 1);
    if (!line) continue;
    out("\\x1b]133;C\\x07");
    const [name, arg] = line.split(" ");
    let code = 0;
    if (name === "lines") for (let i = 1; i <= Number(arg); i++) out("line " + i + " of " + arg + "\\r\\n");
    else if (name === "fail") { out("it went wrong\\r\\n"); code = Number(arg); }
    else out("said: " + line + "\\r\\n");
    out("\\x1b]133;D;" + code + "\\x07");
    prompt();
  }
});
prompt();
`);
  // One without: it says the bytes it is sent.
  const bytes = path.join(tmp, "bytes.js");
  fs.writeFileSync(bytes, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
process.stdout.write("READY\\r\\n");
process.stdin.on("data", (d) => process.stdout.write("GOT " + Buffer.from(d).toString("hex") + "\\r\\n"));
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "marked"
program = ${toml(process.execPath)}
args = [${toml(marked)}]

[[profiles]]
name = "bytes"
program = ${toml(process.execPath)}
args = [${toml(bytes)}]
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

const commands = async (id, since = 0) => (await fetch(`${base}/api/commands?session=${id}&since=${since}`, { headers: AUTH })).json();
const view = (page) => page.evaluate(() => ({ offset: viewOffset, top: term.promptOf(term.scrollback.length - viewOffset), history: term.scrollback.length }));

test("the agent API tells each command of a shell that marks them, with its output and exit code", async () => {
  const info = await (await api("POST", "/api/sessions", { name: "agent", profile: "marked" })).json();
  await expect.poll(async () => (await commands(info.id)).integrated, { timeout: 30000 }).toBe(true);
  expect((await commands(info.id)).commands.map((c) => [c.n, c.state])).toEqual([[1, "typing"]]);
  // A command is sent; it is over when its entry says so.
  expect((await api("POST", "/api/exec", { session: info.id, expected_session: info.id, expected_name: info.user_name ?? info.name, command: "hello there" })).status).toBe(200);
  await expect.poll(async () => (await commands(info.id)).commands.filter((c) => c.state === "done").length, { timeout: 30000 }).toBe(1);
  expect((await api("POST", "/api/exec", { session: info.id, expected_session: info.id, expected_name: info.user_name ?? info.name, command: "fail 7" })).status).toBe(200);
  await expect.poll(async () => (await commands(info.id)).commands.filter((c) => c.state === "done").length, { timeout: 30000 }).toBe(2);
  const all = await commands(info.id);
  expect([all.session, all.name, all.alive, all.integrated]).toEqual([info.id, "agent", true, true]);
  const [first, second, typing] = all.commands;
  expect([first.n, first.state, first.exit, first.command, first.truncated]).toEqual([1, "done", 0, "hello there", false]);
  expect(first.output).toContain("said: hello there");
  expect([second.n, second.state, second.exit, second.command]).toEqual([2, "done", 7, "fail 7"]);
  expect(second.output).toContain("it went wrong");
  expect([typing.n, typing.state, typing.exit]).toEqual([3, "typing", null]);
  // Only the newer ones.
  expect((await commands(info.id, 1)).commands.map((c) => c.n)).toEqual([2, 3]);
  // A shell without the marks: nothing is known of it. A session that is not there: 404.
  const plain = await (await api("POST", "/api/sessions", { profile: "bytes" })).json();
  await expect.poll(() => transcript(plain.id), { timeout: 30000 }).toContain("READY");
  expect(await commands(plain.id)).toEqual({ session: plain.id, name: plain.name, alive: true, integrated: false, commands: [] });
  expect((await fetch(`${base}/api/commands?session=nope`, { headers: AUTH })).status).toBe(404);
  expect((await fetch(`${base}/api/commands?session=${info.id}`)).status).toBe(401);
});

test("the page marks the rows the prompts start on, and Ctrl+Shift+Up / Down go from prompt to prompt", async ({ page }) => {
  await page.setViewportSize({ width: 900, height: 420 });
  const info = await (await api("POST", "/api/sessions", { profile: "marked" })).json();
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("marked>");
  await expect(page.locator("#promptmarks .pmark")).toHaveCount(1);
  // Three commands, each longer than the screen; the second fails.
  const rows = await page.evaluate(() => term.rows);
  for (const line of [`lines ${rows + 5}`, "fail 2", `lines ${rows + 7}`]) {
    await page.keyboard.type(line);
    await page.keyboard.press("Enter");
    await expect.poll(async () => (await commands(info.id)).commands.filter((c) => c.state === "done").map((c) => c.command).pop(), { timeout: 30000 }).toBe(line);
  }
  // (The page has it all: the last line of the last command, and the prompt after it.)
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain(`line ${rows + 7} of ${rows + 7}`);
  await expect.poll(() => page.evaluate(() => term.promptOf(term.scrollback.length + term.cy))).toBe(1);
  await expect.poll(async () => (await view(page)).offset).toBe(0);
  // The last prompt is on the screen, marked.
  await expect(page.locator("#promptmarks .pmark")).toHaveCount(1);
  // Up: the prompt of the third command comes to the top of the view.
  await page.keyboard.press("Control+Shift+ArrowUp");
  const third = await view(page);
  expect(third.offset).toBeGreaterThan(0);
  expect(third.top).toBe(1);
  // Up again: the one of the command that failed — its mark says so.
  await page.keyboard.press("Control+Shift+ArrowUp");
  const second = await view(page);
  expect(second.offset).toBeGreaterThan(third.offset);
  expect(second.top).toBe(2);
  await expect(page.locator("#promptmarks .pmark.failed")).toHaveCount(1);
  await page.screenshot({ path: test.info().outputPath("prompt-marks.png") });
  // Up: the first; up once more: there is none before it, the view stays.
  await page.keyboard.press("Control+Shift+ArrowUp");
  const first = await view(page);
  expect(first.offset).toBe(first.history);
  expect(first.top).toBe(1);
  await page.keyboard.press("Control+Shift+ArrowUp");
  expect((await view(page)).offset).toBe(first.offset);
  // Down, prompt by prompt, back to the newest output.
  await page.keyboard.press("Control+Shift+ArrowDown");
  expect((await view(page)).offset).toBe(second.offset);
  await page.keyboard.press("Control+Shift+ArrowDown");
  expect((await view(page)).offset).toBe(third.offset);
  await page.keyboard.press("Control+Shift+ArrowDown");
  await page.keyboard.press("Control+Shift+ArrowDown");
  expect((await view(page)).offset).toBe(0);
  // None of the keys reached the shell.
  expect((await commands(info.id)).commands.map((c) => c.command)).toEqual([`lines ${rows + 5}`, "fail 2", `lines ${rows + 7}`, ""]);
});

test("a shell that marks nothing has no marks, and gets the two keys as it always did", async ({ page }) => {
  const info = await (await api("POST", "/api/sessions", { profile: "bytes" })).json();
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  await expect(page.locator("#promptmarks .pmark")).toHaveCount(0);
  await page.keyboard.press("Control+Shift+ArrowUp");
  await page.keyboard.press("Control+Shift+ArrowDown");
  // (CSI 1 ; 6 A and B: the keys with Ctrl and Shift, BT-009 FR-21.)
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("GOT 1b5b313b3641");
  await expect.poll(() => allText(page)).toContain("GOT 1b5b313b3642");
  expect((await view(page)).offset).toBe(0);
});
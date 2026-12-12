// Files dropped on a tab are uploaded into the directory its session is
// in (Issue #189; BT-003 FR-75, BT-009 FR-37).
//
// The tab's "shell" is a Node program that goes to a directory of its own
// and says so (OSC 7; a profile of the config). Against the Rust server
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

let there;
test.beforeAll(async () => {
  tmp = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-upload-")));
  there = path.join(tmp, "work here");
  fs.mkdirSync(there);
  const mover = path.join(tmp, "mover.js");
  fs.writeFileSync(mover, `
if (process.stdin.setRawMode) process.stdin.setRawMode(true);
process.chdir(process.argv[2]);
// (Where it is now is told as a shell tells it: OSC 7.)
const told = () => { const at = process.cwd().replace(/\\\\/g, "/"); return "\\x1b]7;file://" + (at.startsWith("/") ? "" : "/") + encodeURI(at) + "\\x07"; };
process.stdout.write(told() + "READY " + process.cwd() + "\\r\\n");
process.stdin.on("data", (d) => {
  // ("d": it goes into the directory "sub", as a shell does on cd.)
  if (String(d) === "d") { try { process.chdir("sub"); process.stdout.write(told()); } catch (e) { /* (there is none) */ } }
  process.stdout.write("GOT " + Buffer.from(d).toString("hex") + "\\r\\n");
});
`);
  const port = await freePort();
  cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = true\napi_enabled = true\n
[[profiles]]
name = "mover"
program = ${toml(process.execPath)}
args = [${toml(mover)}, ${toml(there)}]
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

// Drops `files` ([{ name, text | bytes }]) on `selector`, as a drag of files from outside the browser does.
async function drop(page, files, selector = "#termwrap") {
  const data = await page.evaluateHandle((files) => {
    const dt = new DataTransfer();
    for (const f of files) dt.items.add(new File([f.bytes ? new Uint8Array(f.bytes) : f.text], f.name));
    return dt;
  }, files);
  await page.dispatchEvent(selector, "dragenter", { dataTransfer: data });
  await page.dispatchEvent(selector, "dragover", { dataTransfer: data });
  await page.dispatchEvent(selector, "drop", { dataTransfer: data });
}
// What is in the directory. (A file of an earlier test that was deleted can
// stay listed for a while on Windows, as long as a scanner holds it open:
// what was still listed when the test began is not counted.)
const lingering = new Set();
const inDir = () => fs.readdirSync(there).filter((name) => !lingering.has(name)).sort();
async function opened(page) {
  const info = await (await api("POST", "/api/sessions", { profile: "mover" })).json();
  await page.goto(`${base}/?token=${TOKEN}&session=${info.id}`);
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  // (The header shows no cwd any more — BT-009 FR-36: the page's own word for it.)
  await expect.poll(() => page.evaluate(() => currentCwd), { timeout: 10000 }).toContain("work here");
  return info;
}
test.beforeEach(() => {
  for (const name of fs.readdirSync(there)) fs.rmSync(path.join(there, name), { recursive: true, force: true });
  lingering.clear();
  for (const name of fs.readdirSync(there)) lingering.add(name);
});

test("files dropped on the terminal are written into the directory of the tab's session", async ({ page }) => {
  const info = await opened(page);
  // While files are dragged over the terminal, the page says where they will go.
  const data = await page.evaluateHandle(() => { const dt = new DataTransfer(); dt.items.add(new File(["x"], "x.txt")); return dt; });
  await page.dispatchEvent("#termwrap", "dragenter", { dataTransfer: data });
  await expect(page.locator("#dropzone")).toBeVisible();
  await expect(page.locator("#dropzone")).toContainText("Drop to upload to");
  await expect(page.locator("#dropzone")).toContainText("work here");
  await page.screenshot({ path: test.info().outputPath("dropzone.png") });
  await page.dispatchEvent("#termwrap", "dragleave", { dataTransfer: data });
  await expect(page.locator("#dropzone")).toBeHidden();
  expect(inDir()).toEqual([]);
  // Two files: a text and three megabytes of bytes, with a name that is not ASCII.
  const big = Array.from({ length: 3 * 1024 * 1024 }, (_, i) => (i * 31 + (i >> 8)) & 0xff);
  await drop(page, [{ name: "notes.txt", text: "hello\nworld\n" }, { name: "\u5199\u771f 1.bin", bytes: big }]);
  await expect(page.locator("#prognote")).toContainText("Uploaded 2 files to", { timeout: 30000 });
  await expect(page.locator("#prognote")).toContainText("work here");
  expect(inDir()).toEqual(["notes.txt", "\u5199\u771f 1.bin"].sort());
  expect(fs.readFileSync(path.join(there, "notes.txt"), "utf8")).toBe("hello\nworld\n");
  expect(Buffer.from(big).equals(fs.readFileSync(path.join(there, "\u5199\u771f 1.bin")))).toBe(true);
  await expect(page.locator("#dropzone")).toBeHidden();
  await expect(page.locator("#dropbar")).toBeHidden();
  // Nothing was typed into the terminal, and the focus is in it.
  expect(await transcript(info.id)).not.toContain("GOT");
  await expect(page.locator("#ime")).toBeFocused();
});

test("a file that is there is replaced only when the user says so", async ({ page }) => {
  await opened(page);
  fs.writeFileSync(path.join(there, "a.txt"), "old a");
  fs.writeFileSync(path.join(there, "b.txt"), "old b");
  // Skip those: the new file goes, the two that are there stay as they are.
  await drop(page, [{ name: "a.txt", text: "new a" }, { name: "b.txt", text: "new b" }, { name: "c.txt", text: "new c" }]);
  await expect(page.locator("#dropdlg")).toBeVisible();
  await expect(page.locator("#droptitle")).toHaveText("These 2 files are there already");
  await expect(page.locator("#droplist li")).toHaveText(["a.txt", "b.txt"]);
  await page.screenshot({ path: test.info().outputPath("replace-dialog.png") });
  expect(fs.existsSync(path.join(there, "c.txt"))).toBe(false); // (nothing is sent before the answer)
  await page.locator("#dropskip").click();
  await expect(page.locator("#prognote")).toHaveText(/^Uploaded 1 file to .*work here\. Not uploaded: a\.txt \(already there\), b\.txt \(already there\)\.$/, { timeout: 20000 });
  expect([fs.readFileSync(path.join(there, "a.txt"), "utf8"), fs.readFileSync(path.join(there, "b.txt"), "utf8"), fs.readFileSync(path.join(there, "c.txt"), "utf8")]).toEqual(["old a", "old b", "new c"]);
  // Cancel (and Esc): nothing is sent.
  await drop(page, [{ name: "a.txt", text: "new a" }, { name: "d.txt", text: "new d" }]);
  await expect(page.locator("#droptitle")).toHaveText("This file is there already");
  await page.keyboard.press("Escape");
  await expect(page.locator("#dropdlg")).toBeHidden();
  await page.waitForTimeout(500);
  expect(inDir()).toEqual(["a.txt", "b.txt", "c.txt"]);
  expect(fs.readFileSync(path.join(there, "a.txt"), "utf8")).toBe("old a");
  // Replace: it is the new one, and no other file is left beside it.
  await drop(page, [{ name: "a.txt", text: "new a" }, { name: "d.txt", text: "new d" }]);
  await page.locator("#dropreplace").click();
  await expect(page.locator("#prognote")).toHaveText(/^Uploaded 2 files to .*work here\.$/, { timeout: 20000 });
  expect(fs.readFileSync(path.join(there, "a.txt"), "utf8")).toBe("new a");
  expect(inDir()).toEqual(["a.txt", "b.txt", "c.txt", "d.txt"]);
});

test("a name that is a path is not written, and the routes are for those who may ask", async ({ page }) => {
  const info = await opened(page);
  // From the page: a name with a path in it is left out, and said.
  await drop(page, [{ name: "sub/evil.txt", text: "x" }, { name: "fine.txt", text: "ok" }]);
  await expect(page.locator("#prognote")).toHaveText(/^Uploaded 1 file to .*work here\. Not uploaded: sub\/evil\.txt \(its name cannot be used here\)\.$/, { timeout: 20000 });
  expect(inDir()).toEqual(["fine.txt"]);
  // By the route itself.
  const url = (name, more = "") => `${base}/sessions/${info.id}/upload?name=${encodeURIComponent(name)}${more}`;
  const post = (to, body, headers = AUTH) => fetch(to, { method: "POST", headers, body });
  for (const name of ["../up.txt", "..", "a/b", "a\\b", ""]) {
    const res = await post(url(name), "x");
    expect([name, res.status, (await res.json()).error]).toEqual([name, 400, "name"]);
  }
  expect(fs.existsSync(path.join(tmp, "up.txt"))).toBe(false);
  expect((await post(url("fine.txt"), "again")).status).toBe(409);
  expect(fs.readFileSync(path.join(there, "fine.txt"), "utf8")).toBe("ok");
  const replaced = await post(url("fine.txt", "&replace=1"), "again");
  expect([replaced.status, await replaced.json()]).toEqual([200, { name: "fine.txt", dir: expect.stringContaining("work here"), bytes: 5 }]);
  expect(fs.readFileSync(path.join(there, "fine.txt"), "utf8")).toBe("again");
  fs.mkdirSync(path.join(there, "dir"));
  const onDir = await post(url("dir", "&replace=1"), "x");
  expect([onDir.status, (await onDir.json()).error]).toEqual([409, "directory"]);
  expect((await post(url("x.txt"), "x", {})).status).toBe(401);
  expect((await post(`${base}/sessions/nope/upload?name=x.txt`, "x")).status).toBe(404);
  expect((await post(`${base}/sessions/${info.id}/upload`, "x")).status).toBe(400);
  // The check says what is there and what is no name, and writes nothing.
  const check = await (await fetch(`${base}/sessions/${info.id}/upload-check`, { method: "POST", headers: { ...AUTH, "Content-Type": "application/json" }, body: JSON.stringify({ names: ["fine.txt", "new.txt", "a/b", "dir"] }) })).json();
  expect(check).toEqual({ dir: expect.stringContaining("work here"), there: true, exists: ["fine.txt", "dir"], invalid: ["a/b"], max: 1024 * 1024 * 1024 });
  expect((await fetch(`${base}/sessions/${info.id}/upload-check`, { method: "POST", body: "{}" })).status).toBe(401);
  expect(inDir()).toEqual(["dir", "fine.txt"]);
  // (No temporary file is left behind by any of it.)
  expect(fs.readdirSync(there).filter((n) => n.startsWith(".bt-upload"))).toEqual([]);
});

test("a question the server does not answer can be given up; the next drop works", async ({ page }) => {
  // (PR #228, review.)
  await opened(page);
  let hang = true;
  await page.route("**/upload-check*", async (route) => { if (hang) return; await route.continue(); }); // (never answered while `hang`)
  await drop(page, [{ name: "a.txt", text: "a" }]);
  await expect(page.locator("#dropbar")).toBeVisible();
  await expect(page.locator("#droptext")).toHaveText("Asking the server where the files go…");
  await page.locator("#dropcancel").click();
  await expect(page.locator("#prognote")).toHaveText("Nothing was uploaded: cancelled.");
  await expect(page.locator("#dropbar")).toBeHidden();
  expect(inDir()).toEqual([]);
  // Not stuck: the next drop is taken.
  hang = false;
  await drop(page, [{ name: "a.txt", text: "a" }]);
  await expect(page.locator("#prognote")).toHaveText(/^Uploaded 1 file to .*work here\.$/, { timeout: 20000 });
  expect(inDir()).toEqual(["a.txt"]);
});

test("a tab that went to another directory after the question gets nothing written there", async ({ page }) => {
  // (PR #228, review.) The answer to "replace?" is for the directory that was shown.
  const info = await opened(page);
  fs.mkdirSync(path.join(there, "sub"));
  fs.writeFileSync(path.join(there, "a.txt"), "old a");
  fs.writeFileSync(path.join(there, "sub", "a.txt"), "old sub a");
  await drop(page, [{ name: "a.txt", text: "new a" }]);
  await expect(page.locator("#dropdlg")).toBeVisible();
  // The program moves on while the question is shown.
  await page.evaluate(() => sendInput("d"));
  await expect.poll(async () => ((await sessions()).find((s) => s.id === info.id) || {}).cwd || "", { timeout: 20000 }).toMatch(/sub$/);
  await page.locator("#dropreplace").click();
  await expect(page.locator("#prognote")).toHaveText("Nothing was uploaded: a.txt (the tab is in another directory now: drop it again).", { timeout: 20000 });
  expect([fs.readFileSync(path.join(there, "a.txt"), "utf8"), fs.readFileSync(path.join(there, "sub", "a.txt"), "utf8")]).toEqual(["old a", "old sub a"]);
});

// A browser that was let in once is let in from then on (Issue #240;
// BT-006 FR-12): the server gives it a cookie, and a reload, a new tab
// and a browser started again need no token. The gate opens the session
// that was asked for; the token is in no address and in nothing the page
// can read; another token in the config makes the cookie worthless.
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
const OTHER = "e2e-other-" + require("crypto").randomBytes(16).toString("hex");
let server, tmp, base, port, cfg;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

async function start(token) {
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${token}"\nbind = "127.0.0.1"\npersist_sessions = false\n`);
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  server = spawn(program, ["--config", cfg], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore" });
  const deadline = Date.now() + 20000;
  for (;;) {
    try {
      const res = await fetch(`${base}/version`, { headers: { Authorization: `Bearer ${token}` } });
      if (res.ok) break;
    } catch (e) { /* not listening yet */ }
    if (Date.now() > deadline) throw new Error("the server did not start");
    await new Promise((r) => setTimeout(r, 100));
  }
}

async function stop() {
  if (!server) return;
  const gone = new Promise((resolve) => server.once("exit", resolve));
  server.kill();
  await gone;
  server = null;
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-auth-"));
  port = await freePort();
  cfg = path.join(tmp, "config.toml");
  base = `http://127.0.0.1:${port}`;
  await start(TOKEN);
});

test.afterAll(async () => {
  await stop();
  try { fs.rmSync(tmp, { recursive: true, force: true }); } catch (e) { /* in use */ }
});

const connected = (page) => expect(page.locator("#connection")).toHaveText(/^connected/, { timeout: 20000 });
const gate = (page) => expect(page.getByText("Access token required.")).toBeVisible();

// A session to ask for, made by a browser of its own.
async function aSession(browser) {
  const context = await browser.newContext();
  const page = await context.newPage();
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await connected(page);
  await page.waitForFunction(() => !!sessionId);
  const id = await page.evaluate(() => sessionId);
  await context.close();
  return id;
}

// Nothing the page can read holds the token.
async function holdsNoToken(page, token) {
  expect(page.url()).not.toContain(token);
  const held = await page.evaluate(() => JSON.stringify([document.cookie, { ...sessionStorage }, { ...localStorage }, location.href, history.length]));
  expect(held).not.toContain(token);
  expect(held).not.toContain("bt_auth_");
}

test("the gate opens the session that was asked for, and the browser is let in from then on", async ({ browser }) => {
  const id = await aSession(browser);
  const context = await browser.newContext();
  const page = await context.newPage();

  // Nothing yet: the gate. A token that is not the one: said, and the
  // gate stays — with what was asked for.
  const first = await page.goto(`${base}/?session=${id}`);
  expect(first.status()).toBe(401);
  await gate(page);
  await expect(page.getByText("That token did not match.")).toHaveCount(0);
  await page.locator("input[name=token]").fill("not-the-token");
  await page.locator("button[type=submit]").click();
  await expect(page.getByText("That token did not match.")).toBeVisible();
  expect(page.url()).not.toContain("not-the-token");
  expect(await context.cookies()).toHaveLength(0);

  // The token: the session that was asked for, at once.
  await page.locator("input[name=token]").fill(TOKEN);
  await page.locator("button[type=submit]").click();
  await connected(page);
  expect(page.url()).toBe(`${base}/?session=${id}`);
  expect(await page.evaluate(() => sessionId)).toBe(id);
  await holdsNoToken(page, TOKEN);

  // What lets it in: a cookie the page cannot read, which is not the
  // token, and which outlives the browser.
  const cookies = await context.cookies();
  expect(cookies).toHaveLength(1);
  expect(cookies[0].name).toBe(`bt_auth_${port}`);
  expect(cookies[0].httpOnly).toBe(true);
  expect(cookies[0].sameSite).toBe("Lax");
  expect(cookies[0].value).not.toContain(TOKEN);
  expect(cookies[0].expires).toBeGreaterThan(Date.now() / 1000 + 300 * 24 * 3600);

  // A reload.
  await page.reload();
  await connected(page);
  expect(await page.evaluate(() => sessionId)).toBe(id);
  await holdsNoToken(page, TOKEN);
  // What the page asks the server for is let in: the tabs are listed, a
  // rename is taken.
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  const renamed = await page.evaluate(async (id) => {
    const res = await fetch("/sessions/" + id + authQuery(), { method: "PATCH", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ name: "let in" }) });
    return res.status;
  }, id);
  expect(renamed).toBe(200);

  // A new tab of the browser.
  const tab = await context.newPage();
  const opened = await tab.goto(`${base}/?session=${id}`);
  expect(opened.status()).toBe(200);
  await connected(tab);
  await holdsNoToken(tab, TOKEN);
  await tab.close();

  // The browser started again: what it kept is its cookies.
  const kept = await context.storageState();
  await context.close();
  const again = await browser.newContext({ storageState: kept });
  const back = await again.newPage();
  expect((await back.goto(`${base}/?session=${id}`)).status()).toBe(200);
  await connected(back);
  expect(await back.evaluate(() => sessionId)).toBe(id);

  // Another site's page in this browser is not let in with that cookie:
  // a WebSocket and a request that changes something, from another origin
  // (another port of this machine), are refused. (The request is one a
  // page can send to another site without being asked: a POST that closes
  // the session.)
  const other = net.createServer((socket) => {
    socket.once("data", () => socket.end("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 14\r\nConnection: close\r\n\r\n<p>another</p>"));
  });
  await new Promise((resolve) => other.listen(0, "127.0.0.1", resolve));
  const stranger = await again.newPage();
  await stranger.goto(`http://127.0.0.1:${other.address().port}/`);
  const refused = await stranger.evaluate(async ({ base, id }) => {
    const socket = await new Promise((resolve) => {
      const ws = new WebSocket(base.replace("http", "ws") + "/ws?session=" + id);
      ws.onopen = () => { ws.close(); resolve("open"); };
      ws.onerror = () => resolve("refused");
    });
    const request = await fetch(base + "/sessions/" + id + "/close", { method: "POST", credentials: "include", mode: "no-cors" }).then(() => "sent", (e) => "not sent: " + e);
    return { socket, request };
  }, { base, id });
  expect(refused.socket).toBe("refused");
  expect(refused.request).toBe("sent");
  other.close();
  // The request went out, and was not let in: the session is still there
  // — listed, and the page is on it.
  const listed = await (await fetch(base + "/sessions", { headers: { Authorization: "Bearer " + TOKEN } })).json();
  expect(listed.map((s) => s.id)).toContain(id);
  await back.reload();
  await connected(back);
  expect(await back.evaluate(() => sessionId)).toBe(id);
  // (The same request from the page itself is let in: that is what was refused.)
  expect(await back.evaluate((id) => fetch("/sessions/" + id + "/close", { method: "POST" }).then((r) => r.status), id)).toBe(200);
  await again.close();
});

test("a page opened with the token in its address lets the browser in too, and keeps no token", async ({ browser }) => {
  const context = await browser.newContext();
  const page = await context.newPage();
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await connected(page);
  await holdsNoToken(page, TOKEN);
  const id = await page.evaluate(() => sessionId);
  // Without the token from here on.
  await page.goto(`${base}/?session=${id}`);
  await connected(page);
  await holdsNoToken(page, TOKEN);
  await context.close();
});

test("another token in the config: what the browser kept lets it in no more", async ({ browser }) => {
  const context = await browser.newContext();
  const page = await context.newPage();
  await page.goto(`${base}/?token=${TOKEN}`);
  await expect(page.locator("#connection")).toBeVisible();
  expect(await context.cookies()).toHaveLength(1);

  await stop();
  await start(OTHER);
  try {
    // The page that is open is opened again by itself, and is at the gate.
    await gate(page);
    // So is a new one; the old token is not the one.
    const tab = await context.newPage();
    expect((await tab.goto(`${base}/`)).status()).toBe(401);
    await gate(tab);
    await tab.locator("input[name=token]").fill(TOKEN);
    await tab.locator("button[type=submit]").click();
    await expect(tab.getByText("That token did not match.")).toBeVisible();
    // The new one is.
    await tab.locator("input[name=token]").fill(OTHER);
    await tab.locator("button[type=submit]").click();
    await expect(tab.locator("#connection")).toBeVisible();
    expect(tab.url()).toBe(`${base}/`);
  } finally {
    await context.close();
    await stop();
    await start(TOKEN);
  }
});

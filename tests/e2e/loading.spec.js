// The loading display (Issue #119, BT-009 FR-11).
//
// From the moment a session is asked for until its screen is on show, the
// page says what it is doing — connecting, receiving the history, drawing
// it — how long it has taken, when nothing moves any more, and when it
// failed. A load that is quick is not announced at all.
//
// The server's frames are held back on their way to the page (Playwright's
// WebSocket routing), so each step can be looked at for as long as needed.
// What the display showed, in order, is recorded in the page.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
const ROWS = 60000;
let server, tmp, base, wsBase, printer;
let big;   // a session with a long history
let small; // a session with a short one

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

// A session made over a WebSocket of the test's own: `command` is typed
// into it, and `until` is waited for in what it prints.
function makeSession(command, until) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(`${wsBase}/ws?token=${TOKEN}&session=new`);
    ws.binaryType = "arraybuffer";
    const decoder = new TextDecoder();
    let id = null, seen = "", typed = false;
    const timer = setTimeout(() => { ws.close(); reject(new Error(`"${until}" was not printed`)); }, 60000);
    ws.onmessage = (ev) => {
      if (typeof ev.data === "string") {
        let msg = null;
        try { msg = JSON.parse(ev.data); } catch (e) { /* output */ }
        if (msg && msg.type === "session") {
          id = msg.id;
          ws.send(JSON.stringify({ type: "resize", rows: 30, cols: 120 }));
          return;
        }
        if (msg && msg.type) return;
        seen += ev.data;
      } else {
        seen += decoder.decode(new Uint8Array(ev.data), { stream: true });
      }
      // The shell's prompt is up: type the command, once.
      if (!typed && id && seen.length > 0) {
        typed = true;
        setTimeout(() => ws.send(JSON.stringify({ type: "input", data: command + "\r" })), 1500);
      }
      if (seen.includes(until)) {
        clearTimeout(timer);
        ws.close();
        resolve(id);
      }
      if (seen.length > 200000) seen = seen.slice(-1000);
    };
    ws.onerror = () => { clearTimeout(timer); reject(new Error("the test's own connection failed")); };
  });
}

test.beforeAll(async () => {
  test.setTimeout(180000);
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-loading-"));
  // Prints `row-1-` … `row-<n>-`, then a line that says it is done.
  printer = path.join(tmp, "rows.js").replace(/\\/g, "/");
  fs.writeFileSync(printer, `
const n = Number(process.argv[2]);
let out = "";
for (let i = 1; i <= n; i++) {
  out += "row-" + i + "-\\r\\n";
  if (i % 2000 === 0) { process.stdout.write(out); out = ""; }
}
process.stdout.write(out + "PRINTED" + "-" + n + "\\r\\n");
`);
  const port = await freePort();
  const cfg = path.join(tmp, "config.toml");
  // A history long enough for its drawing to take more than one frame.
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = false\nscrollback_bytes = 4194304\n`);
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  server = spawn(program, ["--config", cfg], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore" });
  base = `http://127.0.0.1:${port}`;
  wsBase = `ws://127.0.0.1:${port}`;
  const deadline = Date.now() + 20000;
  for (;;) {
    try {
      const res = await fetch(`${base}/version`, { headers: { Authorization: `Bearer ${TOKEN}` } });
      if (res.ok) break;
    } catch (e) { /* not listening yet */ }
    if (Date.now() > deadline) throw new Error("the server did not start");
    await new Promise((r) => setTimeout(r, 200));
  }
  big = await makeSession(`node "${printer}" ${ROWS}`, `PRINTED-${ROWS}`);
  small = await makeSession(`node "${printer}" 5`, "PRINTED-5");
});

test.afterAll(async () => {
  if (server) server.kill();
  await new Promise((r) => setTimeout(r, 300));
  try { fs.rmSync(tmp, { recursive: true, force: true }); } catch (e) { /* a shell may still hold it */ }
});

// Holds the server's frames back on their way to the page. `open` lets
// everything through; `refuse` closes that many connections at once,
// before the server is asked at all.
async function gate(page, { open = false } = {}) {
  const g = { open, refuse: 0, held: [], connections: 0 };
  await page.routeWebSocket(/\/ws\?/, (ws) => {
    g.connections++;
    if (g.refuse > 0) { g.refuse--; ws.close({ code: 1011, reason: "refused by the test" }); return; }
    const upstream = ws.connectToServer();
    upstream.onMessage((m) => {
      if (g.open && !g.held.length) ws.send(m);
      else g.held.push({ m, send: () => { try { ws.send(m); } catch (e) { /* that connection is gone */ } } });
    });
  });
  // Lets the held frames through, up to and including the first that `stop` picks.
  g.releaseUntil = async (stop) => {
    const deadline = Date.now() + 20000;
    for (;;) {
      while (g.held.length) {
        const f = g.held.shift();
        f.send();
        if (stop(f.m)) return;
      }
      if (Date.now() > deadline) throw new Error("the frame waited for did not come");
      await new Promise((r) => setTimeout(r, 20));
    }
  };
  g.releaseAll = () => { g.open = true; while (g.held.length) g.held.shift().send(); };
  return g;
}
const isHello = (m) => typeof m === "string" && m.includes('"type":"session"');
const isReplay = (m) => typeof m !== "string";

// Records what the loading display shows, in order: one entry per change.
async function record(page) {
  await page.addInitScript(() => {
    window.__loading = [];
    const snap = () => {
      const el = document.getElementById("loading");
      if (!el) return;
      const bar = document.getElementById("loadbar");
      const entry = {
        shown: !el.hidden,
        state: el.dataset.state || "",
        phase: el.dataset.phase || "",
        compact: el.classList.contains("compact"),
        title: document.getElementById("loadtitle").textContent,
        percent: bar.hidden ? null : Number(bar.getAttribute("aria-valuenow")),
        // What the terminal shows at this very moment.
        term: document.getElementById("term").textContent.replace(/\s+/g, "").length,
      };
      const last = window.__loading[window.__loading.length - 1];
      if (!last || JSON.stringify(last) !== JSON.stringify(entry)) window.__loading.push(entry);
    };
    document.addEventListener("DOMContentLoaded", () => {
      new MutationObserver(snap).observe(document.getElementById("loading"),
        { attributes: true, childList: true, characterData: true, subtree: true });
      snap();
    });
  });
}
const recorded = (page) => page.evaluate(() => window.__loading);
// The values of `key` in the order they were shown, each change once.
const sequence = (entries, key) => entries.filter((e) => e.shown).map((e) => e[key]).filter((v, i, a) => i === 0 || v !== a[i - 1]);
const termText = (page) => page.locator("#term").innerText();
const loading = (page) => page.locator("#loading");

test("the first display of a long history says each step, then gives way to the screen", async ({ page }) => {
  const g = await gate(page);
  await record(page);
  await page.goto(`${base}/?token=${TOKEN}&session=${big}`);

  // Nothing has come from the server yet: the page says it is waiting,
  // the screen under it is empty.
  await expect(loading(page)).toBeVisible();
  await expect(loading(page)).toHaveAttribute("data-state", "busy");
  await expect(loading(page)).toHaveAttribute("data-phase", "connect");
  await expect(page.locator("#loadtitle")).toContainText(/Connect/);
  await expect(page.locator('#loadsteps li[data-step="connect"]')).toHaveAttribute("data-at", "now");
  await expect(page.locator('#loadsteps li[data-step="receive"]')).toHaveAttribute("data-at", "todo");
  await expect(page.locator("header #dot, header #machine")).toHaveCount(0);
  expect((await termText(page)).trim()).toBe("");
  expect(await loading(page).evaluate((el) => el.classList.contains("compact"))).toBe(false);

  // The hello: the history is on its way, and its size is said.
  await g.releaseUntil(isHello);
  await expect(loading(page)).toHaveAttribute("data-phase", "receive");
  await expect(page.locator("#loadtitle")).toContainText(/Receiving the history \(\d+(\.\d)? (KB|MB)\)/);
  await expect(page.locator('#loadsteps li[data-step="connect"]')).toHaveAttribute("data-at", "done");
  await expect(page.locator('#loadsteps li[data-step="receive"]')).toHaveAttribute("data-at", "now");
  // The time it is taking is counted on the display.
  await expect(page.locator("#loadnote")).toHaveText(/^\d+ s$/, { timeout: 5000 });
  const first = Number((await page.locator("#loadnote").innerText()).split(" ")[0]);
  await expect.poll(async () => Number((await page.locator("#loadnote").innerText()).split(" ")[0]), { timeout: 5000 }).toBeGreaterThan(first);
  expect((await termText(page)).trim()).toBe("");

  // The replay: drawn, and the display gives way to the screen.
  await g.releaseUntil(isReplay);
  g.releaseAll();
  await expect(loading(page)).toBeHidden();
  await expect.poll(async () => await termText(page)).toContain(`PRINTED-${ROWS}`);

  const seen = await recorded(page);
  expect(sequence(seen, "phase").join(" > ")).toBe("connect > receive > draw");
  // The drawing was said as a share that only grew, and was seen under way.
  const shares = seen.filter((e) => e.shown && e.phase === "draw" && e.percent !== null).map((e) => e.percent);
  expect(shares.length).toBeGreaterThan(1);
  expect(shares.join(",")).toBe(shares.slice().sort((a, b) => a - b).join(","));
  expect(shares.some((p) => p > 0 && p < 100)).toBe(true);
  // The display went when the screen was there: no moment showed neither.
  const last = seen[seen.length - 1];
  expect(last.shown).toBe(false);
  expect(last.term).toBeGreaterThan(0);
  // …and it did not come back.
  await page.waitForTimeout(600);
  expect((await recorded(page)).length).toBe(seen.length);
});

test("a load on which nothing moves any more says so, and goes on when it moves again", async ({ page }) => {
  const g = await gate(page);
  await page.goto(`${base}/?token=${TOKEN}&session=${small}`);
  await g.releaseUntil(isHello);
  await expect(loading(page)).toHaveAttribute("data-state", "busy");
  await expect(loading(page)).toHaveAttribute("data-phase", "receive");
  // Eight seconds without anything: another state, said in words.
  await expect(loading(page)).toHaveAttribute("data-state", "stalled", { timeout: 15000 });
  await expect(page.locator("#loadnote")).toContainText(/No progress for \d+ s/);
  await expect(loading(page)).toHaveAttribute("data-phase", "receive");
  // It was only slow: the replay comes, and the screen is shown.
  g.releaseAll();
  await expect(loading(page)).toBeHidden();
  await expect.poll(async () => await termText(page)).toContain("PRINTED-5");
});

test("a load that fails says so, and another try brings the screen", async ({ page }) => {
  const g = await gate(page, { open: true });
  g.refuse = 1000;
  await page.goto(`${base}/?token=${TOKEN}&session=${small}`);
  await expect(loading(page)).toBeVisible();
  await expect(loading(page)).toHaveAttribute("data-state", "failed");
  await expect(page.locator("#loadtitle")).toContainText("The connection was lost");
  await expect(page.locator('#loadsteps li[data-step="connect"]')).toHaveAttribute("data-at", "failed");
  await expect(page.locator("#loadretry")).toBeVisible();
  // The page's own tries fail too: it stays a failure, and says it gave up.
  await expect(page.locator("#loadnote")).toContainText(/Gave up/, { timeout: 45000 });
  await expect(loading(page)).toHaveAttribute("data-state", "failed");
  expect((await termText(page)).trim()).not.toContain("PRINTED-5");
  // The server can be reached again: the button tries, and the screen comes.
  g.refuse = 0;
  await page.locator("#loadretry").click();
  await expect(loading(page)).toBeHidden();
  await expect.poll(async () => await termText(page)).toContain("PRINTED-5");
});

test("a display that is quick is not announced: neither the first one nor a change of tab", async ({ page }) => {
  // (Not the long history: a machine that is slow takes longer to read it
  // than what counts as quick, kept screen or not, and then rightly says so.)
  const other = await makeSession(`node "${printer}" 300`, "PRINTED-300");
  try {
    await record(page);
    await page.goto(`${base}/?token=${TOKEN}&session=${small}`);
    await expect.poll(async () => await termText(page)).toContain("PRINTED-5");
    await expect(page.locator("#tabs .tab")).toHaveCount(3);
    // To the other one and back, twice: its first display and kept screens.
    for (let i = 0; i < 2; i++) {
      await page.locator(`#tabs .tab[data-id="${other}"]`).click();
      await expect.poll(async () => await termText(page)).toContain("PRINTED-300");
      await page.locator(`#tabs .tab[data-id="${small}"]`).click();
      await expect.poll(async () => await termText(page)).toContain("PRINTED-5");
    }
    await page.waitForTimeout(500);
    expect((await recorded(page)).filter((e) => e.shown)).toEqual([]);
  } finally {
    await fetch(`${base}/sessions/${other}`, { method: "DELETE", headers: { Authorization: `Bearer ${TOKEN}` } });
  }
});

test("a tab whose screen has not been loaded yet shows the display; one whose screen is kept keeps it", async ({ page }) => {
  const g = await gate(page, { open: true });
  await page.goto(`${base}/?token=${TOKEN}&session=${small}`);
  await expect.poll(async () => await termText(page)).toContain("PRINTED-5");
  await expect(loading(page)).toBeHidden();

  // The other tab, never shown here: the display, over an empty screen.
  g.open = false;
  await page.locator(`#tabs .tab[data-id="${big}"]`).click();
  await expect(loading(page)).toBeVisible();
  expect(await loading(page).evaluate((el) => el.classList.contains("compact"))).toBe(false);
  expect((await termText(page)).trim()).toBe("");
  await g.releaseUntil(isHello);
  await expect(loading(page)).toHaveAttribute("data-phase", "receive");
  g.releaseAll();
  await expect(loading(page)).toBeHidden();
  await expect.poll(async () => await termText(page)).toContain(`PRINTED-${ROWS}`);

  // Back to the first tab: its screen was kept and is shown at once. That
  // it is being brought up to date is a note in the corner, over it.
  g.open = false;
  await page.locator(`#tabs .tab[data-id="${small}"]`).click();
  await expect.poll(async () => await termText(page)).toContain("PRINTED-5");
  await expect(loading(page)).toBeVisible();
  expect(await loading(page).evaluate((el) => el.classList.contains("compact"))).toBe(true);
  expect(await termText(page)).toContain("PRINTED-5");
  const box = await page.locator("#loading .lbox").boundingBox();
  const wrap = await page.locator("#termwrap").boundingBox();
  expect(box.height).toBeLessThan(wrap.height / 4);
  g.releaseAll();
  await expect(loading(page)).toBeHidden();
  expect(await termText(page)).toContain("PRINTED-5");
});

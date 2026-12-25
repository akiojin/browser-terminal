// The session tabs in a real browser, against the Rust server (built in
// rust/: `cargo build`; BT_E2E_SERVER names another binary):
//  - going back to a tab shows its screen at once, as it was left, and the
//    screen is never emptied and built again on the page;
//  - what the session printed meanwhile is there after the switch;
//  - the tabs look like tabs (the active one is raised, the others are sunk);
//  - a double-click on the active tab renames the session in the tab itself.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
let server, tmp, base;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-"));
  const port = await freePort();
  const cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = false\n`);
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  server = spawn(program, ["--config", cfg], {
    env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore",
  });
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

const screenText = (page) => page.locator("#term").innerText();
const sessions = async () => (await fetch(`${base}/sessions`, { headers: { Authorization: `Bearer ${TOKEN}` } })).json();

// Type a line into the attached session's shell.
async function run(page, line) {
  await page.locator("#termwrap").click();
  await page.keyboard.type(line);
  await page.keyboard.press("Enter");
}

// A page with one session whose shell has printed its prompt.
async function open(page) {
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await screenText(page)).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
}

// Open a second session with the + button; its tab becomes the active one.
async function openSecond(page, before) {
  await page.locator("#new").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(before + 1);
  await expect(page.locator("#tabs .tab.active")).toHaveCount(1);
  await expect.poll(async () => (await screenText(page)).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
}

test.afterEach(async () => {
  for (const s of await sessions()) {
    await fetch(`${base}/sessions/${s.id}`, { method: "DELETE", headers: { Authorization: `Bearer ${TOKEN}` } });
  }
});

test("going back to a tab shows its screen at once and never empties it", async ({ page }) => {
  await open(page);
  await run(page, "echo first-screen-marker");
  // Twice: once as typed, once as printed.
  await expect.poll(async () => (await screenText(page)).split("first-screen-marker").length - 1).toBeGreaterThanOrEqual(2);

  await openSecond(page, 1);
  await run(page, "echo second-screen-marker");
  await expect.poll(async () => (await screenText(page)).split("second-screen-marker").length - 1).toBeGreaterThanOrEqual(2);
  expect(await screenText(page)).not.toContain("first-screen-marker");

  // Click the first tab and look at the screen in the same task, then at
  // every animation frame while the attach and its replay go through.
  const seen = await page.evaluate(async () => {
    const term = document.getElementById("term");
    const look = () => {
      const text = term.innerText;
      return { first: text.includes("first-screen-marker"), second: text.includes("second-screen-marker"), empty: text.trim() === "" };
    };
    document.querySelector("#tabs .tab:not(.active)").click();
    const frames = [look()];
    const until = performance.now() + 1500;
    while (performance.now() < until) {
      await new Promise((r) => requestAnimationFrame(r));
      frames.push(look());
    }
    return frames;
  });
  expect(seen[0], "the screen right after the click").toEqual({ first: true, second: false, empty: false });
  expect(seen.length).toBeGreaterThan(10);
  expect(seen.filter((f) => f.empty).length, "frames with an empty screen").toBe(0);
  expect(seen.filter((f) => !f.first).length, "frames without the kept screen's text").toBe(0);
  expect(seen.filter((f) => f.second).length, "frames showing the other session").toBe(0);
  // The attach went through: the page is connected to the first session.
  await expect(page.locator("#connection")).toHaveText(/^connected/);
  await page.screenshot({ path: test.info().outputPath("after-switch.png") });
});

test("what a session printed while its tab was not shown is there after the switch", async ({ page }) => {
  await open(page);
  // Prints "late-marker" (the command line itself does not hold that
  // text) once the flag file is there, and then a file of its own: the
  // test decides when, and knows when it has happened.
  const flag = path.join(tmp, "late.flag").replace(/\\/g, "/");
  await run(page, `node -e "const fs=require('fs');const t=setInterval(()=>{if(fs.existsSync(process.argv[1])){clearInterval(t);console.log('late-'+'marker');fs.writeFileSync(process.argv[1]+'.done','')}},50)" "${flag}"`);
  await openSecond(page, 1);
  // Only now, with the first tab not shown, is it printed.
  fs.writeFileSync(flag, "");
  await expect.poll(() => fs.existsSync(flag + ".done"), { timeout: 20000 }).toBe(true);
  expect(await screenText(page)).not.toContain("late-marker");
  await page.locator("#tabs .tab:not(.active)").click();
  await expect.poll(() => screenText(page), { timeout: 10000 }).toContain("late-marker");
});

test("a tab chosen while eight others are kept still shows its kept screen at once", async ({ page }) => {
  test.setTimeout(180000);
  await open(page);
  await run(page, "echo oldest-screen-marker");
  await expect.poll(() => screenText(page)).toContain("oldest-screen-marker");
  // Eight more: with the ninth on show, the eight before it are kept.
  for (let n = 1; n <= 8; n++) await openSecond(page, n);
  const atOnce = await page.evaluate(() => {
    document.querySelector("#tabs .tab").click();
    return document.getElementById("term").innerText.includes("oldest-screen-marker");
  });
  expect(atOnce, "the kept screen, in the task of the click").toBe(true);
});

test("a view scrolled up stays on its lines through a switch, new output and a smaller window", async ({ page }) => {
  await open(page);
  await run(page, `node -e "for(let i=1;i<=150;i++)console.log('row-'+i+'-')"`);
  await expect.poll(() => screenText(page)).toContain("row-150-");
  // Scroll up, and note the line at the top of the view.
  await page.locator("#termwrap").hover();
  await page.mouse.wheel(0, -900);
  const topLine = () => page.evaluate(() => document.querySelector("#term .trow").innerText.trim());
  await expect.poll(topLine).toMatch(/^row-\d+-$/);
  await page.waitForTimeout(300);
  const top = await topLine();
  expect(await screenText(page)).not.toContain("row-150-");

  // The session prints ten more lines while its tab is not shown.
  const flag = path.join(tmp, "more.flag").replace(/\\/g, "/");
  await page.evaluate((line) => sendInput(line + "\r"),
    `node -e "const fs=require('fs');const t=setInterval(()=>{if(fs.existsSync(process.argv[1])){clearInterval(t);for(let i=1;i<=10;i++)console.log('more-'+i);fs.writeFileSync(process.argv[1]+'.done','')}},50)" "${flag}"`);
  await openSecond(page, 1);
  fs.writeFileSync(flag, "");
  await expect.poll(() => fs.existsSync(flag + ".done"), { timeout: 20000 }).toBe(true);

  // Back: the same line at the top at once, and still after the replay.
  await page.locator("#tabs .tab").first().click();
  expect(await topLine()).toBe(top);
  await expect(page.locator("#connection")).toHaveText(/^connected/);
  await page.waitForTimeout(800);
  expect(await topLine(), "after the replay").toBe(top);

  // Away, a smaller window, and back: the view still starts at that line.
  await page.locator("#tabs .tab").nth(1).click();
  await expect(page.locator("#tabs .tab").nth(1)).toHaveClass(/active/);
  await page.setViewportSize({ width: 1100, height: 560 });
  await page.waitForTimeout(800);
  await page.locator("#tabs .tab").first().click();
  expect(await topLine(), "in the smaller window").toBe(top);
  await page.waitForTimeout(800);
  expect(await topLine(), "in the smaller window, after the replay").toBe(top);
});

test("the screens of several tabs stay apart through repeated switches", async ({ page }) => {
  await open(page);
  await run(page, "echo tab-one-text");
  await openSecond(page, 1);
  await run(page, "echo tab-two-text");
  await openSecond(page, 2);
  await run(page, "echo tab-three-text");
  await expect.poll(() => screenText(page)).toContain("tab-three-text");
  const names = ["tab-one-text", "tab-two-text", "tab-three-text"];
  for (const i of [0, 2, 1, 0, 1, 2]) {
    const tab = page.locator("#tabs .tab").nth(i);
    if (!(await tab.getAttribute("class")).includes("active")) await tab.click();
    await expect(tab).toHaveClass(/active/);
    await expect.poll(() => screenText(page)).toContain(names[i]);
    // Settled: still this tab's text, and nobody else's.
    await page.waitForTimeout(400);
    const text = await screenText(page);
    for (const other of names) expect(text.includes(other), `${other} on tab ${i + 1}`).toBe(other === names[i]);
  }
});

test("the tabs are rows of the sidebar: the one on show stands out, and the sidebar is left of the terminal", async ({ page }) => {
  await open(page);
  await openSecond(page, 1);
  await openSecond(page, 2);
  const look = await page.evaluate(() => {
    const rgb = (c) => (c.match(/[\d.]+/g) || []).slice(0, 3).map(Number);
    const light = (c) => { const [r, g, b] = rgb(c); return 0.2126 * r + 0.7152 * g + 0.0722 * b; };
    const css = (el) => getComputedStyle(el);
    const box = (el) => { const r = el.getBoundingClientRect(); return { left: r.left, right: r.right, top: r.top, bottom: r.bottom }; };
    const active = document.querySelector("#tabs .tab.active");
    const other = document.querySelector("#tabs .tab:not(.active)");
    return {
      tabs: Array.from(document.querySelectorAll("#tabs .tab")).map(box),
      side: box(document.getElementById("sidebar")),
      header: box(document.querySelector("header")),
      term: box(document.getElementById("termwrap")),
      inHeader: !!document.querySelector("header #tabs"),
      sideLight: light(css(document.getElementById("sidebar")).backgroundColor),
      activeLight: light(css(active).backgroundColor),
      otherBg: css(other).backgroundColor,
      otherShadow: css(other).boxShadow,
      activeShadow: css(active).boxShadow,
      orientation: document.getElementById("tabs").getAttribute("aria-orientation"),
    };
  });
  // The sidebar: under the header, left of the terminal, down to the foot of the window.
  expect(look.inHeader).toBe(false);
  expect(look.side.left).toBe(0);
  expect(Math.abs(look.side.top - look.header.bottom)).toBeLessThan(1.5);
  expect(Math.abs(look.side.right - look.term.left)).toBeLessThan(1.5);
  expect(look.header.left, "the header is as wide as the window").toBe(0);
  // One tab under the other, each as wide as the list.
  expect(look.orientation).toBe("vertical");
  expect(look.tabs).toHaveLength(3);
  for (let i = 1; i < look.tabs.length; i++) {
    expect(look.tabs[i].top).toBeGreaterThanOrEqual(look.tabs[i - 1].bottom);
    expect(look.tabs[i].left).toBe(look.tabs[0].left);
    expect(look.tabs[i].right).toBe(look.tabs[0].right);
  }
  expect(look.tabs[0].left).toBeGreaterThan(look.side.left);
  expect(look.tabs[0].right).toBeLessThan(look.side.right);
  // The one on show stands out from the sidebar; the others lie flat in it.
  expect(look.activeLight).not.toBe(look.sideLight);
  expect(look.otherBg).toBe("rgba(0, 0, 0, 0)");
  expect(look.activeShadow).toContain("inset");
  expect(look.otherShadow).not.toBe(look.activeShadow);
  await page.screenshot({ path: test.info().outputPath("tabs.png") });
  await page.locator("#sidebar").screenshot({ path: test.info().outputPath("tabs-sidebar.png") });
});

// Issue #108: seats are called by their shell number, so the number the
// session got when it was made stays on its tab whatever the tab is named.
test("a tab shows its shell number beside its name, also after a rename and after the page is opened again", async ({ page }) => {
  await open(page);
  await openSecond(page, 1);
  const tabs = page.locator("#tabs .tab");
  const numbers = () => page.locator("#tabs .tab .tnum").allInnerTexts();
  const before = await numbers();
  expect(before).toHaveLength(2);
  for (const n of before) expect(n).toMatch(/^shell-\d+$/);
  expect(before[0]).not.toBe(before[1]);
  const list = await sessions();
  for (let i = 0; i < 2; i++) {
    const id = await tabs.nth(i).getAttribute("data-id");
    expect(before[i], "the number is the one the server gave the session").toBe(list.find((s) => s.id === id).name);
  }

  // The number is whole and inside its tab: nothing of it is cut off.
  const whole = async (tab) => {
    const num = tab.locator(".tnum");
    await expect(num).toBeVisible();
    const cut = await num.evaluate((el) => el.scrollWidth > el.clientWidth);
    expect(cut, "the number is not cut off").toBe(false);
    const [nb, tb] = [await num.boundingBox(), await tab.boundingBox()];
    expect(nb.width).toBeGreaterThan(20);
    expect(nb.x).toBeGreaterThanOrEqual(tb.x);
    expect(nb.x + nb.width).toBeLessThanOrEqual(tb.x + tb.width);
  };

  // Renamed in the tab — a name far longer than a tab is wide.
  const active = page.locator("#tabs .tab.active");
  const activeNumber = await active.locator(".tnum").innerText();
  const long = "bt Mac tray work — a name that is much longer than any tab";
  await active.dblclick();
  await expect(page.locator("#renameinput")).toBeFocused();
  // While the name is being typed the number is still there.
  await whole(active);
  await page.keyboard.type(long);
  await page.keyboard.press("Enter");
  await expect(page.locator("#renameinput")).toBeHidden();
  await expect(active.locator(".tname")).toContainText("bt Mac tray work");
  expect(await active.locator(".tnum").innerText()).toBe(activeNumber);
  await whole(active);
  // The name comes first, the number after it (Issue #256); the tab is no wider than before.
  expect(await active.locator(".tname").evaluate((el) => el.textContent)).toBe(long + " · " + activeNumber);
  expect(await active.getAttribute("title")).toBe(long + " · " + activeNumber);
  expect(await numbers()).toEqual(before);
  // As it is seen: the name begins the row, and the number ends it, below or beside it.
  const seen = await active.evaluate((el) => {
    const [name, num] = [".tuser", ".tnum"].map((part) => el.querySelector(part).getClientRects());
    return { name: { x: name[0].x, y: name[0].y }, end: name[name.length - 1].bottom, num: { x: num[0].x, y: num[0].y, bottom: num[0].bottom } };
  });
  expect(seen.num.y > seen.name.y || (seen.num.y === seen.name.y && seen.num.x > seen.name.x), JSON.stringify(seen)).toBe(true);
  expect(seen.num.bottom).toBeGreaterThanOrEqual(seen.end - 1);
  // Wherever the name's last line ends, the number is in one piece ("shell-" and its digits on one line).
  const split = await active.evaluate((el) => {
    const side = document.getElementById("sidebar"), num = el.querySelector(".tnum"), line = parseFloat(getComputedStyle(num).lineHeight);
    const at = [];
    for (let w = 160; w <= 480; w += 4) { side.style.width = w + "px"; if (num.getBoundingClientRect().height > line * 1.5) at.push(w); }
    side.style.width = "";
    return at;
  });
  expect(split, "the widths at which the number is split").toEqual([]);
  // The same order in what the page calls it elsewhere: the close button, the list of the tabs.
  expect(await active.locator(".tclose").getAttribute("aria-label")).toBe("Close " + long + " · " + activeNumber);
  await page.keyboard.press("Alt+Shift+F");
  await expect(page.locator("#tabslist .tpick", { hasText: long })).toContainText(long + " · " + activeNumber);
  await page.keyboard.press("Escape");
  // Renamed again, the input stands where the name was: before the number.
  await active.dblclick();
  await expect(page.locator("#renameinput")).toBeFocused();
  expect((await page.locator("#renameinput").boundingBox()).x).toBeLessThan((await active.locator(".tnum").boundingBox()).x);
  await page.keyboard.press("Escape");
  await page.screenshot({ path: test.info().outputPath("tab-number-and-name.png") });

  // Opened again, the tabs carry the same numbers, the renamed one too.
  // (With its token, which the page takes out of its address, and on the
  // same session: an address that names none opens a new one.)
  const renamedId = await active.getAttribute("data-id");
  await page.goto(`${base}/?token=${TOKEN}&session=${renamedId}`);
  await expect(tabs).toHaveCount(2);
  expect(await numbers()).toEqual(before);
  const renamed = page.locator("#tabs .tab", { hasText: "bt Mac tray work" });
  expect(await renamed.locator(".tnum").innerText()).toBe(activeNumber);
  await whole(renamed);

  // In a group and pinned it is the same; a tab without a name says its number alone.
  const unnamed = page.locator("#tabs .tab:not(.active)");
  expect(await unnamed.locator(".tname").evaluate((el) => el.textContent)).toMatch(/^shell-\d+$/);
  const send = (method, path, body) => fetch(base + path, { method, headers: { Authorization: "Bearer " + TOKEN, "Content-Type": "application/json" }, body: JSON.stringify(body) });
  expect((await send("POST", "/groups", { sessions: [renamedId], name: "work" })).status).toBe(200);
  expect((await send("PATCH", "/sessions/" + renamedId, { pinned: true })).status).toBe(200);
  await expect(page.locator(`#tabs .tab.pinned[data-id="${renamedId}"]`)).toBeVisible();
  expect(await renamed.locator(".tname").evaluate((el) => el.textContent)).toBe(long + " · " + activeNumber);
});

test("there is no Rename button: the name is changed in the tab", async ({ page }) => {
  await open(page);
  await expect(page.locator("#rename")).toHaveCount(0);
  await expect(page.getByRole("button", { name: /rename/i })).toHaveCount(0);
  expect(await page.locator("header").innerText()).not.toMatch(/Rename/);
});

test("the header folds its actions in order as the window narrows", async ({ page }) => {
  await open(page);
  await expect(page.locator("#dot, #machine, #cwd, #chip")).toHaveCount(0);
  // The button of the sidebar first, then +; the tabs are not in the header.
  await expect(page.locator(".tabrow > :first-child")).toHaveId("sidetoggle");
  await expect(page.locator("header #tabs, #headersep, #overflow")).toHaveCount(0);
  await expect(page.locator("#actions #past")).toHaveCount(0);
  const ids = ["split", "find", "alltabs", "paste", "settings"];
  const visible = () => page.locator("#actions button:visible").evaluateAll(bs => bs.map(b => b.id).sort());
  for (const id of [...ids, "more", "sidetoggle"]) {
    const button = page.locator("#" + id);
    await expect(button.locator("svg")).toBeVisible();
    await expect(button).toHaveAttribute("aria-label", /.+/);
    await expect(button).toHaveAttribute("title", /.+/);
  }
  for (let i = 0; i <= ids.length; i++) {
    await page.setViewportSize({ width: 354 - 34 * i, height: 640 });
    await expect.poll(visible).toEqual([...ids.slice(i), "more"].sort());
  }
  await page.setViewportSize({ width: 200, height: 640 });
  await page.locator("#more").click();
  for (const id of ids) await expect(page.locator('[data-action="' + id + '"]')).toBeVisible();
  await expect(page.locator("#moremenu h3")).toHaveText(["Session", "Send", "Clipboard", "View"]);
  await expect(page.locator("#copyhistory + #downloadhistory")).toHaveCount(1);
  await expect(page.locator('[data-action="split"]')).toBeDisabled();
  await expect(page.locator('[data-action="split"]')).toHaveAttribute("data-reason", "open a second tab");
  await page.locator('[data-action="find"]').click();
  await expect(page.locator("#findq")).toBeFocused();
  await page.keyboard.press("Escape");
  await page.locator("#more").click();
  await page.locator('[data-action="settings"]').click();
  await expect(page.locator("#setpanel")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.locator("#ime")).toBeFocused();
  await page.setViewportSize({ width: 1100, height: 640 });
  await expect(page.locator("#split")).toBeVisible();
  expect(await visible()).toEqual([...ids, "more"].sort());
});

test("a list longer than the sidebar scrolls, and the tab on show is kept in view", async ({ page }) => {
  test.setTimeout(120000);
  await page.setViewportSize({ width: 1100, height: 230 });
  await open(page);
  for (let n = 1; n < 6; n++) await openSecond(page, n);
  const first = page.locator("#tabs .tab").first();
  const id = await first.getAttribute("data-id");
  const scroll = () => page.locator("#tabs").evaluate((el) => ({ top: el.scrollTop, max: el.scrollHeight - el.clientHeight, across: el.scrollWidth - el.clientWidth }));
  expect((await scroll()).max, "the tabs do not fit").toBeGreaterThan(20);
  expect((await scroll()).across, "nothing sticks out sideways").toBe(0);
  // The one on show — the last one — is in view, and the first is not.
  await expect(page.locator(".tab.active")).toBeInViewport({ ratio: 0.99 });
  await expect(first).not.toBeInViewport({ ratio: 0.99 });
  // The list of all tabs: every one of them, and the past sessions.
  await page.locator("#alltabs").click();
  await expect(page.locator("#tabslist [role=option]")).toHaveCount(6);
  await expect(page.locator("#pastsection")).toBeVisible();
  await page.locator('#tabslist [data-id="' + id + '"]').click();
  await expect(first).toHaveClass(/active/);
  await expect(first).toBeInViewport({ ratio: 0.99 });
  await expect(page.locator("#ime")).toBeFocused();
});

test("a server without past sessions keeps an ended tab and explains disabled commands", async ({ page }) => {
  await page.route(/\/past-sessions(?:\?|$)/, route => route.fulfill({ status: 404 }));
  await open(page);
  // Model an older server that retains the tab after shell exit — in its
  // answers too: the page asks for the list again every few seconds.
  await page.route((url) => url.pathname === "/sessions", async (route) => {
    try {
      const response = await route.fetch();
      const sessions = await response.json();
      for (const s of sessions) s.alive = false;
      await route.fulfill({ response, json: sessions });
    } catch (e) { await route.abort().catch(() => {}); } // (the page is gone)
  });
  await page.evaluate(() => refreshSessions());
  await page.evaluate(() => {
    sessionList[0].alive = false;
    setStatus("connected (exited)", true);
    renderTabs();
  });
  await expect(page.locator(".tab.active .tstate")).toContainText("exited");
  await page.locator("#more").click();
  await expect(page.locator("#past")).toBeHidden();
  for (const item of ["#ctrlc", "#ctrld", '[data-action="paste"]']) {
    await expect(page.locator(item)).toBeDisabled();
    await expect(page.locator(item)).toHaveAttribute("data-reason", "session ended");
  }
  await expect(page.locator("#copyscreen")).toBeEnabled();
  await page.keyboard.press("Escape");
  await page.locator("#alltabs").click();
  await expect(page.locator("#tabslist .pname")).toContainText("exited");
  await expect(page.locator("#pastsection")).toBeHidden();
});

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

test("the tabs look like tabs: the active one is raised, the others are sunk", async ({ page }) => {
  await open(page);
  await openSecond(page, 1);
  await openSecond(page, 2);
  const look = await page.evaluate(() => {
    const rgb = (c) => (c.match(/[\d.]+/g) || []).slice(0, 3).map(Number);
    const light = (c) => { const [r, g, b] = rgb(c); return 0.2126 * r + 0.7152 * g + 0.0722 * b; };
    const css = (el) => getComputedStyle(el);
    const active = document.querySelector("#tabs .tab.active");
    const other = document.querySelector("#tabs .tab:not(.active)");
    const row = document.querySelector(".hrow.tabrow");
    const actions = document.querySelector("#actions");
    return {
      activeBg: css(active).backgroundColor,
      panelBg: css(document.querySelector("header")).backgroundColor,
      actionTop: actions.getBoundingClientRect().top,
      rowLight: light(css(row).backgroundColor),
      otherLight: light(css(other).backgroundColor),
      activeLight: light(css(active).backgroundColor),
      activeBottom: active.getBoundingClientRect().bottom,
      otherBottom: other.getBoundingClientRect().bottom,
      rowBottom: row.getBoundingClientRect().bottom,
      rowTop: row.getBoundingClientRect().top,
      activeBorderBottom: css(active).borderBottomWidth,
      activeRadius: [css(active).borderTopLeftRadius, css(active).borderBottomLeftRadius],
      otherShadow: css(other).boxShadow,
      activeShadow: css(active).boxShadow,
    };
  });
  // Tabs and actions share a row. The active tab uses the panel colour.
  expect(look.activeBg).toBe(look.panelBg);
  expect(look.actionTop).toBeGreaterThanOrEqual(look.rowTop);
  expect(look.activeBorderBottom).toBe("0px");
  expect(Math.abs(look.activeBottom - look.rowBottom)).toBeLessThan(0.6);
  expect(look.actionTop).toBeLessThan(look.rowBottom);
  // A tab, not a button: round at the top only.
  expect(parseFloat(look.activeRadius[0])).toBeGreaterThan(0);
  expect(parseFloat(look.activeRadius[1])).toBe(0);
  // The others stand on the same line, darker than the row they sit in
  // and darker than the active one, with the row's line kept along their foot.
  expect(Math.abs(look.otherBottom - look.rowBottom)).toBeLessThan(0.6);
  expect(look.otherLight).toBeLessThan(look.rowLight);
  expect(look.otherLight).toBeLessThan(look.activeLight);
  expect(look.otherShadow).toContain("inset");
  expect(look.otherShadow).not.toBe(look.activeShadow);
  await page.screenshot({ path: test.info().outputPath("tabs.png") });
  await page.locator("header").screenshot({ path: test.info().outputPath("tabs-header.png") });
});

test("a double-click on the active tab renames the session in the tab itself", async ({ page }) => {
  await open(page);
  await openSecond(page, 1);
  const active = page.locator("#tabs .tab.active");
  const input = page.locator("#renameinput");
  await expect(input).toBeHidden();

  // A click on a tab that is not the active one switches, and renames nothing.
  await page.locator("#tabs .tab:not(.active)").click();
  await expect(input).toBeHidden();
  await expect(page.locator("#tabs .tab").first()).toHaveClass(/active/);

  await active.click();
  await expect(input).toBeHidden();
  // A double-click on the active tab: the input is in that tab, in place of the name.
  await active.dblclick();
  await expect(active.locator("#renameinput")).toBeVisible();
  await expect(input).toBeFocused();
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  await page.screenshot({ path: test.info().outputPath("rename-in-tab.png") });
  await page.keyboard.type("build box");
  await page.keyboard.press("Enter");
  await expect(input).toBeHidden();
  await expect(active.locator(".tname")).toContainText("build box");
  const id = await active.getAttribute("data-id");
  expect((await sessions()).find((s) => s.id === id).user_name).toBe("build box");
  // The keyboard is back in the terminal.
  await expect(page.locator("#ime")).toBeFocused();

  // Escape leaves the name as it was.
  await active.dblclick();
  await expect(input).toBeFocused();
  await page.keyboard.type("thrown away");
  await page.keyboard.press("Escape");
  await expect(input).toBeHidden();
  await expect(active.locator(".tname")).toContainText("build box");
  expect((await sessions()).find((s) => s.id === id).user_name).toBe("build box");

  // F2 on the active tab opens the same input; an empty name clears it.
  await active.focus();
  await page.keyboard.press("F2");
  await expect(active.locator("#renameinput")).toBeVisible();
  await page.keyboard.press("Control+A");
  await page.keyboard.press("Delete");
  await page.keyboard.press("Enter");
  await expect(input).toBeHidden();
  expect((await sessions()).find((s) => s.id === id).user_name).toBeNull();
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
  // The number comes first, the name after it; the tab is no wider than before.
  expect(await active.locator(".tname").evaluate((el) => el.textContent)).toBe(activeNumber + " · " + long);
  expect(await active.getAttribute("title")).toBe(activeNumber + " · " + long);
  expect(await numbers()).toEqual(before);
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
});

test("there is no Rename button: the name is changed in the tab", async ({ page }) => {
  await open(page);
  await expect(page.locator("#rename")).toHaveCount(0);
  await expect(page.getByRole("button", { name: /rename/i })).toHaveCount(0);
  expect(await page.locator("header").innerText()).not.toMatch(/Rename/);
});

test("the header folds actions in order and remembers a drag across reloads", async ({ page }) => {
  await open(page);
  await expect(page.locator("#dot, #machine, #cwd, #chip")).toHaveCount(0);
  await expect(page.locator(".tabrow > :first-child")).toHaveId("tabs");
  await expect(page.locator("#actions #past")).toHaveCount(0);
  const ids = ["split", "find", "alltabs", "paste", "settings"];
  const visible = () => page.locator("#actions button:visible").evaluateAll(bs => bs.map(b => b.id).sort());
  for (const id of [...ids, "more"]) {
    const button = page.locator("#" + id);
    await expect(button.locator("svg")).toBeVisible();
    await expect(button).toHaveAttribute("aria-label", /.+/);
    await expect(button).toHaveAttribute("title", /.+/);
  }
  for (let i = 0; i <= ids.length; i++) {
    await page.setViewportSize({ width: 530 - 34 * i, height: 640 });
    await expect.poll(visible).toEqual([...ids.slice(i), "more"].sort());
  }
  await page.setViewportSize({ width: 320, height: 640 });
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
  const box = await page.locator("#headersep").boundingBox();
  await page.mouse.move(box.x + 5, box.y + 8);
  await page.mouse.down();
  await page.mouse.move(box.x + 65, box.y + 8);
  await page.mouse.up();
  await expect.poll(visible).toEqual(["alltabs", "more", "paste", "settings"]);
  await page.goto(`${base}/?token=${TOKEN}&session=${(await sessions())[0].id}`);
  await expect.poll(visible).toEqual(["alltabs", "more", "paste", "settings"]);
  await page.locator("#headersep").dblclick();
  await expect(page.locator("#split")).toBeVisible();
});

test("overflow lists all sessions and keeps the chosen one in the strip", async ({ page }) => {
  await open(page);
  for (let n = 1; n < 4; n++) await openSecond(page, n);
  const first = page.locator("#tabs .tab").first();
  const id = await first.getAttribute("data-id");
  await expect(page.locator("#overflow")).toBeHidden();
  // The profile button must leave room for the active tab.
  await page.evaluate(() => {
    document.getElementById("newwith").hidden = false;
  });
  await page.setViewportSize({ width: 561, height: 600 });
  await expect(page.locator(".tab.active")).toBeInViewport({ ratio: 0.99 });
  await page.setViewportSize({ width: 320, height: 600 });
  await expect(page.locator("#overflow")).toBeVisible();
  await expect(page.locator(".tab.active")).toBeInViewport({ ratio: 0.99 });
  await page.locator("#overflow").click();
  await expect(page.locator("#tabslist [role=option]")).toHaveCount(4);
  await expect(page.locator("#pastsection")).toBeVisible();
  await page.locator('#tabslist [data-id="' + id + '"]').click();
  await expect(first).toHaveClass(/active/);
  await expect(first).toBeInViewport({ ratio: 0.99 });
  await expect(page.locator("#ime")).toBeFocused();
});

test("a server without past sessions keeps an ended tab and explains disabled commands", async ({ page }) => {
  await page.route(/\/past-sessions(?:\?|$)/, route => route.fulfill({ status: 404 }));
  await open(page);
  // Model an older server that retains the tab after shell exit.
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

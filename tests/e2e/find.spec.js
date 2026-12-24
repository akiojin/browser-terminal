// The product's search (Issue #140 B1; BT-009 FR-12).
//
// Ctrl+Shift+F (or the Find button) opens a search field over the
// terminal. It searches the lines the page holds — the history and the
// screen — marks what it finds, and moves the view to a match. While the
// field has the focus the keys are the field's; with the focus on the
// terminal every key goes to the program, as before, except Ctrl+Shift+F.
// Ctrl+F goes to the program as it always did.
const { test, expect } = require("@playwright/test");
const { spawn } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");

const TOKEN = "e2e-" + require("crypto").randomBytes(16).toString("hex");
let server, tmp, base, say, reader;

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once("error", reject);
    s.listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

test.beforeAll(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), "bt-e2e-find-"));
  // What the tests search in.
  say = path.join(tmp, "say.js").replace(/\\/g, "/");
  fs.writeFileSync(say, `
const what = process.argv[2];
const out = (s) => process.stdout.write(s);
const stay = () => setInterval(() => {}, 1000);
if (what === "rows") {            // numbered lines, every tenth with the word
  const n = Number(process.argv[3]);
  let s = "";
  for (let i = 1; i <= n; i++) { s += "row-" + i + (i % 10 === 0 ? " needle" : "") + "\\r\\n"; if (i % 2000 === 0) { out(s); s = ""; } }
  out(s + "PRINTED-" + n + "\\r\\n");
  stay();
} else if (what === "kinds") {     // wide characters, colors, a line longer than the screen
  const cols = process.stdout.columns;
  out("plain target one\\r\\n");
  out("\\u65e5\\u672c\\u8a9e target \\u30c6\\u30b9\\u30c8\\r\\n");
  out("\\x1b[31mtar\\x1b[1;42mget\\x1b[0m in colors\\r\\n");
  out("x".repeat(cols - 3) + "target wrapped\\r\\n");
  out("KINDS-DONE\\r\\n");
  stay();
} else if (what === "stream") {    // a line every 100 ms, on and on
  let i = 0;
  out("STREAM-BEGUN\\r\\n");
  setInterval(() => { i++; out("tick " + i + " needle\\r\\n"); }, 100);
} else if (what === "tui") {       // a full-screen program
  out("\\x1b[?1049h\\x1b[2J\\x1b[3;5Hthe program's needle\\x1b[5;1HTUI-UP");
  process.stdin.setRawMode(true); process.stdin.resume();
  process.stdin.on("data", (d) => { if (d[0] === 0x71) { out("\\x1b[?1049l"); process.exit(0); } });
}
`);
  // What reached the program, byte by byte.
  reader = path.join(tmp, "rawkeys.js").replace(/\\/g, "/");
  fs.writeFileSync(reader, `
process.stdin.setRawMode(true);
process.stdin.resume();
process.stdout.write("READY\\r\\n");
process.stdin.on("data", (d) => {
  process.stdout.write("GOT<" + [...d].map((b) => b.toString(16).padStart(2, "0")).join(" ") + ">\\r\\n");
  if (d.length === 1 && d[0] === 4) process.exit(0); // Ctrl+D
});
`);
  const port = await freePort();
  const cfg = path.join(tmp, "config.toml");
  fs.writeFileSync(cfg, `port = ${port}\ntoken = "${TOKEN}"\nbind = "127.0.0.1"\npersist_sessions = false\n`);
  const built = path.join(__dirname, "..", "..", "rust", "target", "debug", process.platform === "win32" ? "browser-terminal.exe" : "browser-terminal");
  const program = process.env.BT_E2E_SERVER || built;
  if (!fs.existsSync(program)) throw new Error(`the server is not built: ${program} (run \`cargo build\` in rust/, or set BT_E2E_SERVER)`);
  server = spawn(program, ["--config", cfg], { env: { ...process.env, HOME: tmp, BT_NO_TRAY: "1" }, cwd: tmp, stdio: "ignore" });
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

test.afterEach(async () => {
  const list = await (await fetch(`${base}/sessions`, { headers: { Authorization: `Bearer ${TOKEN}` } })).json();
  for (const s of list) await fetch(`${base}/sessions/${s.id}`, { method: "DELETE", headers: { Authorization: `Bearer ${TOKEN}` } });
});

async function open(page) {
  await page.goto(`${base}/?token=${TOKEN}&session=new`);
  await expect(page.locator("#tabs .tab")).toHaveCount(1);
  await expect.poll(async () => (await page.locator("#term").innerText()).trim().length, { timeout: 30000 }).toBeGreaterThan(0);
  await page.waitForTimeout(1500); // the shell's line editor is up
}

const allText = (page) => page.evaluate(() => term.scrollbackText() + "\n" + term.screenText());

// Run `node say.js <args>` in the session and wait for `until` to be printed.
async function run(page, args, until) {
  await page.keyboard.type(`node "${say}" ${args}`);
  await page.keyboard.press("Enter");
  await expect.poll(() => allText(page), { timeout: 120000 }).toContain(until);
  await page.waitForTimeout(300);
}

// The lines the page shows, top to bottom.
const shown = (page) => page.evaluate(() =>
  [...document.querySelectorAll("#term .trow")].map((row) => row.innerText.replace(/\s+$/, "")));

// The marks on the page: for each, the text of the row under it within
// its width (read from the document by position, as a person sees it).
const marked = (page) => page.evaluate(() => {
  const rows = [...document.querySelectorAll("#term .trow")];
  const textUnder = (box) => {
    // The row the mark lies on, and the characters whose boxes lie inside it.
    const row = rows.find((r) => { const b = r.getBoundingClientRect(); return box.top >= b.top - 1 && box.top < b.bottom - 1; });
    if (!row) return null;
    let out = "";
    const walker = document.createTreeWalker(row, NodeFilter.SHOW_TEXT);
    const range = document.createRange();
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      for (let i = 0; i < node.data.length; ) {
        const cp = node.data.codePointAt(i);
        const len = cp > 0xffff ? 2 : 1;
        range.setStart(node, i); range.setEnd(node, i + len);
        const b = range.getBoundingClientRect();
        const mid = (b.left + b.right) / 2;
        if (b.width > 0 && mid > box.left && mid < box.right) out += node.data.slice(i, i + len);
        i += len;
      }
    }
    return out;
  };
  return [...document.querySelectorAll("#findmarks .fmark")].map((m) => {
    const box = m.getBoundingClientRect();
    return { text: textUnder(box), cur: m.classList.contains("cur") };
  });
});

const count = (page) => page.locator("#findcount").innerText();
// What lies under the marks, in order ("|" between marks). The marks are
// painted with the next frame: it is waited for.
const underMarks = (page) => marked(page).then((marks) => marks.map((m) => m.text).join("|"));

test("Ctrl+Shift+F opens the search; it finds, counts, marks and moves the view; Esc closes it", async ({ page }) => {
  await open(page);
  await run(page, "rows 3000", "PRINTED-3000");
  await expect(page.locator("#findbar")).toBeHidden();

  await page.keyboard.press("Control+Shift+F");
  await expect(page.locator("#findbar")).toBeVisible();
  await expect(page.locator("#findq")).toBeFocused();
  await page.keyboard.type("needle");
  // 300 lines have the word; the one chosen is the last in view.
  await expect.poll(() => count(page)).toBe("300 / 300");
  await expect.poll(() => underMarks(page)).toMatch(/^needle(\|needle)*$/);
  let marks = await marked(page);
  expect(marks.filter((m) => m.cur).length).toBe(1);
  expect(marks[marks.length - 1].cur, "the last match in view is the current one").toBe(true);
  expect((await shown(page)).join("\n")).toContain("row-3000 needle");

  // Enter: the match before (older). The view follows when it leaves it.
  for (let i = 0; i < 9; i++) await page.keyboard.press("Enter");
  await expect.poll(() => count(page)).toBe("291 / 300");
  await expect.poll(async () => (await shown(page)).join("\n")).toContain("row-2910 needle");
  expect((await shown(page)).join("\n")).not.toContain("row-3000");
  marks = await marked(page);
  expect(marks.filter((m) => m.cur).length).toBe(1);
  // Shift+Enter: the match after (newer).
  await page.keyboard.press("Shift+Enter");
  await expect.poll(() => count(page)).toBe("292 / 300");
  // The buttons do the same.
  await page.locator("#findprev").click();
  await expect.poll(() => count(page)).toBe("291 / 300");
  await page.locator("#findnext").click();
  await page.locator("#findnext").click();
  await expect.poll(() => count(page)).toBe("293 / 300");
  await expect(page.locator("#findq")).toBeFocused();
  // Past the last match it goes round to the first, and back.
  await page.evaluate(() => { for (let i = 0; i < 7; i++) document.getElementById("findnext").click(); });
  await expect.poll(() => count(page)).toBe("300 / 300");
  await page.keyboard.press("Shift+Enter");
  await expect.poll(() => count(page)).toBe("1 / 300");
  await expect.poll(async () => (await shown(page)).join("\n")).toContain("row-10 needle");
  await page.keyboard.press("Enter");
  await expect.poll(() => count(page)).toBe("300 / 300");
  await page.keyboard.press("Shift+Enter");

  // More letters: fewer matches. No match: it says so, and nothing is marked.
  await page.keyboard.press("ControlOrMeta+a");
  await page.keyboard.type("row-12");
  await expect.poll(() => count(page)).toMatch(/^\d+ \/ 111$/); // row-12, row-120…129, row-1200…1299
  await page.keyboard.type("zzz");
  await expect.poll(() => count(page)).toBe("0");
  await expect(page.locator("#findbar")).toHaveClass(/none/);
  expect((await marked(page)).length).toBe(0);

  // Esc: the field goes, the marks go, the view stays, the terminal has the focus.
  await page.keyboard.press("ControlOrMeta+a");
  await page.keyboard.type("row-1500");
  await expect.poll(async () => (await shown(page)).join("\n")).toContain("row-1500");
  const before = await shown(page);
  await page.keyboard.press("Escape");
  await expect(page.locator("#findbar")).toBeHidden();
  expect((await marked(page)).length).toBe(0);
  expect(await shown(page)).toEqual(before);
  await expect(page.locator("#ime")).toBeFocused();
});

test("the Find button opens the search, and its × closes it", async ({ page }) => {
  await open(page);
  await run(page, "rows 50", "PRINTED-50");
  await page.locator("#find").click();
  await expect(page.locator("#findbar")).toBeVisible();
  await expect(page.locator("#findq")).toBeFocused();
  await page.keyboard.type("row-4");
  await expect.poll(() => count(page)).toMatch(/ \/ 11$/); // row-4, row-40…49
  await page.locator("#findclose").click();
  await expect(page.locator("#findbar")).toBeHidden();
  await expect(page.locator("#ime")).toBeFocused();
  // Opened again it has the text it had, selected: typing replaces it.
  await page.keyboard.press("Control+Shift+F");
  await expect(page.locator("#findq")).toHaveValue("row-4");
  await page.keyboard.type("row-5");
  await expect(page.locator("#findq")).toHaveValue("row-5");
});

test("letters match whatever their case, and exactly when asked", async ({ page }) => {
  await open(page);
  await run(page, "rows 100", "PRINTED-100");
  await page.keyboard.press("Control+Shift+F");
  await page.keyboard.type("NEEDLE");
  await expect.poll(() => count(page)).toMatch(/ \/ 10$/);
  await page.locator("#findcase").click();
  await expect(page.locator("#findcase")).toHaveAttribute("aria-pressed", "true");
  await expect.poll(() => count(page)).toBe("0");
  await page.locator("#findcase").click();
  await expect.poll(() => count(page)).toMatch(/ \/ 10$/);
});

test("a pattern is searched for when asked, and what is no pattern says why (Issue #193)", async ({ page }) => {
  await open(page);
  await run(page, "rows 100", "PRINTED-100");
  await page.keyboard.press("Control+Shift+F");
  await page.keyboard.type("row-[1-3]0 needle$");
  // As a text, the signs are themselves: nothing.
  await expect.poll(() => count(page)).toBe("0");
  await expect(page.locator("#findre")).toHaveAttribute("aria-pressed", "false");
  await page.locator("#findre").click();
  await expect(page.locator("#findre")).toHaveAttribute("aria-pressed", "true");
  await expect(page.locator("#findq")).toBeFocused();
  await expect.poll(() => count(page)).toMatch(/ \/ 3$/);
  await page.keyboard.press("Enter");
  await expect.poll(() => underMarks(page)).toContain("row-30 needle");
  // Letters, whatever their case — and exactly when asked.
  await page.locator("#findq").fill("ROW-\\d0 NEEDLE");
  await expect.poll(() => count(page)).toMatch(/ \/ 9$/);
  await page.locator("#findcase").click();
  await expect.poll(() => count(page)).toBe("0");
  await page.locator("#findcase").click();
  // What is no pattern: why, no count, no marks, and no search further back.
  await page.locator("#findq").fill("(row");
  await expect(page.locator("#finderr")).toBeVisible();
  await expect(page.locator("#finderr")).toHaveText("Not a pattern: ( is not closed");
  await expect(page.locator("#findq")).toHaveAttribute("aria-invalid", "true");
  // (The field points at where why is written, for as long as it is wrong.)
  await expect(page.locator("#findq")).toHaveAttribute("aria-errormessage", "finderr");
  await expect(page.locator("#findq")).toHaveAttribute("aria-describedby", "finderr");
  expect(await count(page)).toBe("");
  await expect(page.locator("#findmarks .fmark")).toHaveCount(0); // (not one mark, wherever it would be)
  // ("Search older" goes too: tests/e2e/find-older.spec.js, where there is older history to search.)
  await page.locator("#findq").fill("(row)-\\1");
  await expect(page.locator("#finderr")).toContainText("not supported");
  await page.locator("#findq").fill("row-\\xG0");
  await expect(page.locator("#finderr")).toHaveText("Not a pattern: \\x needs two hex digits");
  // Made right, it is searched for.
  await page.locator("#findq").fill("(row)-7\\b");
  await expect(page.locator("#finderr")).toBeHidden();
  await expect(page.locator("#findq")).not.toHaveAttribute("aria-invalid", "true");
  await expect.poll(() => count(page)).toMatch(/ \/ 1$/);
  // Off again: a text, and a text is never wrong.
  await page.locator("#findq").fill("(row");
  await expect(page.locator("#finderr")).toBeVisible();
  await page.locator("#findre").click();
  await expect(page.locator("#finderr")).toBeHidden();
  await expect.poll(() => count(page)).toBe("0");
});

test("wide characters, colored text and a wrapped line are found and marked where they are", async ({ page }) => {
  await open(page);
  await run(page, "kinds", "KINDS-DONE");
  await page.keyboard.press("Control+Shift+F");
  await page.keyboard.type("target");
  // (The command line that started the program has no "target" in it.)
  await expect.poll(() => count(page)).toMatch(/ \/ 4$/);
  // The wrapped one is two marks, one on each row.
  await expect.poll(() => underMarks(page), { message: "what lies under the marks" }).toBe("target|target|target|tar|get");

  // Wide characters: the mark is as wide as they are.
  await page.keyboard.press("ControlOrMeta+a");
  await page.keyboard.type("本語 target テス");
  await expect.poll(() => count(page)).toBe("1 / 1");
  await expect.poll(() => underMarks(page)).toBe("本語 target テス");

  // Over the wrap, with the text before it.
  await page.keyboard.press("ControlOrMeta+a");
  await page.keyboard.type("xxxtarget wrapped");
  await expect.poll(() => count(page)).toBe("1 / 1");
  await expect.poll(() => underMarks(page)).toBe("xxxtar|get wrapped");

  // The marks are not text: what is selected and copied is the terminal's.
  const text = await page.locator("#term").innerText();
  expect(text).toContain("in colors");
  expect(await page.evaluate(() => document.getElementById("findmarks").innerText)).toBe("");
  expect(await page.evaluate(() => term.visibleText(viewOffset))).toContain("target in colors");
});

test("while output keeps coming, the count grows and the view stays", async ({ page }) => {
  await open(page);
  await run(page, "rows 400", "PRINTED-400");
  await page.keyboard.press("Control+c");
  await page.waitForTimeout(500);
  await run(page, "stream", "STREAM-BEGUN");
  await page.keyboard.press("Control+Shift+F");
  await page.keyboard.type("row-100 needle");
  await expect.poll(() => count(page)).toBe("1 / 1");
  await expect.poll(async () => (await shown(page)).join("\n")).toContain("row-100 needle");
  const before = await shown(page);
  // Another text, found in what keeps coming — and in the line the current
  // match is on: that one is the current match. The number of matches grows…
  await page.keyboard.press("ControlOrMeta+a");
  await page.keyboard.type("needle");
  const total = async () => Number((await count(page)).split(" / ")[1]);
  const first = await total();
  await expect.poll(total, { timeout: 10000 }).toBeGreaterThan(first + 5);
  // … the current match is still the one it was, and the view did not move.
  const cur = (await count(page)).split(" / ")[0];
  await page.waitForTimeout(600);
  expect((await count(page)).split(" / ")[0]).toBe(cur);
  expect(await shown(page)).toEqual(before);
  const marks = await marked(page);
  expect(marks.filter((m) => m.cur).length).toBe(1);
  expect(marks.every((m) => m.text === "needle")).toBe(true);
});

test("under a full-screen program the history and the program's screen are searched", async ({ page }) => {
  await open(page);
  await run(page, "rows 200", "PRINTED-200");
  await page.keyboard.press("Control+c");
  await page.waitForTimeout(500);
  await page.keyboard.type(`node "${say}" tui`);
  await page.keyboard.press("Enter");
  await expect(page.locator("#term")).toContainText("TUI-UP", { timeout: 30000 });
  const history = await page.evaluate(() => { let n = 0; for (const r of term.scrollback) if (term.rowText(r).includes("needle")) n++; return n; });

  await page.keyboard.press("Control+Shift+F");
  await page.keyboard.type("needle");
  await expect.poll(() => count(page)).toBe(`${history + 1} / ${history + 1}`);
  await expect.poll(() => underMarks(page), { message: "the program's screen" }).toBe("needle");
  // The match before is in the history: the view goes there, and back.
  await page.keyboard.press("Enter");
  await expect.poll(() => count(page)).toBe(`${history} / ${history + 1}`);
  await expect.poll(async () => (await shown(page)).join("\n")).toMatch(/row-\d+ needle/);
  await page.keyboard.press("Shift+Enter");
  await expect.poll(async () => (await shown(page)).join("\n")).toContain("the program's needle");
  // Esc closes the search — it is not sent to the program — and then keys are the program's.
  await page.keyboard.press("Escape");
  await expect(page.locator("#findbar")).toBeHidden();
  await expect(page.locator("#term")).toContainText("TUI-UP");
  await page.keyboard.press("q");
  await expect(page.locator("#term")).not.toContainText("TUI-UP", { timeout: 10000 });
});

test("the keys are the search's only while its field has the focus", async ({ page }) => {
  await open(page);
  await page.keyboard.type(`node "${reader}"`);
  await page.keyboard.press("Enter");
  await expect.poll(() => allText(page), { timeout: 30000 }).toContain("READY");
  const got = async () => [...(await allText(page)).matchAll(/GOT<([0-9a-f ]*)>/g)].map((m) => m[1]).join(" ");

  // Ctrl+F goes to the program, as it always did.
  await page.keyboard.press("Control+f");
  await expect.poll(got).toBe("06");
  // Ctrl+Shift+F is the product's: nothing reaches the program.
  await page.keyboard.press("Control+Shift+F");
  await expect(page.locator("#findq")).toBeFocused();
  // In the field: letters, Enter, Shift+Enter, the arrows, Ctrl+A, Ctrl+F — none reaches the program.
  await page.keyboard.type("READY");
  await page.keyboard.press("Enter");
  await page.keyboard.press("Shift+Enter");
  await page.keyboard.press("ArrowLeft");
  await page.keyboard.press("ControlOrMeta+a");
  await page.keyboard.press("Control+f");
  await page.keyboard.press("Control+Shift+F");
  await expect(page.locator("#findq")).toBeFocused();
  await page.waitForTimeout(400);
  expect(await got()).toBe("06");

  // The field stays open and the terminal is clicked: every key is the
  // program's again — Esc and F3 too — and the field is still there.
  await page.locator("#termwrap").click({ position: { x: 200, y: 300 } });
  await expect(page.locator("#ime")).toBeFocused();
  await page.keyboard.press("x");
  await page.keyboard.press("Escape");
  await page.keyboard.press("F3");
  await page.keyboard.press("Enter");
  await page.keyboard.press("Control+f");
  await expect.poll(got).toBe("06 78 1b 1b 4f 52 0d 06");
  await expect(page.locator("#findbar")).toBeVisible();
  // Ctrl+Shift+F from the terminal goes back into the field.
  await page.keyboard.press("Control+Shift+F");
  await expect(page.locator("#findq")).toBeFocused();
  // Closed: everything is the program's.
  await page.keyboard.press("Escape");
  await expect(page.locator("#findbar")).toBeHidden();
  await page.keyboard.press("y");
  await page.keyboard.press("Escape");
  await page.keyboard.press("Control+f");
  await expect.poll(got).toBe("06 78 1b 1b 4f 52 0d 06 79 1b 06");
});

test("another tab is searched afresh, with the field still open", async ({ page }) => {
  await open(page);
  await run(page, "rows 100", "PRINTED-100");
  await page.locator("#new").click();
  await expect(page.locator("#tabs .tab")).toHaveCount(2);
  await page.waitForTimeout(2000);
  await run(page, "rows 30", "PRINTED-30");
  await page.keyboard.press("Control+Shift+F");
  await page.keyboard.type("needle");
  await expect.poll(() => count(page)).toMatch(/ \/ 3$/);
  await page.locator("#tabs .tab").first().click();
  await expect(page.locator("#findbar")).toBeVisible();
  await expect.poll(() => count(page), { timeout: 15000 }).toMatch(/(^| \/ )10$/);
  await expect.poll(() => underMarks(page)).toMatch(/^needle(\|needle)*$/);
});

test("a full history of 50,000 lines is searched within 0.2 s", async ({ page }) => {
  test.setTimeout(240000);
  await open(page);
  await run(page, "rows 52000", "PRINTED-52000");
  expect(await page.evaluate(() => term.scrollback.length)).toBeGreaterThanOrEqual(49000);
  await page.keyboard.press("Control+Shift+F");
  // The search itself, timed on the page: the first search of a text reads every line.
  const times = await page.evaluate(() => {
    const out = [];
    for (const text of ["needle", "row-4", "e"]) {
      const f = new TermFind();
      f.set(text, false);
      const t0 = performance.now();
      f.update(term);
      out.push({ text, ms: performance.now() - t0, matches: f.count, lines: term.scrollback.length + term.rows });
    }
    return out;
  });
  console.log("search of a full history:", JSON.stringify(times));
  for (const t of times) expect(t.ms, `${t.text}: ${t.matches} matches in ${t.lines} lines`).toBeLessThan(200);
  // A pattern (Issue #193): within 1 s — and one that would stop the browser's own matcher, too.
  const patterns = await page.evaluate(() => {
    const out = [];
    for (const text of ["row-\\d+ needle$", "(row|line)-[0-9]*5\\b", "(\\w+)+!$", "(.*)*x"]) {
      const f = new TermFind();
      f.set(text, false, true);
      const t0 = performance.now();
      f.update(term);
      out.push({ text, ms: performance.now() - t0, matches: f.count, error: f.error });
    }
    return out;
  });
  console.log("patterns over a full history:", JSON.stringify(patterns));
  for (const p of patterns) { expect(p.error).toBe(""); expect(p.ms, p.text).toBeLessThan(1000); }
  expect(patterns[0].matches).toBeGreaterThan(4000);
  // And as a person does it: type, and the count is there.
  const t0 = Date.now();
  await page.keyboard.type("needle");
  await expect.poll(() => count(page), { intervals: [20] }).toMatch(/^\d{4} \/ \d{4}$/); // every tenth of some 50,000 lines
  console.log("typed and counted in", Date.now() - t0, "ms");
});

// Shell checks (Issue #73): Japanese output in sessions of Windows
// PowerShell 5.1 and of cmd.exe. The protocol and UI suites run on the
// default shell (PowerShell 7 where it is installed); here the server is
// configured with each of the other two.
//
// What is compared is the printed (and, in the page, the rendered) string
// itself: garbled output is still valid UTF-8, so "it decoded" proves
// nothing. The server sets the console output code page to UTF-8 at every
// shell start; a garbled line (Issue #73) is a failure (see checkIssue73
// in lib.js and checkIssue73Cmd below).
//
// Windows only: on another platform the suite has nothing to run.
'use strict';

const path = require('path');
const fs = require('fs');
const {
  JP_TEXT, sleep, startServer, stopServer, request, wsOpen, stripAnsi, pollFor, readStore,
  assert, assertEq, runChecks, checkIssue73, markerCommand, readMarked, CheckError,
} = require('./lib');
const ui = require('./ui');
const { selected } = require('./features');

const SYSTEM32 = `${process.env.SystemRoot || 'C:\\Windows'}\\System32`;
// The odd casing is deliberate — the shell is recognised by its file
// name, in any spelling.
const PS51 = `${SYSTEM32}\\WindowsPowerShell\\v1.0\\PowerShell.EXE`;
const CMD = `${SYSTEM32}\\Cmd.EXE`;
// How the path is written into the config (a TOML literal string): with
// forward slashes, which a config may well use. cmd.exe reads its own
// command line and takes the `/Windows/System32/…` of such a path for
// switches — the server therefore puts the program on the command line
// with backslashes, and these checks pass only if it does. (Started with
// the path as it is, cmd.exe runs parts of it as a command: it created
// directories named `.EXE` and `-NoLogo` in the home directory when this
// was tried.)
const configured = (shell) => shell.replace(/\\/g, '/');

const plainFrom = (c, from) => stripAnsi(Buffer.concat(
  c.frames.slice(from).filter((f) => f.kind === 'binary').map((f) => f.data)).toString('utf8'));

// --- PowerShell: run a command between two markers (lib.js markerCommand) -----

function psExec(c) {
  return async (command, tag, after) => {
    await c.idle(800);
    const from = c.frames.length;
    const lines = () => plainFrom(c, from).split(/\r?\n/).map((l) => l.trim());
    c.input(`${markerCommand(command, tag, after)}\r`);
    const got = await c.waitFor(() => readMarked(lines(), tag));
    assert(got, `the command did not complete: ${command}`);
    if (got.printed === undefined) {
      // Nothing between the markers: what was sent since the command,
      // as it came (escape sequences and all), for whoever reads the
      // failure.
      const raw = Buffer.concat(c.frames.slice(from).filter((f) => f.kind === 'binary').map((f) => f.data)).toString('utf8');
      got.stream = JSON.stringify(raw.slice(-1500));
    }
    return got;
  };
}

// --- cmd.exe: the same, in cmd's syntax ----------------------------------------
//
// Three lines are typed: a begin marker, the command, an end marker with
// the exit code. `%errorlevel%` is expanded when its own line is read, so
// it is the command's. The carets keep the typed lines from containing the
// markers themselves (cmd echoes `B^AG`, prints `BAG`).

const CMD_PROMPT = /^[A-Za-z]:\\[^>]*>/;

function cmdLines(command, tag) {
  const [a, b] = [tag[0], tag.slice(1)];
  return [`echo ${a}^${b}^<`, command, `echo ${a}^${b}:%errorlevel%`];
}

// What `command` printed and its exit code; null while the end marker is
// missing.
//
// cmd's console moves the cursor instead of printing a line break before
// the next prompt, so in the plain text of the stream a prompt (with the
// command echoed after it) follows the output on the SAME line:
//
//   TAG<C:\dir>type jp.txt
//   日本語 テストC:\dir>echo T^AG:%errorlevel%
//   TAG:0C:\dir>
//
// From each line between the markers the prompt and what follows it are
// cut off — the LAST drive-letter path that ends in `>`, so a path the
// command printed itself stays. In the page's rows the prompt is a row of
// its own, and the same rule leaves nothing of it.
const PROMPT_TAIL = /^(.*)[A-Za-z]:\\[^>]*>.*$/;

function readCmdMarked(lines, tag) {
  const endRe = new RegExp(`^${tag}:(-?\\d+)`);
  const end = lines.findIndex((l) => endRe.test(l));
  if (end < 0) return null;
  let begin = -1;
  for (let i = end - 1; i >= 0; i--) {
    if (lines[i].startsWith(`${tag}<`)) { begin = i; break; }
  }
  const between = begin < 0 ? [] : lines.slice(begin + 1, end)
    .map((l) => { const m = PROMPT_TAIL.exec(l); return (m ? m[1] : l).trim(); })
    .filter((l) => l !== '');
  return { printed: between.length ? between.join('\n') : undefined, exit: Number(endRe.exec(lines[end])[1]) };
}

function cmdExec(c) {
  return async (command, tag) => {
    await c.idle(800);
    const from = c.frames.length;
    const lines = () => plainFrom(c, from).split(/\r?\n/).map((l) => l.trim());
    for (const line of cmdLines(command, tag)) {
      c.input(`${line}\r`);
      await sleep(150);
    }
    const got = await c.waitFor(() => readCmdMarked(lines(), tag));
    assert(got, `the command did not complete: ${command}`);
    return got;
  };
}

// Issue #73 in a cmd.exe session, judged the way checkIssue73 judges it in
// PowerShell. `chcp` names the code page in the system's language; the
// number at the end of its line is what is read.
async function checkIssue73Cmd(exec, expected, command = 'type jp.txt') {
  const cpLine = (await exec('chcp', 'A73')).printed;
  const m = /(\d+)\s*$/.exec(cpLine || '');
  assert(m, `the session did not report its code page (got ${JSON.stringify(cpLine)})`);
  const codePage = Number(m[1]);
  const { printed, exit } = await exec(command, 'E73');
  assertEq(codePage, 65001, 'code page of the session');
  assertEq(exit, 0, `exit code of \`${command}\``);
  assertEq(printed, expected, 'the printed line');
  return `printed: ${printed} (code page ${codePage})`;
}

// --- the page ------------------------------------------------------------------

async function openPage(browser, s, id) {
  const context = await browser.newContext({ viewport: { width: 1200, height: 800 } });
  const page = await context.newPage();
  const errors = [];
  page.on('pageerror', (e) => errors.push(String(e.message)));
  await page.goto(`${s.base}/?token=${s.token}&session=${id || 'new'}`);
  await ui.attached(page, id || null, null);
  await page.click('#termwrap');
  return { context, page, errors };
}

// Type `lines` into the page and read the marked output from what the
// page holds (scrollback and screen).
//
// Every use gets tags of its own: the page also holds what earlier checks
// printed in the same session (a restored history, the wire checks'
// commands), and a marker found there would answer for this command.
let pageExecs = 0;

function pageExec(page, read, toLines) {
  pageExecs += 1;
  const mine = `p${pageExecs}`;
  return async (command, plainTag, after) => {
    const tag = `${plainTag}${mine}`;
    for (const line of toLines(command, tag, after)) {
      await ui.type(page, line);
      await sleep(150);
    }
    const deadline = Date.now() + 30000;
    while (Date.now() < deadline) {
      const got = read((await ui.allLines(page)).map((l) => l.trim()), tag);
      if (got) return got;
      await sleep(100);
    }
    throw new CheckError(`the command did not complete in the page: ${command}`);
  };
}

const PS51_CHECKS = [
  {
    id: 'W01', title: 'Windows PowerShell 5.1: the session is PowerShell 5.x; Japanese via the Unicode console API prints exactly',
    async run(ctx) {
      const c = await wsOpen(ctx.s, {});
      ctx.c = c;
      await c.waitFor((x) => x.hello());
      ctx.id = c.hello().id;
      const exec = psExec(c);
      const major = (await exec("echo ('V='+$PSVersionTable.PSVersion.Major+';E='+$PSVersionTable.PSEdition)", 'V51')).printed;
      assertEq(major, 'V=5;E=Desktop', 'the shell is Windows PowerShell 5.1');
      await exec('cd $env:BT_CONF_DIR', 'D51');
      const got = (await exec("echo ('U['+(Get-Content -Encoding utf8 jp.txt)+']')", 'U51')).printed;
      assertEq(got, `U[${JP_TEXT}]`, 'the printed line');
      return 'PowerShell 5 (Desktop)';
    },
  },
  {
    id: 'W02', title: 'Windows PowerShell 5.1: Japanese as UTF-8 bytes from a native program prints exactly (#73) — `cmd /c type` and findstr',
    async run({ c }) {
      const exec = psExec(c);
      const note = await checkIssue73(exec, JP_TEXT);
      // A second native program, one that writes the bytes itself.
      const again = await exec('findstr /R . jp.txt', 'F51');
      assertEq(again.exit, 0, 'exit code of findstr');
      assertEq(again.printed, JP_TEXT, 'the line findstr printed');
      // The setting holds across prompts (spike S5: chcp alone does not).
      const cp = (await exec("echo ('CP='+[Console]::OutputEncoding.CodePage)", 'P51')).printed;
      assertEq(cp, 'CP=65001', 'the console output code page, several commands later');
      return note;
    },
  },
  {
    id: 'W03', title: 'Windows PowerShell 5.1, E2E: the page renders the native program\'s Japanese and Japanese typed into the page, exactly',
    async run({ s, id, browser }) {
      const { context, page, errors } = await openPage(browser, s, id);
      try {
        const exec = pageExec(page, readMarked, (command, tag, after) => [markerCommand(command, tag, after)]);
        const note = (await checkIssue73(exec, JP_TEXT)).replace(/^printed/, 'rendered');
        await page.keyboard.insertText(`echo ('[' + '${JP_TEXT}' + ']')`);
        await page.keyboard.press('Enter');
        const deadline = Date.now() + 20000;
        let lines = [];
        while (Date.now() < deadline && !(lines = await ui.allLines(page)).includes(`[${JP_TEXT}]`)) await sleep(100);
        assert(lines.includes(`[${JP_TEXT}]`), `no line reading exactly "[${JP_TEXT}]"`);
        assertEq(errors, [], 'page errors');
        return note;
      } finally {
        await context.close();
      }
    },
  },
  {
    id: 'W04', title: 'Windows PowerShell 5.1: a restored session\'s fresh shell and a reopened session\'s shell print Japanese exactly too (the setting is part of every start)',
    async run(ctx) {
      const { id } = ctx;
      ctx.c.close();
      const saved = await pollFor(() => readStore(ctx.s.dir), (st) => st.sessions.some((r) => r.id === id), 10000);
      assert(saved.ok, 'the session was not saved');
      const { dir, port } = ctx.s;
      await stopServer(ctx.s, { keep: true });
      ctx.s = await startServer({ dir, port });
      const c = await wsOpen(ctx.s, { session: id });
      await c.waitFor((x) => x.hello());
      assertEq([c.hello().restored, c.hello().alive], [true, true], 'the restored session');
      const exec = psExec(c);
      await exec('cd $env:BT_CONF_DIR', 'D52');
      const note = await checkIssue73(exec, JP_TEXT);
      c.close();
      // Closed and reopened: one more fresh shell.
      assertEq((await request(ctx.s, 'POST', `/sessions/${id}/close`)).status, 200, 'close');
      const reopened = await (await request(ctx.s, 'POST', `/past-sessions/${id}/reopen`)).json();
      const c2 = await wsOpen(ctx.s, { session: reopened.id });
      await c2.waitFor((x) => x.hello());
      const exec2 = psExec(c2);
      await exec2('cd $env:BT_CONF_DIR', 'D53');
      const again = await exec2('cmd /d /c type jp.txt', 'T53');
      assertEq([again.exit, again.printed], [0, JP_TEXT], 'the reopened session');
      c2.close();
      return `${note}; reopened: ${again.printed}`;
    },
  },
];

const CMD_CHECKS = [
  {
    id: 'W05', title: 'cmd.exe: the session is cmd; Japanese typed into it is echoed back exactly; the start leaves a clean screen',
    async run(ctx) {
      const c = await wsOpen(ctx.s, {});
      ctx.c = c;
      await c.waitFor((x) => x.hello());
      ctx.id = c.hello().id;
      assert(await c.waitFor((x) => /[A-Za-z]:\\[^>\r\n]*>\s*$/.test(x.plain()), 20000),
        `no cmd prompt: ${JSON.stringify(c.plain().slice(-200))}`);
      await c.idle(1000);
      // The start command (the code page switch) leaves nothing on the screen.
      assert(!/code page|コード ページ|chcp/i.test(c.plain()), `the start left text on the screen: ${JSON.stringify(c.plain())}`);
      const exec = cmdExec(c);
      // %ComSpec% names cmd.exe only in a cmd session (PowerShell would print it literally).
      const shell = (await exec('echo [%ComSpec%]', 'V52')).printed;
      assert(/^\[.*cmd\.exe\]$/i.test(shell || ''), `the shell is cmd.exe: ${JSON.stringify(shell)}`);
      const echoed = (await exec(`echo [${JP_TEXT}]`, 'J52')).printed;
      assertEq(echoed, `[${JP_TEXT}]`, 'Japanese typed and echoed');
      await exec('cd /d %BT_CONF_DIR%', 'D54');
      return shell;
    },
  },
  {
    id: 'W06', title: 'cmd.exe: Japanese as UTF-8 bytes prints exactly (#73) — `type`, a native program (findstr), and a child cmd',
    async run({ c }) {
      const exec = cmdExec(c);
      const note = await checkIssue73Cmd(exec, JP_TEXT);
      for (const [command, tag] of [['findstr /R . jp.txt', 'F54'], ['cmd /d /c type jp.txt', 'K54']]) {
        const got = await exec(command, tag);
        assertEq([got.exit, got.printed], [0, JP_TEXT], command);
      }
      // Still the same code page after the child processes.
      const cp = (await exec('chcp', 'P54')).printed;
      assert(/65001\s*$/.test(cp || ''), `the code page several commands later: ${JSON.stringify(cp)}`);
      // A file that is not there is an error message, not mojibake and not a hang.
      const missing = await exec('type no-such-file.txt', 'M54');
      assertEq(missing.exit, 1, 'exit code for a missing file');
      return note;
    },
  },
  {
    id: 'W07', title: 'cmd.exe, E2E: the page shows the prompt after the start, and renders the Japanese of `type` and of typed input exactly',
    async run({ s, id, browser }) {
      const { context, page, errors } = await openPage(browser, s, id);
      try {
        const exec = pageExec(page, readCmdMarked, cmdLines);
        const note = (await checkIssue73Cmd(exec, JP_TEXT)).replace(/^printed/, 'rendered');
        await page.keyboard.insertText(`echo [${JP_TEXT}-page]`);
        await page.keyboard.press('Enter');
        const deadline = Date.now() + 20000;
        let lines = [];
        while (Date.now() < deadline && !(lines = await ui.allLines(page)).includes(`[${JP_TEXT}-page]`)) await sleep(100);
        assert(lines.includes(`[${JP_TEXT}-page]`), `no line reading exactly "[${JP_TEXT}-page]"`);
        // The visible screen ends at a prompt; nothing is left half-drawn.
        const screen = (await ui.rows(page)).filter(Boolean);
        assert(CMD_PROMPT.test(screen[screen.length - 1]), `the last row is the prompt: ${JSON.stringify(screen.slice(-3))}`);
        assertEq(errors, [], 'page errors');
        return note;
      } finally {
        await context.close();
      }
    },
  },
  {
    id: 'W08', title: 'cmd.exe: a new tab opened in the page, a restored session and a reopened session all start at the UTF-8 code page',
    async run(ctx) {
      const { id, browser } = ctx;
      ctx.c.close();
      // A session the page starts itself (+).
      const { context, page } = await openPage(browser, ctx.s, id);
      let fresh;
      try {
        await page.click('#new');
        fresh = await ui.attached(page, null, id);
        await page.click('#termwrap');
        const exec = pageExec(page, readCmdMarked, cmdLines);
        await exec('cd /d %BT_CONF_DIR%', 'D55');
        await checkIssue73Cmd(exec, JP_TEXT);
      } finally {
        await context.close();
      }
      const saved = await pollFor(() => readStore(ctx.s.dir), (st) => st.sessions.length === 2, 10000);
      assert(saved.ok, 'the two sessions were not saved');
      const { dir, port } = ctx.s;
      await stopServer(ctx.s, { keep: true });
      ctx.s = await startServer({ dir, port });
      const c = await wsOpen(ctx.s, { session: id });
      await c.waitFor((x) => x.hello());
      assertEq([c.hello().restored, c.hello().alive], [true, true], 'the restored session');
      await c.idle(1500);
      const exec = cmdExec(c);
      await exec('cd /d %BT_CONF_DIR%', 'D56');
      const note = await checkIssue73Cmd(exec, JP_TEXT);
      c.close();
      assertEq((await request(ctx.s, 'POST', `/sessions/${fresh}/close`)).status, 200, 'close');
      const reopened = await (await request(ctx.s, 'POST', `/past-sessions/${fresh}/reopen`)).json();
      const c2 = await wsOpen(ctx.s, { session: reopened.id });
      await c2.waitFor((x) => x.hello());
      await c2.idle(1500);
      const exec2 = cmdExec(c2);
      await exec2('cd /d %BT_CONF_DIR%', 'D57');
      const again = await exec2('type jp.txt', 'T57');
      assertEq([again.exit, again.printed], [0, JP_TEXT], 'the reopened session');
      c2.close();
      return `${note}; reopened: ${again.printed}`;
    },
  },
];

// Run the shell checks.
async function runShells(log = console.log) {
  if (process.platform !== 'win32') return [];
  for (const shell of [PS51, CMD]) {
    if (!fs.existsSync(shell)) throw new Error(`shell not found: ${shell}`);
  }
  const results = [];
  const browser = await ui.launchBrowser();
  const only = process.env.BT_ONLY ? new RegExp(process.env.BT_ONLY) : null;
  try {
    for (const [all, shell] of [[PS51_CHECKS, PS51], [CMD_CHECKS, CMD]]) {
      // Each check builds on the one before (the session, the directory).
      const checks = selected(all, only, true);
      if (checks.length === 0) continue;
      const ctx = { s: await startServer({ config: [`shell = '${configured(shell)}'`] }), browser };
      try {
        results.push(...await runChecks(checks, ctx, log));
      } finally {
        await stopServer(ctx.s);
      }
    }
  } finally {
    await browser.close().catch(() => {});
  }
  return results;
}

module.exports = { runShells, cmdLines, readCmdMarked, checkIssue73Cmd, CMD_PROMPT };

if (require.main === module) {
  runShells().then((results) => {
    const bad = results.filter((r) => r.verdict !== r.expect);
    console.log(`shells: ${results.length - bad.length}/${results.length} as expected`);
    process.exit(bad.length ? 1 : 0);
  }).catch((e) => { console.error(e); process.exit(2); });
}

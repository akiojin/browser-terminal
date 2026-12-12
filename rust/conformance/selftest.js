// Checks of the harness's own judgement: what passes the Issue #73 checks
// and what fails them, how the marked output of a session is read, and how
// a check's command reads in the POSIX shell. Both platforms' rules are
// checked on every platform. Runs without any server, at the start of
// every run.js and on its own:
//
//   node selftest.js
'use strict';

const { checkIssue73, markerCommand, readMarked, streamLines, readStore, sh, JP_TEXT } = require('./lib');
const { checkIssue73Cmd, readCmdMarked } = require('./shells');

const GARBLED = '譌･譛ｬ隱・繝・せ繝・';
const ECHO = (tag, body) => `PS C:\\Users\\日本語\\tmp> ${markerCommand(body, tag, undefined, false)}`;

// A session described by what its screen shows for each command.
function session({ cp, main }) {
  const screens = {
    A73: [ECHO('A73', 'x'), 'A73<', `CP=${cp}`, 'A73:'],
    E73: [ECHO('E73', 'x'), 'E73<', ...main.lines, `E73:${main.exit}`],
  };
  return async (command, tag) => {
    if (!screens[tag]) throw new Error(`unexpected command: ${tag}`);
    return readMarked(screens[tag], tag);
  };
}

const CASES = [
  // [what, session, expected outcome]
  ['CP65001, prints the text',
    { cp: 65001, main: { lines: [JP_TEXT], exit: 0 } }, 'PASS'],
  ['CP932, garbled (Issue #73: the server must never do this)',
    { cp: 932, main: { lines: [GARBLED], exit: 0 } }, 'FAIL'],
  ['CP932, prints the text (the code page must be 65001 all the same)',
    { cp: 932, main: { lines: [JP_TEXT], exit: 0 } }, 'FAIL'],
  ['CP65001, garbled',
    { cp: 65001, main: { lines: [GARBLED], exit: 0 } }, 'FAIL'],
  ['CP65001, `type` fails',
    { cp: 65001, main: { lines: [JP_TEXT], exit: 1 } }, 'FAIL'],
  ['CP65001, `type` fails with a (non-ASCII) error message',
    { cp: 65001, main: { lines: ['指定されたファイルが見つかりません。'], exit: 1 } }, 'FAIL'],
  ['CP65001, `type` prints nothing (only the echo, in a non-ASCII directory)',
    { cp: 65001, main: { lines: [], exit: 0 } }, 'FAIL'],
  ['CP65001, two lines',
    { cp: 65001, main: { lines: [JP_TEXT, JP_TEXT], exit: 0 } }, 'FAIL'],
];

// The same for a cmd.exe session, as its stream reads: the next prompt
// (and the command echoed after it) follows the output on the same line.
const CMD_DIR = 'C:\\Users\\日本語\\tmp>';
function cmdScreen(tag, lines, exit) {
  const stream = `echo ${tag[0]}^${tag.slice(1)}^<\r\n${tag}<${CMD_DIR}the command\r\n${lines.join('\r\n')}` +
    `${CMD_DIR}echo ${tag[0]}^${tag.slice(1)}:%errorlevel%\r\n${tag}:${exit}${CMD_DIR}`;
  return stream.split('\r\n');
}

function cmdSession({ cp, main }) {
  const screens = {
    A73: cmdScreen('A73', [cp === null ? 'no number here' : `現在のコード ページ: ${cp}`], 0),
    E73: cmdScreen('E73', main.lines, main.exit),
  };
  return async (command, tag) => {
    if (!screens[tag]) throw new Error(`unexpected command: ${tag}`);
    return readCmdMarked(screens[tag], tag);
  };
}

const CMD_CASES = [
  ['cmd, CP65001, prints the text',
    { cp: 65001, main: { lines: [JP_TEXT], exit: 0 } }, 'PASS'],
  ['cmd, CP932, garbled (Issue #73: the server must never do this)',
    { cp: 932, main: { lines: [GARBLED], exit: 0 } }, 'FAIL'],
  ['cmd, CP932, prints the text (the code page must be 65001 all the same)',
    { cp: 932, main: { lines: [JP_TEXT], exit: 0 } }, 'FAIL'],
  ['cmd, CP65001, garbled',
    { cp: 65001, main: { lines: [GARBLED], exit: 0 } }, 'FAIL'],
  ['cmd, CP65001, `type` fails',
    { cp: 65001, main: { lines: [JP_TEXT], exit: 1 } }, 'FAIL'],
  ['cmd, CP65001, `type` prints nothing',
    { cp: 65001, main: { lines: [], exit: 0 } }, 'FAIL'],
  ['cmd, CP65001, two lines',
    { cp: 65001, main: { lines: [JP_TEXT, JP_TEXT], exit: 0 } }, 'FAIL'],
  ['cmd, the code page cannot be read',
    { cp: null, main: { lines: [JP_TEXT], exit: 0 } }, 'FAIL'],
];

// POSIX: no code page — the text is printed, or the check fails.
const POSIX_ECHO = `bt$ ${markerCommand('cmd /d /c type jp.txt', 'E73', undefined, true)}`;
const POSIX_CASES = [
  ['POSIX, prints the text', { lines: [JP_TEXT], exit: 0 }, 'PASS'],
  ['POSIX, garbled', { lines: [GARBLED], exit: 0 }, 'FAIL'],
  ['POSIX, `cat` fails', { lines: ['cat: jp.txt: No such file or directory'], exit: 1 }, 'FAIL'],
  ['POSIX, prints nothing', { lines: [], exit: 0 }, 'FAIL'],
];

// How the checks' commands read in bash.
const TRANSLATIONS = [
  ["echo ('bt'+'RT'+(40+2))", "echo 'bt''RT'$((40+2))"],
  ["echo ('tr'+'ip'+(2*11))", "echo 'tr''ip'$((2*11))"],
  ["echo ('[' + '日本語 テスト' + ']')", "echo '[''日本語 テスト'']'"],
  ["echo ('a+b'+'(c)')", "echo 'a+b''(c)'"],
  ["echo ('W='+[Console]::WindowWidth+';H='+[Console]::WindowHeight)",
    "echo 'W='\"$(stty size | cut -d' ' -f2)\"';H='\"$(stty size | cut -d' ' -f1)\""],
  ["echo ('U['+(Get-Content -Encoding utf8 jp.txt)+']')", "echo 'U['\"$(tr -d '\\r' < jp.txt)\"']'"],
  ["echo ('pid13='+$PID)", "echo 'pid13='$$"],
  ['cd $env:BT_CONF_DIR', 'cd "$BT_CONF_DIR"'],
  ['Get-Content -Encoding utf8 jp.txt', 'cat jp.txt'],
  ['echo hello', 'echo hello'],
  ['exit', 'exit'],
];
// Not known to the translator: refused, never typed into the wrong shell.
const UNTRANSLATABLE = ['dir', "echo ('a'+$x)", 'echo a; echo b', '[Console]::OutputEncoding=$e73'];

async function runSelftest(log = () => {}) {
  const failures = [];
  const outcome = async (body) => {
    try {
      await body();
      return 'PASS';
    } catch (_) {
      return 'FAIL';
    }
  };
  const judge = (what, got, want) => {
    log(`  ${got === want ? 'ok  ' : 'BAD '} ${what} -> ${got}`);
    if (got !== want) failures.push(`${what}: expected ${want}, got ${got}`);
  };
  for (const [what, spec, want] of CMD_CASES) {
    judge(what, await outcome(() => checkIssue73Cmd(cmdSession(spec), JP_TEXT)), want);
  }
  // cmd: a path the command printed itself is output; the prompt is not;
  // the page's rows (the prompt on a row of its own) read the same.
  const own = readCmdMarked(cmdScreen('P73', ['D:\\data\\file.txt', 'second'], 3), 'P73');
  if (own.printed !== 'D:\\data\\file.txt\nsecond' || own.exit !== 3) failures.push(`cmd: a printed path: ${JSON.stringify(own)}`);
  const rows = readCmdMarked([`${CMD_DIR}echo R^73^<`, 'R73<', `${CMD_DIR}type jp.txt`, JP_TEXT, `${CMD_DIR}echo R^73:%errorlevel%`, 'R73:0', CMD_DIR], 'R73');
  if (rows.printed !== JP_TEXT || rows.exit !== 0) failures.push(`cmd: the page's rows: ${JSON.stringify(rows)}`);
  if (readCmdMarked(cmdScreen('M73', ['x'], 0).slice(0, -1), 'M73') !== null) failures.push('cmd: a missing end marker was accepted');
  for (const [what, spec, want] of CASES) {
    judge(what, await outcome(() => checkIssue73(session(spec), JP_TEXT, false)), want);
  }
  for (const [what, main, want] of POSIX_CASES) {
    const exec = async (command, tag) => {
      if (tag !== 'E73') throw new Error(`unexpected command: ${tag}`);
      return readMarked([POSIX_ECHO, 'E73<', ...main.lines, `E73:${main.exit}`], tag);
    };
    judge(what, await outcome(() => checkIssue73(exec, JP_TEXT, true)), want);
  }
  for (const [command, want] of TRANSLATIONS) {
    const got = sh(command, true);
    if (got !== want) failures.push(`POSIX form of ${command}: expected ${want}, got ${got}`);
    if (sh(command, false) !== command) failures.push(`the Windows form of ${command} is not the command itself`);
  }
  for (const command of UNTRANSLATABLE) {
    let refused = false;
    try { sh(command, true); } catch (_) { refused = true; }
    if (!refused) failures.push(`a command with no POSIX form was translated: ${command}`);
  }
  // The POSIX marker line: the typed line holds no marker, in either part.
  const posixMarked = markerCommand('cmd /d /c type jp.txt', 'E73', undefined, true);
  if (posixMarked !== "echo 'E''73<'; cat jp.txt; echo 'E''73:'$?") failures.push(`POSIX marker command: ${posixMarked}`);
  if (/E73[<:]/.test(posixMarked)) failures.push('the POSIX marker command contains a marker');
  // Processes left behind by a server: only those younger than it. A
  // process whose long-gone parent had the number the server has now
  // (csrss.exe, winlogon.exe) is not the server's.
  const { ownChildren } = require('./features');
  const t = 1796540000000;
  const kept = ownChildren([`csrss.exe:5756@${t - 3600000}`, `winlogon.exe:6712@${t - 1001}`, `conhost.exe:10@${t - 900}`, `pwsh.exe:11@${t + 40}`, 'odd.exe:12'], t);
  if (kept.join() !== `conhost.exe:10@${t - 900},pwsh.exe:11@${t + 40},odd.exe:12`) failures.push(`children of a server: ${kept.join()}`);
  // The echoed command line is never taken for output or for a marker.
  const echoOnly = readMarked([ECHO('E73', 'x'), 'E73<', 'E73:0'], 'E73');
  if (echoOnly.printed !== undefined) failures.push(`echo taken for output: ${JSON.stringify(echoOnly)}`);
  if (readMarked([ECHO('E73', 'x'), 'E73<', 'out'], 'E73') !== null) failures.push('a missing end marker was accepted');
  // The typed command filled its row to the last column: the console goes
  // to the next row by itself and writes the marker after a bare carriage
  // return — no line feed between them. (As CI's Windows sent it, PR #236.)
  const wrapped = streamLines("> echo ('E'+'73<'); cmd /d /c type jp.txt; echo ('E'+'73:'+$LASTEXITCODE)                          \rE73<\r\n" + JP_TEXT + '\r\nE73:0\r\nPS C:\\tmp>');
  const afterWrap = readMarked(wrapped, 'E73');
  if (!afterWrap || afterWrap.printed !== JP_TEXT || afterWrap.exit !== 0) failures.push(`a marker written after a bare carriage return was not read: ${JSON.stringify(afterWrap)}`);
  if (streamLines('a\r\nb  \nc\r\r\n').join('|') !== 'a|b|c|') failures.push(`lines of a stream: ${streamLines('a\r\nb  \nc\r\r\n').join('|')}`);
  // The saved history of an open tab is what the index says a start reads
  // (start..end), not whatever its file holds by now: the file is appended
  // to before the index is rewritten (BT-003 FR-44), so a store read
  // between the two would otherwise hold output of the next save behind
  // the history of this one.
  const fs = require('fs');
  const os = require('os');
  const path = require('path');
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'bt-conf-selftest-'));
  try {
    fs.mkdirSync(path.join(dir, 'history'));
    const header = Buffer.alloc(16);
    header.write('BTHIST1\n', 'latin1');
    header.writeBigUInt64LE(100n, 8);
    const file = (name, text) => fs.writeFileSync(path.join(dir, 'history', name), Buffer.concat([header, Buffer.from(text)]));
    const tab = (id, history) => ({ id, name: id, history });
    file('open-a.log', '0123456789next-save');
    file('open-b.log', '01234567');
    file('past-c.log', '0123456789');
    fs.writeFileSync(path.join(dir, 'sessions.index.json'), JSON.stringify({
      version: 3,
      sessions: [
        tab('a', { file: 'open-a.log', from: 100, start: 104, end: 110 }),
        // (A file that ends before the index's end: what there is.)
        tab('b', { file: 'open-b.log', from: 100, start: 104, end: 110 }),
      ],
      // (A past session's file is written once, whole: no end is said.)
      past_sessions: [tab('c', { file: 'past-c.log', bytes: 10, start: 104 })],
    }));
    const read = readStore(dir);
    const got = read === null ? 'unreadable' : read.sessions.map((r) => r.bytes.toString()).concat(Buffer.from(read.store.past_sessions[0].scrollback, 'base64').toString()).join();
    if (got !== '456789,4567,456789') failures.push(`the saved histories of a split store: ${got}`);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
  return failures;
}

module.exports = { runSelftest };

if (require.main === module) {
  runSelftest(console.log).then((failures) => {
    for (const f of failures) console.error(`FAILED: ${f}`);
    console.log(failures.length ? `${failures.length} failure(s)`
      : `selftest ok (${CASES.length + CMD_CASES.length + POSIX_CASES.length} verdict cases, ${TRANSLATIONS.length + UNTRANSLATABLE.length} commands)`);
    process.exit(failures.length ? 1 : 0);
  });
}

// Checks of the harness's own judgement: what counts as the KNOWN failure
// of the reference server (Issue #73) and what stays a plain FAIL, and how
// a check's command reads in the POSIX shell. Both platforms' rules are
// checked on every platform. Runs without any server, at the start of
// every run.js and on its own:
//
//   node selftest.js
'use strict';

const { checkIssue73, markerCommand, readMarked, sh, KnownIssue, UnexpectedPass, JP_TEXT } = require('./lib');
const { checkIssue73Cmd, readCmdMarked } = require('./shells');

const GARBLED = '譌･譛ｬ隱・繝・せ繝・';
const ECHO = (tag, body) => `PS C:\\Users\\日本語\\tmp> ${markerCommand(body, tag, undefined, false)}`;

// A session described by what its screen shows for each command.
function session({ cp, main, control }) {
  const screens = {
    A73: [ECHO('A73', 'x'), 'A73<', `CP=${cp}`, 'A73:'],
    E73: [ECHO('E73', 'x'), 'E73<', ...main.lines, `E73:${main.exit}`],
    C73: control ? [ECHO('C73', 'x'), 'C73<', ...control.lines, `C73:${control.exit}`] : null,
  };
  return async (command, tag) => {
    if (!screens[tag]) throw new Error(`unexpected command: ${tag}`);
    return readMarked(screens[tag], tag);
  };
}

const CASES = [
  // [what, kind, session, expected outcome]
  ['Node, CP932, garbled, control prints the text', 'node',
    { cp: 932, main: { lines: [GARBLED], exit: 0 }, control: { lines: [JP_TEXT], exit: 0 } }, 'KNOWN'],
  ['Node, CP932, `type` fails with a (non-ASCII) error message', 'node',
    { cp: 932, main: { lines: ['指定されたファイルが見つかりません。'], exit: 1 } }, 'FAIL'],
  ['Node, CP932, `type` prints nothing (only the echo, in a non-ASCII directory)', 'node',
    { cp: 932, main: { lines: [], exit: 0 }, control: { lines: [JP_TEXT], exit: 0 } }, 'FAIL'],
  ['Node, CP932, garbled, but the control is garbled too', 'node',
    { cp: 932, main: { lines: [GARBLED], exit: 0 }, control: { lines: [GARBLED], exit: 0 } }, 'FAIL'],
  ['Node, CP932, garbled, but the control fails', 'node',
    { cp: 932, main: { lines: [GARBLED], exit: 0 }, control: { lines: [JP_TEXT], exit: 1 } }, 'FAIL'],
  ['Node, CP932, an ASCII line', 'node',
    { cp: 932, main: { lines: ['Access is denied.'], exit: 0 } }, 'FAIL'],
  ['Node, CP932, two lines', 'node',
    { cp: 932, main: { lines: [GARBLED, GARBLED], exit: 0 }, control: { lines: [JP_TEXT], exit: 0 } }, 'FAIL'],
  ['Node, CP932, prints the text', 'node',
    { cp: 932, main: { lines: [JP_TEXT], exit: 0 } }, 'UNEXPECTED PASS'],
  ['Node, CP65001, prints the text', 'node',
    { cp: 65001, main: { lines: [JP_TEXT], exit: 0 } }, 'PASS'],
  ['Node, CP65001, garbled', 'node',
    { cp: 65001, main: { lines: [GARBLED], exit: 0 }, control: { lines: [JP_TEXT], exit: 0 } }, 'FAIL'],
  ['Rust, CP65001, prints the text', 'rust',
    { cp: 65001, main: { lines: [JP_TEXT], exit: 0 } }, 'PASS'],
  ['Rust, CP932, garbled (the Rust server must never do this)', 'rust',
    { cp: 932, main: { lines: [GARBLED], exit: 0 }, control: { lines: [JP_TEXT], exit: 0 } }, 'FAIL'],
  ['Rust, CP65001, `type` fails', 'rust',
    { cp: 65001, main: { lines: [JP_TEXT], exit: 1 } }, 'FAIL'],
];

// The same for a cmd.exe session, as its stream reads: the next prompt
// (and the command echoed after it) follows the output on the same line.
const CMD_DIR = 'C:\\Users\\日本語\\tmp>';
function cmdScreen(tag, lines, exit) {
  const stream = `echo ${tag[0]}^${tag.slice(1)}^<\r\n${tag}<${CMD_DIR}the command\r\n${lines.join('\r\n')}` +
    `${CMD_DIR}echo ${tag[0]}^${tag.slice(1)}:%errorlevel%\r\n${tag}:${exit}${CMD_DIR}`;
  return stream.split('\r\n');
}

function cmdSession({ cp, main, control }) {
  const screens = {
    A73: cmdScreen('A73', [cp === null ? 'no number here' : `現在のコード ページ: ${cp}`], 0),
    E73: cmdScreen('E73', main.lines, main.exit),
    S73: cmdScreen('S73', [], 0),
    C73: control ? cmdScreen('C73', control.lines, control.exit) : null,
    R73: cmdScreen('R73', [], 0),
  };
  return async (command, tag) => {
    if (!screens[tag]) throw new Error(`unexpected command: ${tag}`);
    return readCmdMarked(screens[tag], tag);
  };
}

const CMD_CASES = [
  ['cmd, Node, CP932, garbled, control prints the text', 'node',
    { cp: 932, main: { lines: [GARBLED], exit: 0 }, control: { lines: [JP_TEXT], exit: 0 } }, 'KNOWN'],
  ['cmd, Node, CP932, `type` fails with a (non-ASCII) message', 'node',
    { cp: 932, main: { lines: ['指定されたファイルが見つかりません。'], exit: 1 } }, 'FAIL'],
  ['cmd, Node, CP932, `type` prints nothing', 'node',
    { cp: 932, main: { lines: [], exit: 0 }, control: { lines: [JP_TEXT], exit: 0 } }, 'FAIL'],
  ['cmd, Node, CP932, garbled, but the control is garbled too', 'node',
    { cp: 932, main: { lines: [GARBLED], exit: 0 }, control: { lines: [GARBLED], exit: 0 } }, 'FAIL'],
  ['cmd, Node, CP932, an ASCII line', 'node',
    { cp: 932, main: { lines: ['Access is denied.'], exit: 0 } }, 'FAIL'],
  ['cmd, Node, CP932, two lines', 'node',
    { cp: 932, main: { lines: [GARBLED, GARBLED], exit: 0 }, control: { lines: [JP_TEXT], exit: 0 } }, 'FAIL'],
  ['cmd, Node, CP932, prints the text', 'node',
    { cp: 932, main: { lines: [JP_TEXT], exit: 0 } }, 'UNEXPECTED PASS'],
  ['cmd, Node, CP65001, prints the text', 'node',
    { cp: 65001, main: { lines: [JP_TEXT], exit: 0 } }, 'PASS'],
  ['cmd, Node, the code page cannot be read', 'node',
    { cp: null, main: { lines: [GARBLED], exit: 0 }, control: { lines: [JP_TEXT], exit: 0 } }, 'FAIL'],
  ['cmd, Rust, CP65001, prints the text', 'rust',
    { cp: 65001, main: { lines: [JP_TEXT], exit: 0 } }, 'PASS'],
  ['cmd, Rust, CP932, garbled (the Rust server must never do this)', 'rust',
    { cp: 932, main: { lines: [GARBLED], exit: 0 }, control: { lines: [JP_TEXT], exit: 0 } }, 'FAIL'],
  ['cmd, Rust, CP932, prints the text (the code page must be 65001 all the same)', 'rust',
    { cp: 932, main: { lines: [JP_TEXT], exit: 0 } }, 'FAIL'],
  ['cmd, Rust, CP65001, `type` fails', 'rust',
    { cp: 65001, main: { lines: [JP_TEXT], exit: 1 } }, 'FAIL'],
];

// POSIX: no code page, so nothing is a known issue — on either server the
// text is printed, or the check fails.
const POSIX_ECHO = `bt$ ${markerCommand('cmd /d /c type jp.txt', 'E73', undefined, true)}`;
const POSIX_CASES = [
  ['POSIX Node, prints the text', 'node', { lines: [JP_TEXT], exit: 0 }, 'PASS'],
  ['POSIX Rust, prints the text', 'rust', { lines: [JP_TEXT], exit: 0 }, 'PASS'],
  ['POSIX Node, garbled (never a known issue there)', 'node', { lines: [GARBLED], exit: 0 }, 'FAIL'],
  ['POSIX Rust, garbled', 'rust', { lines: [GARBLED], exit: 0 }, 'FAIL'],
  ['POSIX Rust, `cat` fails', 'rust', { lines: ['cat: jp.txt: No such file or directory'], exit: 1 }, 'FAIL'],
  ['POSIX Rust, prints nothing', 'rust', { lines: [], exit: 0 }, 'FAIL'],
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
    } catch (e) {
      return e instanceof KnownIssue ? 'KNOWN' : e instanceof UnexpectedPass ? 'UNEXPECTED PASS' : 'FAIL';
    }
  };
  const judge = (what, got, want) => {
    log(`  ${got === want ? 'ok  ' : 'BAD '} ${what} -> ${got}`);
    if (got !== want) failures.push(`${what}: expected ${want}, got ${got}`);
  };
  for (const [what, kind, spec, want] of CMD_CASES) {
    judge(what, await outcome(() => checkIssue73Cmd(kind, cmdSession(spec), JP_TEXT)), want);
  }
  // cmd: a path the command printed itself is output; the prompt is not;
  // the page's rows (the prompt on a row of its own) read the same.
  const own = readCmdMarked(cmdScreen('P73', ['D:\\data\\file.txt', 'second'], 3), 'P73');
  if (own.printed !== 'D:\\data\\file.txt\nsecond' || own.exit !== 3) failures.push(`cmd: a printed path: ${JSON.stringify(own)}`);
  const rows = readCmdMarked([`${CMD_DIR}echo R^73^<`, 'R73<', `${CMD_DIR}type jp.txt`, JP_TEXT, `${CMD_DIR}echo R^73:%errorlevel%`, 'R73:0', CMD_DIR], 'R73');
  if (rows.printed !== JP_TEXT || rows.exit !== 0) failures.push(`cmd: the page's rows: ${JSON.stringify(rows)}`);
  if (readCmdMarked(cmdScreen('M73', ['x'], 0).slice(0, -1), 'M73') !== null) failures.push('cmd: a missing end marker was accepted');
  for (const [what, kind, spec, want] of CASES) {
    judge(what, await outcome(() => checkIssue73(kind, session(spec), JP_TEXT, false)), want);
  }
  for (const [what, kind, main, want] of POSIX_CASES) {
    const exec = async (command, tag) => {
      if (tag !== 'E73') throw new Error(`unexpected command: ${tag}`);
      return readMarked([POSIX_ECHO, 'E73<', ...main.lines, `E73:${main.exit}`], tag);
    };
    judge(what, await outcome(() => checkIssue73(kind, exec, JP_TEXT, true)), want);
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

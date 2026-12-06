// Checks of the harness's own judgement: what counts as the KNOWN failure
// of the reference server (Issue #73) and what stays a plain FAIL. Runs
// without any server, at the start of every run.js and on its own:
//
//   node selftest.js
'use strict';

const { checkIssue73, markerCommand, readMarked, KnownIssue, UnexpectedPass, JP_TEXT } = require('./lib');
const { checkIssue73Cmd, readCmdMarked } = require('./shells');

const GARBLED = '譌･譛ｬ隱・繝・せ繝・';
const ECHO = (tag, body) => `PS C:\\Users\\日本語\\tmp> ${markerCommand(body, tag)}`;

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

async function runSelftest(log = () => {}) {
  const failures = [];
  for (const [what, kind, spec, want] of CMD_CASES) {
    let got;
    try {
      await checkIssue73Cmd(kind, cmdSession(spec), JP_TEXT);
      got = 'PASS';
    } catch (e) {
      got = e instanceof KnownIssue ? 'KNOWN' : e instanceof UnexpectedPass ? 'UNEXPECTED PASS' : 'FAIL';
    }
    log(`  ${got === want ? 'ok  ' : 'BAD '} ${what} -> ${got}`);
    if (got !== want) failures.push(`${what}: expected ${want}, got ${got}`);
  }
  // cmd: a path the command printed itself is output; the prompt is not;
  // the page's rows (the prompt on a row of its own) read the same.
  const own = readCmdMarked(cmdScreen('P73', ['D:\\data\\file.txt', 'second'], 3), 'P73');
  if (own.printed !== 'D:\\data\\file.txt\nsecond' || own.exit !== 3) failures.push(`cmd: a printed path: ${JSON.stringify(own)}`);
  const rows = readCmdMarked([`${CMD_DIR}echo R^73^<`, 'R73<', `${CMD_DIR}type jp.txt`, JP_TEXT, `${CMD_DIR}echo R^73:%errorlevel%`, 'R73:0', CMD_DIR], 'R73');
  if (rows.printed !== JP_TEXT || rows.exit !== 0) failures.push(`cmd: the page's rows: ${JSON.stringify(rows)}`);
  if (readCmdMarked(cmdScreen('M73', ['x'], 0).slice(0, -1), 'M73') !== null) failures.push('cmd: a missing end marker was accepted');
  for (const [what, kind, spec, want] of CASES) {
    let got;
    try {
      await checkIssue73(kind, session(spec), JP_TEXT);
      got = 'PASS';
    } catch (e) {
      got = e instanceof KnownIssue ? 'KNOWN' : e instanceof UnexpectedPass ? 'UNEXPECTED PASS' : 'FAIL';
    }
    log(`  ${got === want ? 'ok  ' : 'BAD '} ${what} -> ${got}`);
    if (got !== want) failures.push(`${what}: expected ${want}, got ${got}`);
  }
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
    console.log(failures.length ? `${failures.length} failure(s)` : `selftest ok (${CASES.length + CMD_CASES.length} cases)`);
    process.exit(failures.length ? 1 : 0);
  });
}

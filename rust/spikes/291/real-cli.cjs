// #291: the runs with a real CLI (BT-008 FR-20), one short line for each step.
// What they are and what has to be seen first: ACCEPTANCE.md, "実 CLI".
//
//   node real-cli.cjs <folder> <claude|codex|stand-in> <step> [...]
//
//   check <model>  what the CLI is started with, and whether a tab has the
//           same settings. No model is asked.
//   login   (Codex) its own sign-in in the folder of this test. A person's.
//   look    opens the CLI as the runs do, for a person to look at /status,
//           /hooks, /mcp and /usage. Asks no model by itself.
//   run 1   one handover. It spends of the plan.
//   run 6   three handovers and three losses of the host. It spends of the
//           plan, and ends at the first that fails.
//   report  what is on record so far.
//   logout  (Codex) signs out in the folder of this test, and nowhere else.
//
// Each opens an ordinary terminal window (a CLI that is started from another
// CLI's session is refused) and tells here, in few lines, what came of it.
'use strict';
const { spawnSync } = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');

const WINDOWS = process.platform === 'win32';
const [where, cli, step, more] = process.argv.slice(2);
const usage = () => { console.error('node real-cli.cjs <folder> <claude|codex|stand-in> <check <model>|login|look|run <1|6>|report|logout>'); process.exit(2); };
if (!where || !['claude', 'codex', 'stand-in'].includes(cli)) usage();
const folder = path.resolve(where);
const out = path.join(folder, `out-${cli}`);
const work = path.join(folder, 'cli');
const home = path.join(folder, 'codex-home');
const rust = path.resolve(__dirname, '..', '..');
const busy = path.join(folder, 'busy');
const pause = (ms) => new Promise((done) => setTimeout(done, ms));
for (const dir of [out, work, ...(cli === 'codex' ? [home] : [])]) fs.mkdirSync(dir, { recursive: true });

/// The model is settled once for a folder, and not by default.
function chosen() {
  const file = path.join(out, 'model.txt');
  if (cli === 'stand-in') return 'none';
  if (!fs.existsSync(file)) throw new Error('先に check <モデル> を（使う量が決まります）');
  const name = fs.readFileSync(file, 'utf8');
  if (!/^[\w.[\]-]+$/.test(name)) throw new Error(`model: ${name}?`);
  return name;
}
const settings = (own) => ({
  CARGO_PROFILE_DEV_DEBUG: '0', CARGO_TARGET_DIR: path.join(folder, 't'),
  BT_ACCEPT_CLI: cli, BT_ACCEPT_MODEL: chosen(), BT_ACCEPT_DIR: work, BT_ACCEPT_OUT: out, ...own,
  ...(cli === 'codex' && { CODEX_HOME: home }),
  // (Only to try this script.)
  ...(cli === 'stand-in' && process.env.BT_ACCEPT_PAGE && { BT_ACCEPT_PAGE: process.env.BT_ACCEPT_PAGE }),
});

/// In a window of its own. `said`: what is printed goes to that file and not to
/// the window, where nobody is to type.
function open(name, dir, line, said, own = {}) {
  // (Both CLIs work in one folder: one window at a time.)
  if (fs.existsSync(busy)) throw new Error(`前の窓がまだ動いています（${fs.readFileSync(busy, 'utf8').trim()}）。閉じてしまったのなら、${path.basename(folder)} の busy を消してください`);
  const file = path.join(out, `${name}.${WINDOWS ? 'cmd' : 'command'}`);
  const done = path.join(out, `${name}-${Date.now()}.done`);
  const set = Object.entries(settings(own));
  if (WINDOWS) {
    for (const text of [folder, dir]) if (/[%!^&",;=]|[^\x20-\x7e]/.test(text)) throw new Error(`${text}: a plainer path`);
    fs.writeFileSync(file, ['@echo off', ...set.map(([key, value]) => `set "${key}=${value}"`), `cd /d "${dir}"`,
      said ? `echo ${name}: working. Please leave this window alone.` : '', said ? `call ${line} > "${said}" 2>&1` : `call ${line}`,
      `> "${done}" echo %errorlevel%`, `del "${busy}"`, said ? '' : 'pause', ''].join('\r\n'));
    fs.writeFileSync(busy, `${cli} ${name}`);
    // (It answers with 1 also when all is well.)
    spawnSync('explorer.exe', [file], { stdio: 'ignore' });
  } else {
    const quoted = (text) => `'${text.replaceAll("'", `'\\''`)}'`;
    fs.writeFileSync(file, ['#!/bin/sh', ...set.map(([key, value]) => `export ${key}=${quoted(value)}`), `cd ${quoted(dir)}`,
      said ? `echo '${name}: working. Please leave this window alone.'` : '', said ? `${line} > ${quoted(said)} 2>&1` : line,
      `echo $? > ${quoted(done)}`, `rm -f ${quoted(busy)}`, ''].join('\n'), { mode: 0o755 });
    fs.writeFileSync(busy, `${cli} ${name}`);
    // (Elsewhere, only to try this script.)
    if (process.platform === 'darwin') { if (spawnSync('open', [file]).status !== 0) { fs.rmSync(busy); throw new Error('窓を開けません'); } }
    else require('child_process').spawn(file, { detached: true, stdio: 'ignore' }).unref();
  }
  return done;
}
const test = (name) => `cargo test --locked --features supervisor-lab --test update_e2e ${name} -- --ignored --nocapture`;
// (The two kinds of `run` have pictures of their own. A line is whole once it
// has its end.)
const KINDS = { 1: { runs: '1', way: 'handover', all: 1 }, 6: { runs: '3', way: '', all: 6 } };
const outOf = (kind) => path.join(out, `run-${kind}`);
const records = (kind) => {
  const file = path.join(outOf(kind), 'results.jsonl');
  return fs.existsSync(file) ? fs.readFileSync(file, 'utf8').split('\n').slice(0, -1).filter(Boolean).map((line) => JSON.parse(line)) : [];
};
function told(one) {
  const wrong = Object.entries(one.checks ?? {}).filter(([, ok]) => ok !== true).map(([name]) => name);
  const times = [...new Set(Object.values(one.times_on_the_page ?? {}))].filter((n) => n !== 1);
  return `${one.passed && one.counts ? '合格  ' : one.passed ? '合格（数えない）' : '不合格'} ${one.way} ${one.n}  新しいコマンド ${one.of_these_its_own?.length ?? '?'}` +
    `${one.missing?.length || one.holes ? `  欠け ${one.missing?.length ?? 0}/${one.holes}` : ''}${times.length ? `  画面に 1 回でない番号あり` : ''}` +
    `${wrong.length ? `  違うか見ていない項目: ${wrong.join(', ')}` : ''}${one.broken_off !== undefined ? `  途中で止まった: ${String(one.broken_off).split('\n')[0].slice(0, 160)}` : ''}`;
}
function report() {
  const all = Object.keys(KINDS).flatMap(records);
  const about = all.findLast((one) => one.about)?.about;
  if (about) console.log(JSON.stringify(Object.fromEntries(Object.entries(about).filter(([name]) => name !== 'command'))).slice(0, 400));
  const ended = all.filter((one) => 'passed' in one);
  for (const one of ended) console.log(told(one));
  const good = ended.filter((one) => one.passed && one.counts).length;
  console.log(`${cli}: 合格 ${good}、終わった ${ended.length}、始めた ${all.filter((one) => one.begun_ms).length}`);
}
/// The last lines of what was printed, without where it is on this computer.
const last = (file, lines) => fs.readFileSync(file, 'utf8').split('\n').filter((line) => line.trim()).slice(-lines).map((line) => line.replaceAll(os.homedir(), '~').slice(0, 200)).join('\n');

/// What `check` has found, and only if it passed.
const APPROVED = path.join(out, 'checked.json');
function checked() {
  if (!fs.existsSync(APPROVED)) throw new Error('先に check を通してください');
  return read(APPROVED);
}
const read = (file) => JSON.parse(fs.readFileSync(file, 'utf8'));

async function finished(done, minutes, meanwhile = () => {}) {
  for (const end = Date.now() + minutes * 60000; !fs.existsSync(done);) {
    if (Date.now() > end) throw new Error(`${minutes} 分たっても終わりません。窓を見てください。`);
    await pause(1000);
    meanwhile();
  }
  await pause(200);
  return fs.readFileSync(done, 'utf8').trim() === '0';
}

const steps = {
  async check() {
    fs.rmSync(APPROVED, { force: true });
    if (more) fs.writeFileSync(path.join(out, 'model.txt'), more);
    const said = path.join(out, 'check.txt');
    const ended = await finished(open('check', rust, test('what_a_real_cli'), said), 40);
    const text = fs.readFileSync(said, 'utf8');
    const about = /BT291_CLI (\{.*\})/.exec(text)?.[1];
    const ok = ended && Boolean(about) && text.includes('a tab has the same settings');
    if (ok) fs.writeFileSync(APPROVED, about);
    console.log(ok ? `合格: タブの中の設定も試験と同じ（モデル ${chosen()}）` : `不合格:\n${last(said, 6)}`);
    if (about) console.log(`始める行: ${JSON.parse(about).command.replaceAll(os.homedir(), '~').slice(0, 160)}…`);
    process.exitCode = ok ? 0 : 1;
  },
  async login() {
    if (cli !== 'codex') throw new Error('Codex だけの手順です');
    open('login', work, 'codex login');
    console.log('窓とブラウザーが開きます。Akio さんが、ChatGPT のアカウントでサインインしてください（API キーは使わない）。');
  },
  async look() {
    const { command } = checked();
    // (It is written for the shell of a tab: PowerShell on Windows.)
    if (WINDOWS) open('look', work, `powershell.exe -NoLogo -NoProfile -EncodedCommand ${Buffer.from(command, 'utf16le').toString('base64')}`);
    else open('look', work, command);
    console.log('窓に CLI が開きます。フォルダーの信頼に答え、/status、/hooks、/mcp、/usage を見て、何も頼まずに閉じてください。');
  },
  async run() {
    const kind = KINDS[more];
    if (!kind) usage();
    checked();
    fs.mkdirSync(outOf(more), { recursive: true });
    const before = records(more).length;
    const said = path.join(out, `run-${more}.txt`);
    console.log(`${cli}、モデル ${chosen()} で ${kind.all} 回動かします。`);
    let shown = before;
    const tell = () => {
      const all = records(more);
      for (const one of all.slice(shown)) if ('passed' in one) console.log(told(one));
      shown = all.length;
    };
    const own = { BT_ACCEPT_OUT: outOf(more), BT_ACCEPT_RUNS: kind.runs, BT_ACCEPT_WAY: kind.way };
    const ended = await finished(open(`run-${more}`, rust, test('a_real_cli_goes'), said, own), 90, tell);
    tell();
    const good = records(more).slice(before).filter((one) => one.passed === true && (one.counts || cli === 'stand-in')).length;
    const ok = ended && good === kind.all;
    console.log(ok ? `全部合格（${good} 回）。次は写真を見る: ${path.basename(folder)}/out-${cli}/run-${more}` : `止まりました（合格 ${good}/${kind.all}）。やり直さずに知らせてください。\n${last(said, 6)}`);
    process.exitCode = ok ? 0 : 1;
  },
  async logout() {
    if (cli !== 'codex') throw new Error('Codex だけの手順です');
    open('logout', work, 'codex logout');
    console.log('試験専用の置き場からだけサインアウトします。終わったら、codex-home のフォルダーを消してください。');
  },
  async report() { report(); },
};
if (!Object.hasOwn(steps, step)) usage();
steps[step]().catch((e) => {
  console.error(`止まりました: ${e.message}`);
  process.exitCode = 1;
});

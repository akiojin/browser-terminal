// #291: the runs with a real CLI (BT-008 FR-20), one short line for each step.
// What they are and what has to be seen first: ACCEPTANCE.md, "実 CLI".
//
//   node real-cli.cjs <folder> <claude|codex|stand-in|stand-in-full> <step> [...]
//
//   check <model>  what the CLI is started with, and whether a tab has the
//           same settings. No model is asked.
//   login   (Codex) its own sign-in in the folder of this test. A person's.
//   look    opens the CLI as the runs do, for a person to look at /status,
//           /hooks, /mcp and /usage. Asks no model by itself.
//   run 1   the next one of the six that count. It spends of the plan.
//   run 6   those of the six that are left: three handovers and three losses of
//           the host. It spends of the plan, and ends at the first that fails.
//           None that has passed is run again. After one that was broken off:
//           `run <1|6> again`, and also where the CLI, the commit or the model
//           is another by now. After one that failed: none, in this folder.
//   stop    ends a run that is under way, and what a closed window left.
//           (Ctrl+C in `run` does the same.)
//   report  what is on record so far.
//   judge   judges those again, from the record, that failed only since the
//           answer to the new order was folded. Runs nothing.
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
const [where, cli, step, more, again] = process.argv.slice(2);
const STAND_IN = cli?.startsWith('stand-in');
const usage = () => { console.error('node real-cli.cjs <folder> <claude|codex|stand-in|stand-in-full> <check <model>|login|look|run <1|6> [again]|stop|report|judge|logout>'); process.exit(2); };
if (!where || !['claude', 'codex', 'stand-in', 'stand-in-full'].includes(cli)) usage();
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
  if (STAND_IN) return 'none';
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
  ...(STAND_IN && process.env.BT_ACCEPT_PAGE && { BT_ACCEPT_PAGE: process.env.BT_ACCEPT_PAGE }),
});

/// In a window of its own. `said`: what is printed goes to that file and not to
/// the window, where nobody is to type.
function open(name, dir, line, said, own = {}) {
  // (Both CLIs work in one folder: one window at a time.)
  if (fs.existsSync(busy)) throw new Error(`前の窓がまだ動いています（${fs.readFileSync(busy, 'utf8').trim()}）。run の窓なら stop で終わらせられます。ほかの窓なら、閉じてから ${path.basename(folder)} の busy を消してください`);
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
    if (process.platform === 'darwin') {
      // (Ctrl+C is for this script, and not for that.)
      if (spawnSync('open', [file], { detached: true }).status !== 0) {
        fs.mkdirSync(taken, { recursive: true });
        fs.writeFileSync(path.join(taken, 'halt'), 'halt');
        fs.rmSync(busy);
        throw new Error('窓を開けません');
      }
    } else require('child_process').spawn(file, { detached: true, stdio: 'ignore' }).unref();
  }
  return done;
}
const test = (name) => `cargo test --locked --features supervisor-lab --test update_e2e ${name} -- --ignored --nocapture`;
// The six that count (BT-008 FR-20), for each CLI and system.
const SIX = ['handover', 'lost'].flatMap((way) => [1, 2, 3].map((n) => ({ way, n })));
const taken = path.join(out, 'run');
/// What is on record, one for each run that began. (A line is whole once it has
/// its end; one that was cut off is told.)
function runs() {
  const file = path.join(taken, 'results.jsonl');
  const found = [];
  for (const line of fs.existsSync(file) ? fs.readFileSync(file, 'utf8').split('\n').slice(0, -1).filter(Boolean) : []) {
    let one;
    try { one = JSON.parse(line); } catch { continue; }
    if (one.begun_ms) found.push({ way: one.way, n: one.n, begun: one.begun_ms, about: one.about, result: null });
    else if (one.judged_again) {
      const run = found.find((run) => run.begun === one.judged_again);
      if (run?.result) run.result = { ...run.result, checks: { ...run.result.checks, ...one.checks }, passed: one.passed, judged_again: one.by };
    }
    else {
      const begun = found.findLast((run) => run.way === one.way && run.n === one.n && !run.result);
      if (begun) begun.result = one;
    }
  }
  return found;
}
/// Only runs of one product, one CLI and one way to start it (the model is in
/// that) add up. Two commits whose product is the same are one: what else
/// differs is this test.
const products = new Map();
function product(commit) {
  if (!products.has(commit)) {
    const said = spawnSync('git', ['-C', rust, 'rev-parse', ...['src', 'assets', 'rust/src', 'rust/launcher', 'rust/install', 'rust/build.rs', 'rust/Cargo.toml', 'rust/Cargo.lock', 'rust/rust-toolchain.toml', 'rust/.cargo',
      // (The program that is tested has these in it. The one that is given out has not.)
      ...fs.readdirSync(__dirname).filter((name) => name.endsWith('.rs')).map((name) => `rust/spikes/291/${name}`)].map((name) => `${commit}:${name}`)], { encoding: 'utf8' });
    products.set(commit, said.status === 0 ? said.stdout.trim().split('\n') : commit);
  }
  return products.get(commit);
}
const kind = (about) => JSON.stringify([product(about.commit), about.changed, about.os_build, about.cli_version, about.command]);
const good = (run) => run.result?.passed === true && (run.result.counts || STAND_IN);
function summed(all) {
  const passed = SIX.filter((one) => all.some((run) => run.way === one.way && run.n === one.n && good(run)));
  const missing = SIX.filter((one) => !passed.includes(one));
  return { passed, missing, failed: all.filter((run) => run.result && !good(run)), open: all.filter((run) => !run.result && missing.some((one) => one.way === run.way && one.n === run.n)) };
}
function told({ way, n, result: one }) {
  if (!one) return `途中    ${way} ${n}  始めたまま、終わりの記録がない`;
  const wrong = Object.entries(one.checks ?? {}).filter(([, ok]) => ok !== true).map(([name]) => name);
  const times = [...new Set(Object.values(one.times_on_the_page ?? {}))].filter((n) => n !== 1);
  return `${one.passed && one.counts ? '合格  ' : one.passed ? '合格（数えない）' : '不合格'}${one.judged_again ? '（判定し直し）' : ''} ${way} ${n}  新しいコマンド ${one.of_these_its_own?.length ?? '?'}` +
    `${one.missing?.length || one.holes ? `  欠け ${one.missing?.length ?? 0}/${one.holes}` : ''}${times.length ? `  画面に 1 回でない番号あり` : ''}${one.what_the_page_showed?.looks?.length ? '  新しく開いたページと違う行があった（写真を見る）' : ''}${one.what_the_page_showed?.opened?.includes('keys') ? '  畳んだ行がクリックでは開かず、キーで開いた' : ''}` +
    `${wrong.length ? `  違うか見ていない項目: ${wrong.join(', ')}` : ''}${one.broken_off !== undefined ? `  途中で止まった: ${String(one.broken_off).split('\n')[0].slice(0, 160)}` : ''}`;
}
const model = (about) => /--model '([^']*)'/.exec(about.command)?.[1] ?? 'なし';
function report() {
  const all = runs();
  for (const which of [...new Set(all.map((run) => kind(run.about)))]) {
    const these = all.filter((run) => kind(run.about) === which);
    const { about } = these[0];
    console.log(`${cli} ${about.cli_version ?? ''}  モデル ${model(about)}  コミット ${[...new Set(these.map((run) => String(run.about.commit).slice(0, 12)))].join('、')}${about.changed ? '（変更あり。数えない）' : ''}  ${about.os} ${about.os_build}`);
    for (const run of these) console.log(told(run));
    const { passed, missing } = summed(these);
    const counted = STAND_IN || about.changed ? '（数えない）' : '';
    console.log(`合格 ${passed.length}/6${counted}、始めた ${these.length}${missing.length ? `、残り: ${missing.map((one) => `${one.way} ${one.n}`).join('、')}` : ''}`);
  }
  if (!all.length) console.log(`${cli}: まだ動かしていません`);
}
/// The last lines of what was printed, without where it is on this computer.
const last = (file, lines) => fs.readFileSync(file, 'utf8').split('\n').filter((line) => line.trim()).slice(-lines).map((line) => line.replaceAll(os.homedir(), '~').slice(0, 200)).join('\n');

/// Why the test itself stopped, if it says so.
const why = (file) => {
  const said = /^(told to stop, before .*|.*: check again, nothing was asked)$/m.exec(fs.readFileSync(file, 'utf8'))?.[1];
  if (!said) return last(file, 6);
  return said.startsWith('told') ? '止めるように言われたので、次の回を始めていません。' : 'check のあとで、CLI の版などが変わっています。何も頼んでいません。check からやり直してください。';
};

/// What `check` has found, and only if it passed.
const APPROVED = path.join(out, 'checked.json');
function checked() {
  if (!fs.existsSync(APPROVED)) throw new Error('先に check を通してください');
  return read(APPROVED);
}
const read = (file) => JSON.parse(fs.readFileSync(file, 'utf8'));

/// Ends a run that is under way, or what is left of one, without a window.
function stop() {
  // (First this, by which none begins; then what has begun.)
  fs.mkdirSync(taken, { recursive: true });
  fs.writeFileSync(path.join(taken, 'halt'), 'halt');
  if (fs.existsSync(path.join(taken, 'running'))) fs.writeFileSync(path.join(work, 'stop'), 'stop');
  // (Not in the group of this script: a second Ctrl+C is not for that.)
  const ran = spawnSync('cargo', ['test', '--locked', '--features', 'supervisor-lab', '--test', 'update_e2e', 'what_a_run_left', '--', '--ignored', '--nocapture'],
    { cwd: rust, env: { ...process.env, ...settings({ BT_ACCEPT_OUT: taken }) }, encoding: 'utf8', windowsHide: true, detached: true });
  const said = /BT291_LEFT (ended|nothing)/.exec(`${ran.stdout}${ran.stderr}`)?.[1];
  if (ran.status !== 0 || !said) throw new Error(`終わらせられません。CLI が動いたままかもしれません。\n${`${ran.stderr}`.split('\n').filter(Boolean).slice(-4).join('\n')}`);
  const waits = fs.existsSync(busy) && fs.readFileSync(busy, 'utf8') === `${cli} run`;
  if (said === 'ended') {
    if (waits) fs.rmSync(busy, { force: true });
    console.log('終わらせました。CLI も、試験用の bt も残っていません。');
  } else console.log(waits ? `まだ何も頼んでいません。準備中の窓は、CLI を始めずに終わります（窓がもうなければ、${path.basename(folder)} の busy を消してください）。` : '動いている回はありません。');
}

/// Is the test there that has noted what it runs?
function lost() {
  try { process.kill(read(path.join(taken, 'running')).test.pid, 0); return false; } catch (e) { return e.code === 'ESRCH'; }
}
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
    if (!['1', '6'].includes(more) || (again && again !== 'again')) usage();
    const about = checked();
    if (!STAND_IN) {
      const git = (...args) => spawnSync('git', ['-C', rust, ...args], { encoding: 'utf8' }).stdout.trim();
      if (about.changed || git('status', '--porcelain')) throw new Error('この worktree には変更があります。数えられないので、始めません');
      if (git('rev-parse', 'HEAD') !== about.commit) throw new Error('check のあとでコミットが変わっています。check からやり直してください');
      if (model(about) !== chosen()) throw new Error('check のあとでモデルが変わっています。check からやり直してください');
    }
    const mine = () => runs().filter((run) => kind(run.about) === kind(about));
    const { missing, open: broken } = summed(mine());
    // (One that failed is one to look at, whatever has changed since.)
    const { failed } = summed(runs());
    const others = runs().length - mine().length;
    if (failed.length) throw new Error(`合格しなかった回があります（${failed.map((run) => `${run.way} ${run.n}`).join('、')}）。やり直さずに知らせてください`);
    if (!missing.length) return console.log('6 回とも合格しています。何も始めていません。');
    if (others && !mine().length && again !== 'again') throw new Error(`このフォルダーには、別の版かコミットかモデルで始めた回が ${others} 回あります。もう一度動かすと、6 回を初めから数えて、その分も使います。よければ run ${more} again`);
    if (broken.length && again !== 'again') throw new Error(`途中で止めた回があります（${broken.map((run) => `${run.way} ${run.n}`).join('、')}）。もう一度動かすと、その分も使います。よければ run ${more} again`);
    const these = missing.slice(0, +more);
    if (fs.existsSync(busy)) throw new Error(`前の窓がまだ動いています（${fs.readFileSync(busy, 'utf8').trim()}）。run の窓なら stop で終わらせられます`);
    if (lost()) stop();
    fs.mkdirSync(taken, { recursive: true });
    fs.rmSync(path.join(taken, 'halt'), { force: true });
    const said = path.join(out, 'run.txt');
    console.log(`${cli}、モデル ${chosen()} で ${these.length} 回動かします（${these.map((one) => `${one.way} ${one.n}`).join('、')}）。止めるときは Ctrl+C。`);
    const before = runs().length;
    let shown = before;
    const tell = () => { for (const all = runs(); all[shown]?.result; shown++) console.log(told(all[shown])); };
    let stopping = false;
    for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.on(signal, () => {
      if (stopping) return;
      stopping = true;
      console.log('止めています。');
      try { stop(); } catch (e) { console.error(e.message); }
      process.exit(1);
    });
    let gone = 0;
    const own = { BT_ACCEPT_OUT: taken, BT_ACCEPT_ABOUT: APPROVED, BT_ACCEPT_THESE: these.map((one) => `${one.way} ${one.n}`).join(',') };
    const ended = await finished(open('run', rust, test('a_real_cli_goes'), said, own), 90, () => {
      tell();
      gone = lost() ? gone + 1 : 0;
      if (gone > 5) { stop(); throw new Error('試験の窓が閉じられました'); }
    });
    tell();
    // (The test was ended from outside, so that it could not clear up.)
    if (!ended && fs.existsSync(path.join(taken, 'running'))) stop();
    // (Of the same commit, CLI and model as the check, or it is none of them.)
    const now = runs().slice(before).filter((run) => good(run) && kind(run.about) === kind(about)).length;
    const ok = ended && now === these.length;
    const left = summed(mine()).missing.length;
    console.log(ok ? `全部合格（今回 ${now} 回、合わせて ${6 - left}/6${STAND_IN ? '。代役なので数えない' : ''}）。次は写真を見る: ${path.basename(folder)}/out-${cli}/run` : `止まりました（今回の合格 ${now}/${these.length}）。やり直さずに知らせてください。\n${why(said)}`);
    process.exitCode = ok ? 0 : 1;
  },
  /// A run of Codex that failed only since its answer to the new order was
  /// folded: what the page showed afterwards is on record, and by that it is
  /// judged as the test does it now. Nothing is run, and what was said stays.
  async judge() {
    const { answered } = require(path.join(rust, 'conformance', 'real-cli-sees.js'));
    let any = false;
    for (const run of runs()) {
      const wrong = Object.entries(run.result?.checks ?? {}).filter(([, ok]) => ok !== true).map(([name]) => name);
      // (One that was already looked at this way failed.)
      if (run.result?.passed !== false || run.result.what_the_page_answered || wrong.join() !== 'answers_to_new_input' || run.result.what_the_page_showed?.how !== 'opened') continue;
      any = true;
      const { at } = read(path.join(taken, `${cli}-${run.way}-${run.n}`, 'lines.json'));
      // (Of the last order: what was typed is on the same screens.)
      const order = at[0].lines.map((line) => /Please run this command: node step\.cjs (n[0-9a-f]{10}x)/.exec(line)?.[1]).filter(Boolean).at(-1);
      const how = at.map(({ name, lines }) => [name, order ? answered(lines, [...order].reverse().join(''), order, true) : null]);
      const passed = how.every(([, one]) => one !== null);
      if (passed) fs.appendFileSync(path.join(taken, 'results.jsonl'), `${JSON.stringify({ judged_again: run.begun, way: run.way, n: run.n, passed, checks: { answers_to_new_input: true }, by: { order, how } })}\n`);
      console.log(`${run.way} ${run.n}: ${passed ? '合格' : '不合格のまま'}  ${how.map(([name, one]) => `${name} ${one ?? 'なし'}`).join('、')}`);
    }
    if (!any) console.log('判定し直せる回はありません');
  },
  async stop() { stop(); },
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

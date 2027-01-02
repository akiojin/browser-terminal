// #291: one sign-out for all that BT-008 FR-19 asks about it.
//
// Ten throwaway installs of a build for the tests (`supervisor-lab`, debug):
// three ways to be started, each serving, stopped, and with its host killed;
// and one held in the middle of an update, after the permit. One more belongs
// to the logon that counts, and has to go on.
//
//   node logout.cjs prepare <folder> <product>  the logon that counts
//   node logout.cjs arm <folder>                the test logon; then sign out
//   node logout.cjs start <folder>              the test logon, signed in again
//   node logout.cjs count <folder>              the logon that counts, meanwhile
//   node logout.cjs judge <folder>              the same again, without a sign-out
//   node logout.cjs disarm <folder>             the test logon, if it is broken off
//   node logout.cjs clean <folder>              the logon that counts, at the end
//   node logout.cjs sleep <folder>              one bt over a sleep; a folder of its own
//   node logout.cjs block <folder>              the test logon: a sign-out
//   node logout.cjs called-off <folder>         that is called off, and what came of
//                                               it (on a Mac `block` goes on
//                                               to that); a folder of its own
//
//   node logout.cjs quick <folder>              the test logon of a Mac: it signs out
//                                               and in again at once
//   node logout.cjs again <folder>              the logon that counts, meanwhile; a
//                                               folder of its own
//   node logout.cjs shared <folder> <codex> [CODEX_HOME]   two real Codex that share a
//                                               server; the home is that of the test
//
// The build has to know `quit@<pid>` in `BT_DEBUG_TRAY_PICKS`: `count` tries
// that first.
//
// `start --rehearse` signs nobody out: it takes only what it can start itself
// and lets the holders hear of an end that is none. It proves nothing but this
// script.
//
// Nothing of the usual bt is read or touched: every install has a folder, a
// config, a port, a token and a place for "start at login" of its own. What is
// registered for the test logon goes by names of its own and is taken back by
// `start`.
'use strict';
const { spawn, spawnSync } = require('child_process');
const crypto = require('crypto');
const fs = require('fs');
const http = require('http');
const os = require('os');
const path = require('path');

const WINDOWS = process.platform === 'win32';
const MAC = process.platform === 'darwin';
const OUT = MAC ? 'ログアウト' : 'サインアウト';
const ROUTES = ['login', 'explorer', 'console'];
const STATES = ['serving', 'stopped', 'killed'];
const UPDATING = 'login-updating';
const PREFIX = 'bt291-out-';
const LAB = { BT_DEBUG_KEEP_TERMINALS: '1', BT_DEBUG_WATCH_LOGIN: '1' };
// When it is looked who is left, in seconds after the logon has gone.
const LOOKS = [2, 5, 10, 20, 30, 45, 60];
const pause = (ms) => new Promise((done) => setTimeout(done, ms));
const read = (file) => JSON.parse(fs.readFileSync(file, 'utf8'));
const write = (file, value) => {
  fs.writeFileSync(`${file}.new`, JSON.stringify(value, null, 1));
  fs.renameSync(`${file}.new`, file);
};
function run(program, args, options = {}) {
  const said = spawnSync(program, args, { encoding: 'utf8', windowsHide: true, maxBuffer: 1 << 26, ...options });
  if (said.error || said.status !== 0) throw new Error(`${path.basename(program)}: ${said.error?.message ?? (said.stderr ?? '').trim()}`);
  return said.stdout;
}
const powershell = (text) => run('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', `$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.Encoding]::UTF8; ${text}`]);
const quoted = (text) => `'${text.replaceAll("'", "''")}'`;

// --- processes ---------------------------------------------------------------
// A number is given again: with the time of its creation it is one process.
function processes() {
  const all = new Map();
  if (WINDOWS) {
    const list = 'Get-CimInstance Win32_Process | ForEach-Object { "$($_.ProcessId) $($_.ParentProcessId) $(if ($_.CreationDate) { $_.CreationDate.ToUniversalTime().Ticks } else { 0 }) $($_.SessionId) $($_.Name)" }';
    for (const line of powershell(list).split(/\r?\n/)) {
      const found = /^(\d+) (\d+) (\d+) (\d*) (.*)$/.exec(line);
      // (`logon`: the session on Windows, the user elsewhere.)
      if (found) all.set(+found[1], { pid: +found[1], parent: +found[2], created: found[3], logon: found[4], name: found[5] });
    }
    if (!all.has(process.pid)) throw new Error('the list of processes is not whole');
    return all;
  }
  for (const line of run('ps', ['-axo', 'pid=,ppid=,uid=,stat=,lstart=,comm='], { env: { ...process.env, LC_ALL: 'C' } }).split('\n')) {
    const found = /^\s*(\d+)\s+(\d+)\s+(\d+)\s+(\S+)\s+(\w+\s+\w+\s+\d+\s+[\d:]+\s+\d+)\s+(.*)$/.exec(line);
    // (A zombie is one that is gone and was not asked after.)
    if (found && !found[4].startsWith('Z')) all.set(+found[1], { pid: +found[1], parent: +found[2], uid: +found[3], logon: found[3], created: found[5], name: path.basename(found[6]) });
  }
  return all;
}
const runs = (all, one) => all.get(one.pid)?.created === one.created;
// (Windows keeps the number of a parent that is gone, for another to get.)
const older = (parent, child) => (WINDOWS ? BigInt(parent.created || 0) <= BigInt(child.created || 0) : Date.parse(parent.created) <= Date.parse(child.created));
function withChildren(all, pids) {
  const found = new Set(pids.filter((pid) => all.has(pid)));
  for (let more = true; more;) {
    more = false;
    for (const one of all.values()) if (!found.has(one.pid) && found.has(one.parent) && older(all.get(one.parent), one)) { found.add(one.pid); more = true; }
  }
  return [...found].map((pid) => all.get(pid));
}

// --- the installs ------------------------------------------------------------
const place = (folder, name) => {
  const dir = path.join(folder, name);
  return { name, dir, install: path.join(dir, 'app'), data: path.join(dir, 'data'), config: path.join(dir, 'data', 'config.toml') };
};
const entry = (one, console) => path.join(one.install, WINDOWS ? (console ? 'bt.exe' : 'btw.exe') : 'bt');
const picks = (folder) => path.join(folder, 'picks.txt');
// (Where "start at login" is looked for and written: never the usual place.)
const apart = (folder) => ({
  BT_DEBUG_AUTOSTART_KEY: WINDOWS ? 'Software\\bt291-none' : path.join(folder, 'nobody', 'agents'),
  BT_DEBUG_NODE_TASK: 'bt291-none',
});
// (For all of them, since a login gives it to all: only one is ever updated.)
const settings = (folder) => {
  const { releases, key } = setup(folder);
  return { ...LAB, ...apart(folder), BT_DEBUG_TRAY_PICKS: picks(folder), BT_DEBUG_UPDATE_API: `http://127.0.0.1:${releases}`, BT_DEBUG_UPDATE_KEYS: raw(key).toString('hex'),
    BT_DEBUG_UPDATE_WAIT_AT: 'predecessor:after-permit,candidate:permit-taken', BT_DEBUG_UPDATE_GATE: gate(folder) };
};
const raw = (key) => crypto.createPublicKey(key).export({ type: 'spki', format: 'der' }).subarray(-32);
const gate = (folder) => path.join(folder, 'gate');
const setup = (folder) => read(path.join(folder, 'setup.json'));
// The install of the logon that counts: the test logon can't write there.
const beside = (folder) => `${folder}-counts`;
const armed = (folder) => path.join(folder, 'armed.json');
// Node, as both logons find it.
const node = (folder) => (WINDOWS ? path.join(folder, 'node.exe') : process.execPath);

function ask(one, method, route, body, seconds = 20) {
  return new Promise((done) => {
    const data = body && JSON.stringify(body);
    const asked = http.request({ host: '127.0.0.1', port: one.port, path: route, method, agent: false, timeout: seconds * 1000,
      headers: { Authorization: `Bearer ${one.token}`, ...(data && { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(data) }) } }, (reply) => {
      let text = '';
      reply.setEncoding('utf8').on('data', (part) => { text += part; }).on('end', () => {
        try { done({ status: reply.statusCode, body: JSON.parse(text) }); } catch { done({ status: reply.statusCode, body: null }); }
      }).on('error', () => done(null));
    });
    asked.on('error', () => done(null)).on('timeout', () => asked.destroy());
    asked.end(data);
  });
}
const host = async (one) => (await ask(one, 'GET', '/version'))?.body?.pid;
async function until(what, seconds, look) {
  for (const end = Date.now() + seconds * 1000; ;) {
    const seen = await look();
    if (seen) return seen;
    if (Date.now() > end) throw new Error(`not within ${seconds} s: ${what}`);
    await pause(250);
  }
}

// The tabs' own shell: one that keeps no history of what is typed for this.
const SHELL = `[[profiles]]\nname = "quiet"\n${WINDOWS
  ? 'program = "powershell.exe"\nargs = ["-NoLogo", "-NoProfile", "-NoExit", "-Command", "Set-PSReadLineOption -HistorySaveStyle SaveNothing"]'
  : MAC ? 'program = "/bin/zsh"\nargs = ["-f"]' : 'program = "/bin/sh"\nargs = []'}\n`;

function prepare(folder, product) {
  if (!product || !fs.statSync(product).isFile()) throw new Error('which product?');
  for (const dir of [folder, beside(folder)]) if (fs.existsSync(dir) && fs.readdirSync(dir).length) throw new Error(`${dir} is not empty`);
  // (A `Run` value has 260 characters.)
  if (folder.length > 40) throw new Error(`${folder}: a shorter one`);
  if (!WINDOWS && process.execPath.startsWith(os.homedir() + path.sep)) throw new Error(`${process.execPath} is nothing that the test logon can start`);
  fs.mkdirSync(folder, { recursive: true });
  if (WINDOWS) fs.copyFileSync(process.execPath, node(folder));
  const names = ROUTES.flatMap((route) => STATES.map((state) => `${route}-${state}`)).concat(UPDATING, 'counts');
  // Not in the range from which the system gives ports away.
  const first = 18411;
  const all = names.map((name, i) => {
    const one = { ...place(name === 'counts' ? beside(folder) : folder, name), port: first + i, token: crypto.randomBytes(24).toString('hex') };
    fs.mkdirSync(one.data, { recursive: true });
    // (The installer looks at the usual config: it gets one that is none.)
    const nobody = path.join(folder, 'nobody');
    fs.mkdirSync(nobody, { recursive: true });
    run(product, ['install', '--dir', one.install, '--no-autostart', '--no-start', '--yes'], {
      env: { ...process.env, ...apart(folder), APPDATA: nobody, LOCALAPPDATA: nobody, HOME: nobody, XDG_CONFIG_HOME: nobody } });
    fs.writeFileSync(one.config, `port = ${one.port}\ntoken = "${one.token}"\nbind = "127.0.0.1"\napi_enabled = true\npersist_sessions = true\n${name === 'counts' ? 'tray_enabled = false\n' : ''}${SHELL}`);
    return one;
  });
  const target = /[\w]+-(pc-windows-msvc|apple-darwin|unknown-linux-gnu)/.exec(run(product, ['--version']))?.[0];
  if (!target) throw new Error('what is this product built for?');
  fs.writeFileSync(picks(folder), '');
  fs.copyFileSync(__filename, path.join(folder, 'logout.cjs'));
  // Stands for a CLI at work, and one that waits: each with a child.
  fs.writeFileSync(path.join(folder, 'work.cjs'), `'use strict';
const { spawn } = require('child_process');
const fs = require('fs');
const child = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { stdio: 'ignore' });
fs.writeFileSync(process.argv[2] + '.new', JSON.stringify([process.pid, child.pid]));
fs.renameSync(process.argv[2] + '.new', process.argv[2]);
let n = 0;
if (process.argv[3] === 'prints') setInterval(() => console.log('line ' + ++n), 100);
process.stdin.resume();
`);
  if (WINDOWS) buildRefuser(folder);
  const double = path.join(folder, 'double-click');
  fs.mkdirSync(double);
  for (const one of all.filter((one) => one.name.startsWith('explorer-'))) {
    if (WINDOWS) {
      powershell(`$l=(New-Object -ComObject WScript.Shell).CreateShortcut(${quoted(path.join(double, `${one.name}.lnk`))}); $l.TargetPath=${quoted(entry(one))}; $l.Arguments=${quoted(`--config "${one.config}"`)}; $l.WorkingDirectory=${quoted(one.dir)}; $l.Save()`);
    } else {
      // (Not in the window: Terminal would ask before it closes it, and the
      // hang-up would end bt before the logout does. Nor with nohup, which on
      // a Mac takes a program out of its login.)
      fs.writeFileSync(path.join(double, `${one.name}.command`), `#!/bin/sh\nexec '${node(folder)}' '${path.join(folder, 'logout.cjs')}' open '${folder}' ${one.name}\n`, { mode: 0o755 });
    }
  }
  for (const [file, step] of [['1', 'arm'], ['2', 'start'], ['stop', 'disarm'], ['5', 'block'], ['6', 'called-off'], ['7', 'quick']]) {
    if (WINDOWS) fs.writeFileSync(path.join(folder, `${file}.cmd`), `@echo off\r\n"%~dp0node.exe" "%~dp0logout.cjs" ${step} "%~dp0."\r\npause\r\n`);
    else fs.writeFileSync(path.join(folder, `${file}.command`), `#!/bin/sh\ncd "$(dirname "$0")" && '${node(folder)}' logout.cjs ${step} .\n`, { mode: 0o755 });
  }
  // It lasts for as long as a person may need, and not for ever.
  fs.writeFileSync(gate(folder), '900');
  const key = crypto.generateKeyPairSync('ed25519').privateKey.export({ type: 'pkcs8', format: 'pem' });
  write(path.join(folder, 'setup.json'), { all, releases: first + names.length, key, target, product: crypto.createHash('sha256').update(fs.readFileSync(product)).digest('hex'), made_by: os.userInfo().username });
  console.log(`用意ができました: ${all.length} 個の使い捨ての bt（${folder}）。試験用のログオンが、このフォルダーに書けるようにしてください。`);
}

// --- what the test logon is told to start -------------------------------------
const RUN = 'HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run';
const ENVIRONMENT = 'HKCU\\Environment';
const value = (key, name) => spawnSync('reg.exe', ['query', key, '/v', name], { windowsHide: true }).status === 0;
const agent = (one) => path.join(os.homedir(), 'Library', 'LaunchAgents', `${PREFIX}${one.name}.plist`);
const byLogin = (all) => all.filter((one) => one.name.startsWith('login-'));

/// What is another one after a sign-out and a sign-in of the same user.
function login() {
  const now = processes();
  const mine = now.get(process.pid).logon;
  const first = [...now.values()].find((one) => one.name === (WINDOWS ? 'explorer.exe' : 'Dock') && one.logon === mine);
  return first && `${mine} ${first.created}`;
}

/// What starts one of them at every login of this user of a Mac.
function register(folder, one) {
  const text = (what) => `<string>${what.replaceAll('&', '&amp;').replaceAll('<', '&lt;')}</string>`;
  const set = Object.entries(settings(folder)).map(([name, what]) => `<key>${name}</key>${text(what)}`).join('');
  fs.writeFileSync(agent(one), `<?xml version="1.0" encoding="UTF-8"?>\n<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n<plist version="1.0"><dict><key>Label</key>${text(PREFIX + one.name)}<key>ProgramArguments</key><array>${text(entry(one))}${text('--config')}${text(one.config)}</array><key>EnvironmentVariables</key><dict>${set}</dict><key>RunAtLoad</key><true/></dict></plist>\n`);
}

function arm(folder) {
  const { all, made_by } = setup(folder);
  if (os.userInfo().username === made_by) throw new Error('この手順は、試験用のユーザーで行います。何も変えていません。');
  if (!WINDOWS && !MAC) throw new Error('only on Windows and macOS');
  if (WINDOWS) {
    const wanted = [...Object.keys(settings(folder)).map((name) => [ENVIRONMENT, name]), ...byLogin(all).map((one) => [RUN, PREFIX + one.name])];
    const there = wanted.filter(([key, name]) => value(key, name)).map(([, name]) => name);
    if (there.length) throw new Error(`もう登録があります: ${there.join(', ')}。何も変えていません。`);
    write(armed(folder), { by: os.userInfo().username, login: login() });
    // (Also tells the desktop, so that it is so without another sign-in.)
    for (const [name, text] of Object.entries(settings(folder))) powershell(`[Environment]::SetEnvironmentVariable(${quoted(name)}, ${quoted(text)}, 'User')`);
    for (const one of byLogin(all)) run('reg.exe', ['add', RUN, '/v', PREFIX + one.name, '/t', 'REG_SZ', '/d', `"${entry(one)}" --config "${one.config}"`]);
  } else {
    if (byLogin(all).some((one) => fs.existsSync(agent(one)))) throw new Error('もう登録があります。何も変えていません。');
    write(armed(folder), { by: os.userInfo().username, login: login() });
    fs.mkdirSync(path.dirname(agent(all[0])), { recursive: true });
    for (const one of byLogin(all)) register(folder, one);
  }
  console.log(`登録しました。いったん${OUT}して、同じ試験用のユーザーで入り直してください。`);
}

/// Only what `arm` has put there. First what a login starts; the variables stay
/// until the last bt has them from the desktop.
function disarmLogin(all) {
  if (WINDOWS) for (const one of byLogin(all)) { if (value(RUN, PREFIX + one.name)) run('reg.exe', ['delete', RUN, '/v', PREFIX + one.name, '/f']); }
  else for (const one of byLogin(all)) fs.rmSync(agent(one), { force: true });
}
function disarm(folder) {
  const { all, made_by } = setup(folder);
  if (os.userInfo().username === made_by) throw new Error('この手順は、試験用のユーザーで行います。');
  disarmLogin(all);
  if (WINDOWS) for (const [name, text] of Object.entries(settings(folder))) powershell(`if ([Environment]::GetEnvironmentVariable(${quoted(name)}, 'User') -ceq ${quoted(text)}) { [Environment]::SetEnvironmentVariable(${quoted(name)}, $null, 'User') }`);
  fs.rmSync(armed(folder), { force: true });
  console.log('登録を取り消しました。');
}

function begin(folder, one, console = true) {
  // A console of its own, as a person would open it. (Or none.)
  const env = { ...process.env, ...settings(folder) };
  for (const name of ['BROWSER_TERMINAL_SESSION', 'BT_LAUNCH_INSTALL', 'BT_LAUNCH_SLOT']) delete env[name];
  if (WINDOWS) run('cmd.exe', ['/d', '/s', '/c', `"start "${one.name}" /min "${entry(one, console)}" --config "${one.config}""`], { env, windowsVerbatimArguments: true, stdio: 'ignore' });
  else {
    const said = fs.openSync(path.join(one.dir, 'said.txt'), 'a');
    spawn(entry(one), ['--config', one.config], { env, detached: true, stdio: ['ignore', said, said] }).unref();
  }
}

/// Two tabs, one of which prints. Answers with every process of it.
async function fill(folder, one) {
  const files = [];
  for (const kind of ['prints', 'waits']) {
    const tab = (await ask(one, 'POST', '/api/sessions', { name: kind, profile: 'quiet' }))?.body;
    if (!tab?.id) throw new Error(`${one.name}: no tab`);
    const file = path.join(one.dir, `${kind}.json`);
    const line = `${WINDOWS ? '& ' : ''}'${node(folder)}' '${path.join(folder, 'work.cjs')}' '${file}' ${kind}`;
    await until(`${one.name}: the program of a tab`, 60, async () => {
      if (!fs.existsSync(file)) {
        await ask(one, 'POST', '/api/exec', { session: tab.id, expected_session: tab.id, expected_name: tab.user_name ?? tab.name ?? kind, command: line });
        for (let i = 0; i < 24 && !fs.existsSync(file); i++) await pause(250);
      }
      return fs.existsSync(file);
    });
    files.push(file);
  }
  const seats = path.join(one.data, 'pty-supervisor');
  const holders = fs.readdirSync(seats).map((seat) => path.join(seats, seat, 'startup')).filter((file) => fs.existsSync(file)).map((file) => read(file).process.pid);
  if (holders.length !== 2) throw new Error(`${one.name}: ${holders.length} terminals are kept, not 2`);
  return { host: await host(one), holders, programs: files.flatMap(read) };
}

/// The next version, which is this one with another number, for whoever asks.
function publish(folder, one) {
  const { releases, key, target } = setup(folder);
  const version = '99.0.0';
  const own = path.join(one.install, 'slots', 'a', `browser-terminal${WINDOWS ? '.exe' : ''}`);
  const binary = Buffer.concat([fs.readFileSync(own), Buffer.from(`\nBT-DEBUG-VERSION:${version}\n`)]);
  const named = `browser-terminal-${version}`;
  const exe = `${named}-${target}${WINDOWS ? '.exe' : ''}`;
  const manifest = Buffer.from(JSON.stringify({ schema: 1, product: 'browser-terminal', version, commit: '0'.repeat(40), store_format: 3, min_update_from: '0.5.0-rc.1', launcher_compat: 1,
    artifacts: [{ name: exe, os: WINDOWS ? 'windows' : MAC ? 'macos' : 'linux', arch: target.split('-')[0], target, size: binary.length, sha256: crypto.createHash('sha256').update(binary).digest('hex') }] }));
  const sig = crypto.sign(null, Buffer.concat([Buffer.from('browser-terminal-manifest-v1\n'), manifest]), key).toString('base64');
  const signature = Buffer.from(JSON.stringify({ schema: 1, signatures: [{ key_id: crypto.createHash('sha256').update(raw(key)).digest('hex').slice(0, 16), sig }] }));
  const files = { [exe]: binary, [`${named}.manifest.json`]: manifest, [`${named}.manifest.json.sig`]: signature };
  const release = Buffer.from(JSON.stringify({ tag_name: `v${version}`, name: version, draft: false, prerelease: false,
    assets: Object.entries(files).map(([name, body]) => ({ name, browser_download_url: `http://127.0.0.1:${releases}/dl/${name}`, size: body.length, id: 1 })) }));
  const server = http.createServer((asked, reply) => {
    const body = asked.url.endsWith('/releases/latest') ? release : files[path.posix.basename(asked.url)];
    reply.writeHead(body ? 200 : 404, { 'Content-Length': body?.length ?? 0, Connection: 'close' });
    reply.end(body);
  });
  return new Promise((done, failed) => server.on('error', failed).listen(releases, '127.0.0.1', () => done(server)));
}
/// It is told to update, and stays where the old one has let go and the next
/// one has not taken over. Answers with the number of the next one.
async function update(folder, one, old) {
  const server = await publish(folder, one);
  try {
    let answer = await ask(one, 'POST', '/update/apply', {}, 180);
    if (answer?.body?.state === 'confirm') answer = await ask(one, 'POST', '/update/apply', { version: answer.body.version, ticket: answer.body.ticket.token }, 180);
    if (answer?.status !== 202) throw new Error(`${one.name}: no update: ${JSON.stringify(answer)}`);
    const log = path.join(one.install, 'update', 'trial.log');
    const said = () => (fs.existsSync(log) ? fs.readFileSync(log, 'utf8') : '');
    return await until(`${one.name}: the middle of its update`, 120, () =>
      said().includes(`pid=${old} waiting at predecessor:after-permit`) && +(/ pid=(\d+) waiting at candidate:permit-taken/.exec(said())?.[1] ?? 0));
  } finally {
    server.close();
  }
}

function snapshot(all, one, found) {
  const shells = found.programs.map((pid) => all.get(pid)?.parent).filter((pid) => !found.programs.includes(pid));
  const role = (pid) => (pid === found.host ? 'host' : pid === found.next ? 'next' : found.holders.includes(pid) ? 'holder' : found.programs.includes(pid) ? 'program' : shells.includes(pid) ? 'shell' : 'other');
  // (The entry that a console waits for goes with its host. What started that
  // is the system's or a console's.)
  const above = all.get(all.get(found.host)?.parent);
  const entries = above && /^btw?(\.exe)?$/i.test(above.name) && older(above, all.get(found.host)) ? [above.pid] : [];
  return withChildren(all, [...entries, found.host, found.next, ...found.holders, ...shells, ...found.programs]).map((process) => ({ ...process, role: role(process.pid), of: one.name }));
}
// What has to be there until the sign-out. The rest (a console's own process,
// a prompt's helper) may come and go; if it is there, it has to go as well.
const strict = (one) => one.role !== 'other';

/// Two at once would make their tabs in the same installs. (It was opened twice
/// on a Mac.)
function once(folder) {
  try {
    fs.writeFileSync(path.join(folder, 'begun'), `${process.pid}`, { flag: 'wx' });
  } catch (e) {
    if (e.code !== 'EEXIST') throw e;
    throw new Error('もう始めています。先に開いた窓をそのまま使ってください（その窓が止まっているときは、新しく用意します）。ここでは何も始めていません。');
  }
}

async function start(folder, rehearse) {
  const { all, made_by } = setup(folder);
  const mine = os.userInfo().username === made_by;
  if (mine !== rehearse) throw new Error(mine ? 'この手順は、試験用のユーザーで行います。' : 'the rehearsal is for the logon that counts');
  const here = rehearse ? null : login();
  if (here && read(armed(folder)).login === here) throw new Error(`まだ${OUT}していません。いったん${OUT}して、同じ試験用のユーザーで入り直してから、もう一度開いてください。何も始めていません。`);
  const ready = path.join(folder, 'ready.json');
  if (fs.existsSync(ready) || all.some((one) => one.name !== 'counts' && fs.existsSync(path.join(one.dir, 'prints.json')))) throw new Error('一度使ったフォルダーです。新しく用意してください。');
  once(folder);
  let used = all.filter((one) => one.name !== 'counts');
  if (rehearse) used = used.filter((one) => one.name.startsWith('console-') || one.name === UPDATING);
  else {
    console.log('ログイン時に始まる 4 つを待っています。');
    try {
      await until('what the login starts', 120, async () => (await Promise.all(byLogin(all).map(host))).every(Boolean));
    } catch (e) {
      disarm(folder);
      throw e;
    }
    disarmLogin(all);
  }
  for (const one of used.filter((one) => rehearse || one.name.startsWith('console-'))) begin(folder, one);
  if (!rehearse) {
    const double = path.join(folder, 'double-click');
    spawnSync(WINDOWS ? 'explorer.exe' : 'open', [double], { stdio: 'ignore' });
    console.log('\n開いたフォルダーの 3 つを、1 つずつダブルクリックしてください。\n');
  }
  try {
    await until('every bt', 600, async () => (await Promise.all(used.map(host))).every(Boolean));
  } finally {
    if (!rehearse) disarm(folder);
  }
  console.log(`${used.length} つとも始まりました。用意しています。触らずにお待ちください。`);
  const found = [];
  for (const one of used) found.push([one, await fill(folder, one)]);
  let now = processes();
  const first = found.flatMap(([one, its]) => snapshot(now, one, its));
  for (const [one, its] of found) {
    if (one.name.endsWith('-stopped')) fs.appendFileSync(picks(folder), `stop@${its.host}\n`);
    if (one.name.endsWith('-killed')) process.kill(its.host, 'SIGKILL');
  }
  await until('those that are stopped or killed', 60, async () => {
    const answers = await Promise.all(used.map(host));
    return used.every((one, i) => Boolean(answers[i]) === one.name.endsWith('-serving') || one.name === UPDATING && Boolean(answers[i]));
  });
  // Last, because it can't wait for ever.
  const [updated, its] = found.find(([one]) => one.name === UPDATING);
  its.next = await update(folder, updated, its.host);
  await pause(3000);
  now = processes();
  const wrong = first.filter((one) => strict(one) && !runs(now, one) && !(one.role === 'host' && one.of.endsWith('-killed')));
  if (wrong.length) throw new Error(`ended too early: ${wrong.map((one) => `${one.of} ${one.role}`).join(', ')}`);
  // With what has come since.
  const targets = first.filter((one) => runs(now, one));
  const known = new Set(targets.map((one) => one.pid));
  for (const [one, its] of found) targets.push(...snapshot(now, one, one.name.endsWith('-killed') ? { ...its, host: null } : its).filter((more) => !known.has(more.pid)));
  // Until this one is gone, the logon is there. (On a Mac a program can stay
  // behind a logout, which is what this is about: there it is the Dock.)
  const witness = MAC && !rehearse ? [...now.values()].find((one) => one.name === 'Dock' && one.uid === process.getuid()) : now.get(process.pid);
  if (!witness?.logon) throw new Error('this logon cannot be told from another');
  write(ready, { witness, rehearse, targets });
  await until('the count', 120, () => fs.existsSync(path.join(folder, 'counting.json')));
  // Those of the logon that counts, from here.
  write(path.join(folder, 'pipes.json'), attempts(read(path.join(folder, 'counting.json')).pipes));
  if (rehearse) {
    // (As long as a person may take.)
    await pause(40000);
    for (const one of used) fs.writeFileSync(path.join(one.data, 'login-ends'), '');
    const serving = found.filter(([one]) => !one.name.endsWith('-killed')).map(([, its]) => `quit@${its.host}\n`);
    fs.appendFileSync(picks(folder), serving.join(''));
    return console.log('rehearsed');
  }
  if (MAC) return console.log('\n準備ができました。5 分以内にログアウトしてください。\n（「アプリが終了を妨げています」と出たら、何も押さずに教えてください。）');
  console.log('\n準備ができました。5 分以内にサインアウトしてください。\n（「アプリが終了を妨げています」と出たら、何も押さずに教えてください。）');
  setInterval(() => {}, 1000);
}

// --- the pipes of another logon (BT-008 FR-18, 6) -------------------------------
/// What an attempt to open each gives. It is closed at once, and nothing is
/// sent. ("EBUSY": it may, but somebody else is served there just now.)
const attempts = (names) => Object.fromEntries(names.map((name) => {
  try { fs.closeSync(fs.openSync(`\\\\.\\pipe\\${name}`, 'r+')); return [name, 'opened']; } catch (e) { return [name, e.code]; }
}));
const MAY = ['opened', 'EBUSY'];
const MAY_NOT = ['EPERM', 'EACCES'];
/// Those of an install that its own logon can open.
async function pipesOf(one) {
  if (!WINDOWS) return [];
  const births = notesOf(one, 'intent').map((intent) => intent.birth);
  const seats = births.map((birth) => `bt-seat-${birth}`);
  // (Its bt has it now and then.)
  for (const seat of seats) await until(`the pipe ${seat}`, 20, () => attempts([seat])[seat] === 'opened');
  const more = attempts(births.flatMap((birth) => ['output', 'typing'].map((what) => `bt-${what}-${birth}`)));
  return [...seats, ...Object.keys(more).filter((name) => MAY.includes(more[name]))];
}

/// What every holder of an install has written in `name`, if it has.
function notesOf(one, name) {
  const seats = path.join(one.data, 'pty-supervisor');
  return (fs.existsSync(seats) ? fs.readdirSync(seats) : []).map((seat) => {
    fs.readdirSync(path.join(seats, seat));
    return path.join(seats, seat, name);
  }).filter((file) => fs.existsSync(file)).map(read);
}

// --- the other logon ----------------------------------------------------------
async function count(folder) {
  const { all, product, made_by } = setup(folder);
  if (os.userInfo().username !== made_by) throw new Error('not the logon that prepared it');
  const own = all.find((one) => one.name === 'counts');
  if (await host(own)) throw new Error('its bt serves already: is another count at work?');
  // (Ctrl+C too ends what this has started.)
  let stopped = false;
  const stop = new Promise((_, no) => process.once('SIGINT', () => { stopped = true; no(new Error('Ctrl+C。やり直すときは clean と prepare から。')); }));
  try {
    await Promise.race([counted(folder, all, own, product), stop]);
  } finally {
    const pid = await host(own);
    if (pid) fs.appendFileSync(picks(folder), `quit@${pid}\n`);
    await until('the bt of this logon to end', 60, async () => !(await host(own)));
    if (stopped) setTimeout(() => process.exit(1), 100);
  }
}
/// What the two versions of the update have noted.
function lastLines(all) {
  try {
    return fs.readFileSync(path.join(all.find((one) => one.name === UPDATING).install, 'update', 'trial.log'), 'utf8').split('\n').slice(-20);
  } catch (e) { return [e.message]; }
}
async function counted(folder, all, own, product) {
  for (const file of ['counting.json', 'result.json']) fs.rmSync(path.join(folder, file), { force: true });
  // Does this build end on a line that is for it alone?
  begin(folder, own);
  const tried = await until('the bt of this logon', 60, () => host(own));
  fs.appendFileSync(picks(folder), `quit@${tried}\n`);
  await until('quit@<pid>, which this build has to know', 30, () => !processes().has(tried));
  begin(folder, own);
  await until('the bt of this logon', 60, () => host(own));
  const kept = await fill(folder, own);
  const stays = snapshot(processes(), own, kept);
  console.log('数える側の用意ができました。試験用のログオンの準備を待っています（最長 60 分）。');
  const { witness, targets: told, rehearse } = await until('the test logon', 3600, () => {
    try { return read(path.join(folder, 'ready.json')); } catch { return null; }
  });
  const there = processes();
  const unseen = told.filter((one) => strict(one) && !runs(there, one));
  // Who can't be seen from here can't be missed either.
  if (unseen.length && !rehearse) throw new Error(`cannot be seen from this logon, or has gone: ${unseen.map((one) => `${one.of} ${one.role}`).join(', ')}`);
  const targets = told.filter((one) => runs(there, one));
  if (!rehearse && !runs(there, witness)) throw new Error('the test logon cannot be seen');
  // What the holders write down has to be readable from here, or it is lost
  // with the only sign-out.
  if (!rehearse) for (const of of new Set(told.map((one) => one.of))) notesOf(all.find((one) => one.name === of), 'startup');
  const pipes = await pipesOf(own);
  if (WINDOWS && !pipes.length) throw new Error('no pipe of this logon can be opened, so nothing would show that another may not');
  write(path.join(folder, 'counting.json'), { pid: process.pid, pipes });
  // (One list that fails is no end: a system on its way out gives some.)
  const names = [...new Set(targets.map((one) => one.of))];
  const whole = new Map(names.map((of) => [of, Date.now()]));
  let failed = 0;
  await until('the sign-out', 3600, () => {
    let now;
    try {
      now = processes();
      failed = 0;
    } catch (e) {
      if (++failed > 60) throw e;
      return false;
    }
    if (!runs(now, witness)) return true;
    for (const of of names) if (targets.every((one) => one.of !== of || !strict(one) || runs(now, one))) whole.set(of, Date.now());
    return false;
  });
  const from = Date.now();
  const looks = [];
  const back = new Set();
  // Also one that is not known, came later or serves nobody. (An everyday bt
  // of another logon may start one too.)
  const known = new Set([...[...there.values()].filter((one) => rehearse || one.logon !== witness.logon), ...told].map((one) => `${one.pid} ${one.created}`));
  const strangers = new Map();
  for (const second of LOOKS) {
    await pause(Math.max(0, from + second * 1000 - Date.now()));
    try {
      const now = processes();
      for (const one of now.values()) if (/^(browser-terminal|btw?)(\.exe)?$/i.test(one.name) && !known.has(`${one.pid} ${one.created}`)) strangers.set(one.pid, one);
      looks.push({ second, left: targets.filter((one) => runs(now, one)).map(({ pid, role, of, name }) => ({ pid, role, of, name })), strangers: [...strangers.values()].filter((one) => runs(now, one)) });
    } catch (e) {
      // (Not seen is not gone.)
      looks.push({ second, left: targets.map(({ pid, role, of, name }) => ({ pid, role, of, name })), not_seen: e.message });
    }
    // (Not one that is known and still on its way out.)
    for (const one of all) if (one !== own && !looks.at(-1).left.some((left) => left.of === one.name) && await host(one)) back.add(one.name);
    write(path.join(folder, 'looks.json'), { witness, targets, looks, strangers: [...strangers.values()] });
  }
  let goesOn = null;
  for (let i = 0; goesOn === null && i < 5; i++) {
    try {
      const now = processes();
      goesOn = stays.every((one) => !strict(one) || runs(now, one)) && Boolean(await host(own));
    } catch { await pause(2000); }
  }
  let elsewhere = {};
  try { elsewhere = read(path.join(folder, 'pipes.json')); } catch {}
  const after = attempts(pipes);
  const refused = !WINDOWS ? null : pipes.every((name) => (rehearse ? MAY : MAY_NOT).includes(elsewhere[name]) && MAY.includes(after[name]));
  const seen = names.map((of) => ({ of, processes: targets.filter((one) => one.of === of).length,
    // Gone long before the logon was: somebody closed it, and not the sign-out.
    ended_before_the_sign_out: !rehearse && from - whole.get(of) > 20000, whole_until: Math.round((whole.get(of) - from) / 100) / 10, came_back: back.has(of) }));
  const rows = judged(all, seen, targets, looks);
  // Of the logon that has gone nothing may be there at the last look.
  const stray = rehearse ? [] : (looks.at(-1).strangers ?? []).filter((one) => one.logon === witness.logon);
  const passed = !stray.length && refused !== false && rows.length === (rehearse ? 4 : 10) && rows.every((row) => row.passed) && goesOn === true;
  const result = { rehearse, passed, the_other_logon_goes_on: goesOn, pipes_refused: rehearse ? null : refused, pipes: { from_there: elsewhere, after }, product, system: `${process.platform} ${os.release()}`, at: new Date().toISOString(), rows, looks, strangers: [...strangers.values()], update: lastLines(all) };
  write(path.join(folder, 'result.json'), result);
  tell(rows);
  if (strangers.size) console.log(`あとから始まった bt のプロセス: ${[...strangers.values()].map((one) => `${one.name} ${one.pid}（親 ${one.parent}）`).join(', ')}${stray.length ? '。サインアウトしたログオンに残っている物がある: 不合格' : '（最後まで残った物は、サインアウトしたログオンにはない）'}`);
  if (WINDOWS) console.log(`別のログオンからの接続: ${rehearse ? (refused ? '（予行。同じログオンからは開ける）' : '予行なのに開けない') : refused ? '断られた' : '断られていない、または確かめられない'}`);
  console.log(`別のログオンの席: ${goesOn ? '続いている' : '続いていない'}\n全体: ${rehearse ? '（予行）' : ''}${passed ? '合格' : '不合格'}`);
  process.exitCode = passed ? 0 : 1;
}

/// What it comes to, install by install.
function judged(all, seen, targets, looks) {
  const rows = seen.map((row) => {
    const one = all.find((one) => one.name === row.of);
    // (Where the host had time to end everything, the folder has gone.)
    let notes;
    try { notes = notesOf(one, 'login-end'); } catch (e) { notes = [{ unreadable: e.message }]; }
    const none = looks.find((look, i) => looks.slice(i).every((later) => !later.left.some((one) => one.of === row.of)));
    // The holders were seen without any bt, and have written down that they
    // heard of the end and ended everything themselves.
    const roles = targets.filter((one) => one.of === row.of).map((one) => one.role);
    const alone = !roles.includes('host') && !roles.includes('next') || looks.some((look) => {
      const left = look.left.filter((one) => one.of === row.of).map((one) => one.role);
      return !look.not_seen && left.filter((role) => role === 'holder').length === 2 && !left.includes('host') && !left.includes('next');
    });
    const reaped = notes.length === 2 && notes.every((note) => note.ended?.reaped === true);
    // Both tabs are open ones for the next bt: nobody has closed them.
    let tabs;
    try { tabs = read(path.join(one.data, 'sessions.index.json')).sessions.filter((tab) => tab.alive).map((tab) => tab.name).sort(); } catch (e) { tabs = [e.message]; }
    // The seats whose holders have written nothing of an end.
    const area = path.join(one.data, 'pty-supervisor');
    let silent = 0;
    try { silent = fs.readdirSync(area).filter((seat) => /^[0-9a-f]{8}$/.test(seat) && !fs.existsSync(path.join(area, seat, 'login-end'))).length; } catch {}
    return { ...row, nothing_left_after: none?.second ?? null, notes, silent, by_the_holders_alone: alone && reaped, tabs };
  });
  // Until when holders that end by themselves were seen, in this same logout.
  const until = Math.max(-1, ...rows.filter((row) => row.by_the_holders_alone).flatMap((row) =>
    looks.filter((look) => !look.not_seen && look.left.filter((one) => one.of === row.of && one.role === 'holder').length === 2).map((look) => look.second)));
  return rows.map((row) => {
    // Without a bt it has to be seen that the holders do it. A Mac can be
    // faster: it kills them before they hear of the end, and nobody writes
    // anything down. Then others still have to be there, whose holders have
    // not heard of it either and do it later. (Whoever goes only when those go
    // may have heard, and failed. And whoever went seconds before the logon
    // was not ended by its end.)
    row.the_system_was_first = MAC && row.of.endsWith('-killed') && !row.notes.length && row.silent === 2 && !(row.whole_until < -5) && row.nothing_left_after !== null && row.nothing_left_after <= until;
    const heard = !row.of.endsWith('-killed') || (row.notes.length === 2 && row.notes.every((note) => note.ended)) || row.the_system_was_first;
    return { ...row, passed: row.nothing_left_after !== null && !row.ended_before_the_sign_out && !row.came_back && row.tabs.join() === 'prints,waits' && heard };
  });
}

/// A sign-out that was counted is judged again, from what was seen then and
/// what is still in the folder. Nothing of that is changed.
function judge(folder) {
  const { all } = setup(folder);
  const result = read(path.join(folder, 'result.json'));
  const { targets, looks, witness } = read(path.join(folder, 'looks.json'));
  const rows = judged(all, result.rows.map(({ of, processes, ended_before_the_sign_out, whole_until, came_back }) => ({ of, processes, ended_before_the_sign_out, whole_until, came_back })), targets, looks);
  tell(rows);
  const stray = result.rehearse ? [] : (looks.at(-1).strangers ?? []).filter((one) => one.logon === witness.logon);
  const passed = !stray.length && result.pipes_refused !== false && result.the_other_logon_goes_on === true && rows.length === (result.rehearse ? 4 : 10) && rows.every((row) => row.passed);
  console.log(`全体: ${result.rehearse ? '（予行）' : ''}${passed ? '合格' : '不合格'}（${result.at} の結果の、判定のやり直し）`);
  process.exitCode = passed ? 0 : 1;
}
function tell(rows) {
  for (const row of rows) console.log(`${row.passed ? '合格  ' : '不合格'} ${row.of.padEnd(18)} プロセス ${String(row.processes).padStart(2)}  ${row.nothing_left_after === null ? '60 秒たっても残っている' : `${row.nothing_left_after} 秒までに残り 0`}${row.by_the_holders_alone ? '  保持側だけで片付けた' : ''}${row.the_system_was_first ? '  macOS が先に終わらせた' : ''}${row.tabs.join() === 'prints,waits' ? '' : `  タブが残っていない（${row.tabs}）`}${row.ended_before_the_sign_out ? '  サインアウトの前に終わっていた' : ''}${row.came_back ? '  bt が戻った' : ''}`);
}

/// The machine sleeps once and wakes, and everything goes on.
async function sleep(folder) {
  const { all, made_by } = setup(folder);
  if (os.userInfo().username !== made_by) throw new Error('not the logon that prepared it');
  const own = all.find((one) => one.name === 'counts');
  if (await host(own) || fs.existsSync(path.join(own.dir, 'prints.json'))) throw new Error('一度使ったフォルダーです。新しく用意してください。');
  let stopped = false;
  process.once('SIGINT', () => { stopped = true; });
  try {
    begin(folder, own);
    await until('the bt of this logon', 60, () => host(own));
    const kept = await fill(folder, own);
    const stays = snapshot(processes(), own, kept);
    console.log('準備ができました。PC をスリープして、1 分以上たってから復帰してください（最長 30 分待ちます）。');
    let slept = 0;
    for (let last = Date.now(), end = last + 1800e3; !slept; last = Date.now()) {
      await pause(1000);
      if (stopped) throw new Error('Ctrl+C');
      if (Date.now() - last > 20000) slept = Math.round((Date.now() - last) / 1000);
      else if (Date.now() > end) throw new Error('スリープが見えませんでした');
    }
    console.log(`復帰しました（止まっていたのは約 ${slept} 秒）。1 分見ています。`);
    await pause(60000);
    const now = processes();
    const gone = stays.filter((one) => strict(one) && !runs(now, one)).map((one) => one.role);
    // (What a program prints now has to come through as well.)
    const printed = async () => {
      const tab = (await ask(own, 'GET', '/sessions'))?.body?.find((tab) => tab.name === 'prints');
      const text = tab && (await ask(own, 'GET', `/api/transcript?session=${tab.id}&since=0`))?.body?.text;
      return +(text?.match(/line \d+/g)?.at(-1).slice(5) ?? 0);
    };
    const before = await printed();
    await pause(3000);
    if (!(await printed() > before)) gone.push('新しい出力');
    const passed = !gone.length;
    console.log(`スリープと復帰: ${passed ? '合格（bt もタブの中も続いている）' : `不合格（消えた物: ${gone.join(', ')}）`}`);
    process.exitCode = passed ? 0 : 1;
  } finally {
    const pid = await host(own);
    if (pid) fs.appendFileSync(picks(folder), `quit@${pid}\n`);
    await until('the bt of this logon to end', 60, async () => !(await host(own)));
  }
}

// --- a sign-out that is called off (BT-005 FR-22) -------------------------------
// Windows asks and ends one program after the other, so that some may have gone
// before one says no: also a bt, or what runs in a tab. Holders are asked last.
const NAMES = ['before', 'after'];
const askedFile = (folder, name) => path.join(folder, `${name}.asked`);
//
// On a Mac it is the terminal that asks, about what still runs in its window:
// this script, waiting for a key. Only the person knows what it asked.
const testLogon = (made_by, rehearse) => {
  if (!WINDOWS && !MAC) throw new Error('only on Windows and macOS');
  if ((os.userInfo().username === made_by) !== rehearse) throw new Error(rehearse ? 'the rehearsal is for the logon that prepared it' : 'この手順は、試験用のユーザーで行います。');
};
/// A window that says no, and notes that it was asked. (A program of its own:
/// a console would be taken from it, or it from us, and one that is not seen
/// may not say no.) Pressed, its button opens the second half: only a person
/// knows that the sign-out has been called off.
const REFUSES = `
using System; using System.Diagnostics; using System.Drawing; using System.IO; using System.Windows.Forms;
class Refuses : Form {
  readonly string asked;
  Refuses(string asked, string next, int top) {
    this.asked = asked;
    Text = "bt291 stop"; ClientSize = new Size(420, 90); ControlBox = false; ShowInTaskbar = true;
    StartPosition = FormStartPosition.Manual; Location = new Point(60, top); TopMost = true;
    var says = new Label { Dock = DockStyle.Top, Height = 30, TextAlign = ContentAlignment.MiddleCenter,
      Text = next == "" ? "\u8a66\u9a13\u7528\u306e\u7a93 1" : "\u8a66\u9a13\u7528\u306e\u7a93 2" };
    if (next != "") {
      var button = new Button { Dock = DockStyle.Fill, Text = "\u30ad\u30e3\u30f3\u30bb\u30eb\u3057\u305f\u3042\u3068\u306b\u3001\u3053\u3053\u3092\u62bc\u3059" };
      button.Click += delegate { button.Enabled = false; Process.Start(new ProcessStartInfo(next) { UseShellExecute = true }); };
      Controls.Add(button);
    }
    Controls.Add(says);
  }
  protected override void WndProc(ref Message m) {
    if (m.Msg == 0x11) { try { File.WriteAllText(asked, "asked"); } catch (IOException) { } m.Result = IntPtr.Zero; return; }
    if (m.Msg == 0x10) return;
    base.WndProc(ref m);
  }
  [STAThread] static void Main(string[] a) { Application.Run(new Refuses(a[0], a[1], int.Parse(a[2]))); }
}`;
const refuser = (folder) => path.join(folder, 'refuses.exe');
function buildRefuser(folder) {
  const source = path.join(folder, 'refuses.cs');
  fs.writeFileSync(source, REFUSES);
  // (Windows PowerShell has the compiler; it is part of Windows.)
  powershell(`Add-Type -TypeDefinition ([IO.File]::ReadAllText(${quoted(source)})) -ReferencedAssemblies System.Windows.Forms,System.Drawing -OutputType WindowsApplication -OutputAssembly ${quoted(refuser(folder))}`);
}
function blocker(folder, name) {
  const next = name === NAMES.at(-1) ? path.join(folder, '6.cmd') : '';
  const child = spawn(refuser(folder), [askedFile(folder, name), next, String(60 + 160 * NAMES.indexOf(name))], { detached: true, stdio: 'ignore' });
  child.unref();
  return child.pid;
}
const calledOff = (folder) => path.join(folder, 'called-off.json');
async function block(folder, rehearse) {
  const { all, made_by } = setup(folder);
  testLogon(made_by, rehearse);
  const one = all.find((one) => one.name === 'explorer-serving');
  if (fs.existsSync(calledOff(folder)) || fs.existsSync(path.join(one.dir, 'prints.json'))) throw new Error('一度使ったフォルダーです。新しく用意してください。');
  once(folder);
  // One that is there before bt is, and one that comes after it.
  const blockers = WINDOWS ? [blocker(folder, NAMES[0])] : [];
  try { await blocks(folder, one, blockers, rehearse); } catch (e) {
    // (They would refuse every sign-out from now on.)
    for (const pid of blockers) try { process.kill(pid); } catch {}
    throw e;
  }
}
async function blocks(folder, one, blockers, rehearse) {
  await pause(3000);
  begin(folder, one, false);
  await until('bt', 60, () => host(one));
  const kept = await fill(folder, one);
  const its = snapshot(processes(), one, kept);
  if (!WINDOWS) {
    write(calledOff(folder), { its, windows: [] });
    if (!rehearse) {
      console.log('\n準備ができました。このウインドウを開いたまま、ログアウトを選んでください。\n「実行中のプロセスを終了しますか？」と出たら「キャンセル」を押し、ここに戻って return キーを押してください。');
      // (Not a key that was pressed before this was to be read.)
      const from = Date.now();
      await new Promise((done) => process.stdin.on('data', () => { if (Date.now() - from > 3000) done(); }));
      process.stdin.pause();
    }
    fs.writeFileSync(askedFile(folder, NAMES[0]), 'the person says so');
    return after(folder);
  }
  blockers.push(blocker(folder, NAMES[1]));
  await pause(4000);
  const now = processes();
  const windows = blockers.map((pid) => now.get(pid)).filter(Boolean);
  if (windows.length !== 2) throw new Error('止める窓が開きません');
  write(calledOff(folder), { its, windows });
  if (rehearse) return fs.writeFileSync(askedFile(folder, NAMES[0]), 'rehearsed');
  console.log('\n準備ができました。サインアウトを選び、「アプリがサインアウトを妨げています」の画面で「キャンセル」を押してください。\n戻ったら、小さい窓のボタンを押してください。結果の窓が開きます。');
}
async function after(folder) {
  const { all, made_by } = setup(folder);
  testLogon(made_by, os.userInfo().username === made_by);
  const rehearsed = os.userInfo().username === made_by;
  if (fs.existsSync(path.join(folder, 'result.json')) || fs.existsSync(path.join(folder, 'looking'))) throw new Error('もう確かめています。先に開いた窓を見てください');
  const one = all.find((one) => one.name === 'explorer-serving');
  const { its, windows } = read(calledOff(folder));
  const asked = NAMES.filter((name) => fs.existsSync(askedFile(folder, name)));
  if (!asked.length) throw new Error('サインアウトがまだ頼まれていません。サインアウトを選んで、キャンセルしてから、もう一度開いてください');
  fs.writeFileSync(path.join(folder, 'looking'), '');
  const began = Date.now();
  let now = processes();
  const there = (role) => its.filter((one) => one.role === role && runs(now, one)).length;
  const left = Object.fromEntries(['host', 'holder', 'shell', 'program'].map((role) => [role, there(role)]));
  const wrong = [];
  // (This runs, so the login goes on.)
  // Of a seat that a living bt has cleared away only its log tells.
  const log = path.join(one.data, 'logs', 'bt.log');
  if (notesOf(one, 'login-end').length || (fs.existsSync(log) && /ended with its login|its login ended|the end of its login was not watched/.test(fs.readFileSync(log, 'utf8')))) wrong.push('保持側が、ログインが終わったと思った、または見張れなくなった');
  if (!left.holder) wrong.push('保持側が 1 つも残っていないので、測れていない');
  if (left.holder < left.shell) wrong.push('保持側だけが消えた');
  // (A Mac asks only programs with windows, so nothing in a tab may have gone.)
  if (!WINDOWS && its.some((one) => ['holder', 'shell', 'program'].includes(one.role) && !runs(now, one))) wrong.push('タブの中の物が消えた');
  if (!left.host) begin(folder, one, false);
  let took = {};
  try {
    await until('bt to answer', 60, () => host(one));
    const tabs = async () => (await ask(one, 'GET', '/sessions'))?.body ?? [];
    const alive = async () => (await tabs()).filter((tab) => tab.alive).length;
    await until('the tabs that go on', 30, async () => (await alive()) >= left.shell);
    const from = Date.now();
    const tab = (await ask(one, 'POST', '/api/sessions', { name: 'new', profile: 'quiet' }))?.body;
    if (!tab?.id) throw new Error('新しいタブが開かない');
    took.open = Date.now() - from;
    await pause(5000);
    const typed = Date.now();
    await ask(one, 'POST', '/api/exec', { session: tab.id, expected_session: tab.id, expected_name: tab.user_name ?? tab.name ?? 'new', command: 'exit' });
    await until('a tab to close on "exit"', 15, async () => !(await tabs()).some((other) => other.id === tab.id));
    took.exit = Date.now() - typed;
  } catch (e) { wrong.push(e.message); }
  now = processes();
  for (const window of windows) if (runs(now, window)) process.kill(window.pid);
  const pid = await host(one);
  if (pid) fs.appendFileSync(picks(folder), `quit@${pid}\n`);
  await until('bt to end', 60, async () => !(await host(one))).catch((e) => wrong.push(e.message));
  const passed = !wrong.length;
  write(path.join(folder, 'result.json'), { called_off: !rehearsed, rehearse: rehearsed, passed, wrong, asked, asked_before_s: asked.map((name) => Math.round((began - fs.statSync(askedFile(folder, name)).mtimeMs) / 1000)), left, took, system: `${process.platform} ${os.release()}`, at: new Date().toISOString() });
  console.log(`\n${OUT}の取り消し: ${rehearsed ? '（予行）' : ''}${passed ? '合格' : `不合格（${wrong.join('、')}）`}\n残っていた物: bt ${left.host}、保持側 ${left.holder}/2、シェル ${left.shell}/2、プログラム ${left.program}/4。新しいタブ ${took.open ?? '?'} ms、exit で閉じるまで ${took.exit ?? '?'} ms${rehearsed ? '' : '\nこの文を伝えてから、${OUT}してください。'}`);
  process.exitCode = passed ? 0 : 1;
}

// --- a user who is back at once (a Mac) ----------------------------------------
const BACK = 'login-serving';
const WAITS = 'terminals of the login before this one are still ending';
const quicks = (folder) => path.join(folder, 'quick.json');
/// The test logon: one bt that its logins start, with two tabs.
async function quick(folder, rehearse) {
  const { all, made_by } = setup(folder);
  testLogon(made_by, rehearse);
  if (!MAC && !rehearse) throw new Error('only on macOS');
  const one = all.find((one) => one.name === BACK);
  if (fs.existsSync(quicks(folder)) || fs.existsSync(path.join(one.dir, 'prints.json'))) throw new Error('一度使ったフォルダーです。新しく用意してください。');
  if (!rehearse && fs.existsSync(agent(one))) throw new Error('もう登録があります。何も変えていません。');
  once(folder);
  if (rehearse) begin(folder, one, false);
  else {
    write(armed(folder), { by: os.userInfo().username, login: login() });
    fs.mkdirSync(path.dirname(agent(one)), { recursive: true });
    register(folder, one);
    // (As a login would start it.)
    run('launchctl', ['bootstrap', `gui/${process.getuid()}`, agent(one)]);
  }
  await until('bt to answer', 60, () => host(one));
  const kept = await fill(folder, one);
  const its = snapshot(processes(), one, kept);
  const tabs = (await ask(one, 'GET', '/sessions')).body.map((tab) => tab.id).sort();
  write(quicks(folder), { its, tabs });
  if (!rehearse) return console.log('\n準備ができました。ログアウトして、すぐに（10 秒以内に）同じ試験用のユーザーで入り直してください。\n入り直したら、何も開かずに 1 分待ってください。\n終わったら、stop.command を開いてから（登録を消します）、ログアウトしてください。');
  // The same without a logout: the holders are told that they are of another
  // login, and a little later that it has ended.
  await until('the one that looks', 60, () => fs.existsSync(path.join(folder, 'looking')));
  process.kill(kept.host, 'SIGKILL');
  await until('bt to go', 20, async () => !(await host(one)));
  const area = path.join(one.data, 'pty-supervisor');
  const births = fs.readdirSync(area).filter((seat) => /^[0-9a-f]{8}$/.test(seat)).map((seat) => {
    const file = path.join(area, seat, 'startup');
    const startup = read(file);
    startup.login.session += 1;
    write(file, startup);
    return startup.birth;
  });
  begin(folder, one, false);
  // (A build that does not wait has to fail, and not to hang.)
  await until('bt to wait', 20, () => fs.readFileSync(path.join(one.data, 'logs', 'bt.log'), 'utf8').includes(WAITS)).catch(() => {});
  await pause(3000);
  fs.writeFileSync(path.join(one.data, 'login-ends.new'), births.join(' '));
  fs.renameSync(path.join(one.data, 'login-ends.new'), path.join(one.data, 'login-ends'));
  console.log('rehearsed');
}
/// The logon that prepared it, meanwhile.
async function again(folder) {
  const { all, made_by } = setup(folder);
  if (os.userInfo().username !== made_by) throw new Error('not the logon that prepared it');
  const one = all.find((one) => one.name === BACK);
  console.log('試験用のログオンの準備を待っています（最長 60 分）。');
  const { its, tabs } = await until('the test logon', 3600, () => (fs.existsSync(quicks(folder)) ? read(quicks(folder)) : null));
  fs.writeFileSync(path.join(folder, 'looking'), '');
  console.log('用意ができています。ログアウトと、すぐの入り直しを待っています（最長 60 分）。');
  const old = its.find((one) => one.role === 'host');
  await until('the logout', 3600, () => !runs(processes(), old));
  const gone = Date.now();
  const pid = await until('the bt of the next login', 600, async () => { const pid = await host(one); return pid !== old.pid && pid; });
  const back = Date.now();
  const holders = () => { const now = processes(); return its.filter((one) => one.role === 'holder' && runs(now, one)).length; };
  const there = holders();
  const wrong = [];
  const open = async () => ((await ask(one, 'GET', '/sessions'))?.body ?? []);
  const whole = (list) => list.length === 2 && list.every((tab) => tab.alive && tabs.includes(tab.id));
  let took = null;
  try {
    await until('both tabs', 60, async () => whole(await open()));
    took = Date.now() - back;
    // (Taken over, they were lost 30 s after the end of the old login.)
    await pause(45000);
    if (!whole(await open())) wrong.push('タブが 2 つとも残っていない');
  } catch (e) { wrong.push(e.message); }
  const now = processes();
  const left = its.filter((one) => runs(now, one));
  if (left.length) wrong.push(`前のログインの物が残っている: ${left.map((one) => `${one.role} ${one.pid}`).join(', ')}`);
  let waited = false;
  try { waited = fs.readFileSync(path.join(one.data, 'logs', 'bt.log'), 'utf8').includes(WAITS); } catch (e) { wrong.push(e.message); }
  // Too late, there was nothing to wait for: that shows nothing.
  const late = !there;
  if (!late && !waited) wrong.push('前のログインの保持側が残っているのに、待たなかった');
  const passed = !wrong.length && !late;
  fs.appendFileSync(picks(folder), `quit@${await host(one) ?? pid}\n`);
  await until('bt to end', 60, async () => !(await host(one))).catch((e) => wrong.push(e.message));
  write(path.join(folder, 'result.json'), { quick: true, passed, late, wrong, waited, holders_left_when_back: there, away_ms: back - gone, tabs_after_ms: took, system: `${process.platform} ${os.release()}`, at: new Date().toISOString() });
  console.log(`すぐの入り直し: ${passed ? '合格' : wrong.length ? `不合格（${wrong.join('、')}）` : '間に合わなかった（入り直す前に、前の保持側が終わっていた。何も示していない）'}\nbt がいなかった時間 ${((back - gone) / 1000).toFixed(1)} 秒、戻ったときに残っていた前の保持側 ${there}/2、待った ${waited ? 'はい' : 'いいえ'}、タブが戻るまで ${took === null ? '?' : (took / 1000).toFixed(1)} 秒`);
  process.exitCode = passed ? 0 : 1;
}

// --- the server that all the Codex of a user share (Unix) ----------------------
/// Two tabs, a Codex in each, with nothing of the user's: a folder of their own
/// and nobody signed in, or that of the test. Nothing is typed, so no model is
/// asked. The first one starts the server. It has to outlive that one's tab,
/// and bt.
async function shared(folder, codex, signedIn) {
  if (WINDOWS) throw new Error('only on macOS and Linux');
  const { all, made_by } = setup(folder);
  if (os.userInfo().username !== made_by) throw new Error('not the logon that prepared it');
  if (!codex || !path.isAbsolute(codex) || /['\n]/.test(codex) || !fs.statSync(codex).isFile()) throw new Error('which codex? Its whole path.');
  const own = all.find((one) => one.name === 'counts');
  // (Without a sign-in Codex 0.180.0 shows its sign-in first, and no server has
  // begun by then: seen on a Mac. So the one of the test, after its runs.)
  const home = signedIn ? path.resolve(signedIn) : path.join(folder, 'codex-home');
  // (Its server is ended here. It has to be the test's own, and no run under way.)
  const its = (name) => path.join(path.dirname(home), name);
  if (signedIn && (path.basename(home) !== 'codex-home' || fs.lstatSync(home).isSymbolicLink() || home.includes("'") || !fs.existsSync(path.join(home, 'auth.json')) || !fs.existsSync(its('cli/.bt-acceptance')) || fs.existsSync(its('busy')))) throw new Error('the CODEX_HOME of the test (<folder>/codex-home), signed in, with no run under way');
  if (!signedIn && fs.existsSync(home)) throw new Error('一度使ったフォルダーです。新しく用意してください。');
  fs.mkdirSync(path.join(home, 'app-server-daemon'), { recursive: true });
  // (No updates of itself, which would fetch something.)
  if (!fs.existsSync(path.join(home, 'app-server-daemon', 'settings.json'))) write(path.join(home, 'app-server-daemon', 'settings.json'), { remoteControlEnabled: false, shutdownGraceSeconds: 5, updater: { autoUpdateEnabled: false } });
  // (Without the plugins of the account. Not with `-c`: the server would differ.)
  const config = path.join(home, 'config.toml');
  const has = fs.existsSync(config) ? fs.readFileSync(config, 'utf8') : '';
  if (/^\s*\[?\s*features\b/m.test(has)) throw new Error('config.toml of that CODEX_HOME has features of its own');
  fs.writeFileSync(config, `${has}${has && !has.endsWith('\n') ? '\n' : ''}\n[features]\nplugins = false\napps = false\n`);
  // (As it was, however this ends: a check of the test refuses what it does not know.)
  process.once('exit', () => { if (has) fs.writeFileSync(config, has); else fs.rmSync(config, { force: true }); });
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.once(signal, () => process.exit(1));
  const listed = () => new Map(run('ps', ['-axwwo', 'pid=,args='], { env: { ...process.env, LC_ALL: 'C' } }).split('\n').map((line) => /^\s*(\d+)\s+(.*)$/.exec(line)).filter(Boolean).map((found) => [+found[1], found[2]]));
  const isServer = (args) => / app-server .*--listen unix:/.test(args ?? '');
  const wrong = [];
  const said = {};
  let server = null;
  begin(folder, own);
  try {
    await until('bt to answer', 60, () => host(own));
    const tabs = [];
    // (The test's folder is trusted already: no question comes first.)
    const lands = signedIn ? its('cli') : path.join(folder, 'codex-work');
    fs.mkdirSync(lands, { recursive: true });
    for (const name of ['first', 'second']) {
      const before = new Set(processes().keys());
      const tab = (await ask(own, 'POST', '/api/sessions', { name, profile: 'quiet' }))?.body;
      if (!tab?.id) throw new Error('no tab');
      const seat = path.join(own.data, 'pty-supervisor', tab.id, 'shell');
      const shell = await until('the shell of a tab', 30, () => { try { return read(seat)?.pid; } catch { return null; } });
      // (A shell that has just begun may not read yet.)
      await pause(1500);
      const line = `cd '${lands}' && CODEX_HOME='${home}' '${codex}'`;
      await ask(own, 'POST', '/api/exec', { session: tab.id, expected_session: tab.id, expected_name: tab.user_name ?? tab.name ?? name, command: line });
      // The program itself, which can be below a script that starts it.
      const mine = () => { const now = processes(); const args = listed(); return withChildren(now, [shell]).filter((one) => one.pid !== shell && !before.has(one.pid) && !isServer(args.get(one.pid))); };
      await until(`codex in the ${name} tab`, 60, () => mine().length);
      if (name === 'first') {
        server = await until('its shared server', 120, () => {
          const now = processes();
          const args = listed();
          const below = new Set(withChildren(now, [shell]).map((one) => one.pid));
          return [...now.values()].find((one) => isServer(args.get(one.pid)) && (below.has(one.pid) || args.get(one.pid).includes(home)));
        });
        said.server_below_the_first_tab = withChildren(processes(), [shell]).some((one) => one.pid === server.pid);
        said.server_args = listed().get(server.pid).replaceAll(signedIn ? path.dirname(home) : folder, '…');
      }
      await pause(4000);
      tabs.push({ ...tab, shell, codex: mine() });
    }
    const [first, second] = tabs;
    const there = (list) => { const now = processes(); return list.filter((one) => runs(now, one)).length; };
    if (!second.codex.length || !there(second.codex)) throw new Error('2 つ目の Codex が動いていない');
    const servers = () => { const args = listed(); return [...args].filter(([, line]) => isServer(line) && line.includes(home)).length; };
    said.servers = servers();
    if (!said.server_below_the_first_tab) wrong.push('サーバーが、最初のタブの下にいない。この形では何も示していない');
    await ask(own, 'DELETE', `/sessions/${first.id}`);
    await until('the first tab to go', 40, () => !there(first.codex) && !fs.existsSync(path.join(own.data, 'pty-supervisor', first.id)));
    await pause(5000);
    said.after_the_first_tab = { server: there([server]), second: there(second.codex) };
    if (!said.after_the_first_tab.server) wrong.push('最初のタブを閉じたら、共有サーバーも終わった');
    if (said.after_the_first_tab.second !== second.codex.length) wrong.push('最初のタブを閉じたら、2 つ目の Codex も終わった');
    // bt goes, and comes again.
    process.kill(await host(own), 'SIGKILL');
    await until('bt to go', 20, async () => !(await host(own)));
    await pause(3000);
    begin(folder, own);
    await until('bt to answer again', 60, async () => ((await ask(own, 'GET', '/sessions'))?.body ?? []).some((tab) => tab.id === second.id && tab.alive));
    said.after_bt_came_again = { server: there([server]), second: there(second.codex) };
    if (!said.after_bt_came_again.server || said.after_bt_came_again.second !== second.codex.length) wrong.push('bt が入れ替わったら、Codex かサーバーが終わった');
    await ask(own, 'DELETE', `/sessions/${second.id}`);
    await until('the second tab to go', 40, () => !there(second.codex));
    said.after_both_tabs = { server: there([server]) };
  } catch (e) { wrong.push(e.message); }
  // What this has begun ends with it: the server by its own command, and by its
  // number only if that is still the same process.
  spawnSync(codex, ['app-server', 'daemon', 'stop'], { env: { ...process.env, CODEX_HOME: home }, encoding: 'utf8', timeout: 30000 });
  if (server && runs(processes(), server)) { process.kill(server.pid, 'SIGTERM'); await pause(3000); }
  const pid = await host(own);
  if (pid) fs.appendFileSync(picks(folder), `quit@${pid}\n`);
  await until('bt to end', 60, async () => !(await host(own))).catch((e) => wrong.push(e.message));
  if (server && runs(processes(), server)) wrong.push(`共有サーバーが残っている（PID ${server.pid}）`);
  const passed = !wrong.length;
  write(path.join(folder, 'result.json'), { shared: true, passed, wrong, said, system: `${process.platform} ${os.release()}`, at: new Date().toISOString() });
  console.log(`普段の形の Codex: ${passed ? '合格' : `不合格（${wrong.join('、')}）`}\n${JSON.stringify(said)}`);
  process.exitCode = passed ? 0 : 1;
}

async function clean(folder) {
  const { all, made_by } = setup(folder);
  if (os.userInfo().username !== made_by) throw new Error('not the logon that prepared it');
  if (fs.existsSync(armed(folder))) throw new Error('試験用のユーザーの登録が残っています。そちらで stop を開いてください。何も消していません。');
  for (const one of all) if (await host(one)) throw new Error(`${one.name} still serves`);
  const { targets } = fs.existsSync(path.join(folder, 'ready.json')) ? read(path.join(folder, 'ready.json')) : { targets: [] };
  const more = fs.existsSync(calledOff(folder)) ? read(calledOff(folder)) : { its: [], windows: [] };
  const back = fs.existsSync(quicks(folder)) ? read(quicks(folder)).its : [];
  const those = [...targets, ...more.its, ...more.windows, ...back];
  const still = () => { const now = processes(); return those.filter((one) => runs(now, one)); };
  // (A bt that has just been told to quit answers no more, and still saves and
  // waits for what its terminals ran: up to 15 s.)
  const from = Date.now();
  await until('all to end', 30, () => !still().length).catch(() => {});
  if (Date.now() - from > 2000) console.log(`${Math.round((Date.now() - from) / 1000)} 秒待ちました。`);
  const left = still();
  // (It ends nothing: that is for a person to decide.)
  if (left.length) throw new Error(`still there: ${left.map((one) => `${one.of} ${one.role} ${one.pid}`).join(', ')}`);
  const kept = path.join(os.homedir(), `bt291-logout-${new Date().toISOString().replaceAll(/[:.]/g, '-')}.json`);
  const result = path.join(folder, 'result.json');
  if (fs.existsSync(result)) fs.copyFileSync(result, kept);
  for (const dir of [folder, beside(folder)]) fs.rmSync(dir, { recursive: true, maxRetries: 20, retryDelay: 250 });
  console.log(`片付けました。${fs.existsSync(kept) ? `結果は ${kept}` : '結果はありません。'}`);
}

const [step, where, more] = process.argv.slice(2);
const steps = { prepare: (folder) => prepare(folder, more && path.resolve(more)), arm, start: (folder) => start(folder, more === '--rehearse'), count, judge, disarm, clean, sleep, block: (folder) => block(folder, more === '--rehearse'), 'called-off': after,
  quick: (folder) => quick(folder, more === '--rehearse'), again, shared: (folder) => shared(folder, more, process.argv[5]),
  // (What a double click opens on a Mac.)
  open: (folder) => begin(folder, setup(folder).all.find((one) => one.name === more)) };
if (!steps[step] || !where) {
  console.error('node logout.cjs prepare|arm|start|disarm|count|judge|clean|sleep|block|called-off|quick|again|shared <folder>');
  process.exit(2);
}
Promise.resolve().then(() => steps[step](path.resolve(where))).catch((e) => {
  console.error(`止まりました: ${e.message}`);
  process.exitCode = 1;
});

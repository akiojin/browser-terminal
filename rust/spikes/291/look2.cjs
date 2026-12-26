// The second look at what a sign-out has left (logout.cjs), short. It reads,
// and changes nothing. On a Mac it also asks the system's log (`log show`).
// node look2.cjs <folder>
const fs = require('fs'), path = require('path');
const { spawnSync } = require('child_process');
const folder = path.resolve(process.argv[2]);
const text = (f) => { try { return fs.readFileSync(f, 'utf8'); } catch (e) { return ''; } };
const json = (f) => { try { return JSON.parse(text(f)); } catch { return null; } };
const time = (ms) => new Date(ms).toISOString().slice(14, 23);
const result = json(path.join(folder, 'result.json'));
const from = fs.statSync(path.join(folder, 'looks.json')).mtimeMs - result.looks.at(-1).second * 1000;
console.log(`counted from ${time(from)}`);
const LETTER = { host: 'B', next: 'N', holder: 'h', shell: 's', program: 'p', other: 'o' };
const { targets } = json(path.join(folder, 'looks.json'));
for (const { of } of result.rows) {
  const data = path.join(folder, of, 'data'), area = path.join(data, 'pty-supervisor');
  const all = targets.filter((one) => one.of === of);
  const show = (list) => list.map((one) => LETTER[one.role]).sort().join('') || '-';
  console.log(`\n== ${of} ${show(all)} | ${result.looks.map((look) => `${look.second}:${show(look.left.filter((one) => one.of === of))}`).filter((l, i, a) => !l.endsWith(':-') || !a[i - 1]?.endsWith(':-')).join(' ')}`);
  let seats = [];
  try { seats = fs.readdirSync(area); } catch {}
  console.log(`seats: ${seats.map((seat) => `${seat}${seat.length === 8 ? `(${fs.readdirSync(path.join(area, seat)).length})` : ''}`).join(' ') || 'none'}${fs.existsSync(path.join(area, 'quit')) ? ' QUIT' : ''}`);
  for (const line of text(path.join(data, 'audit.log')).trim().split('\n').filter((l) => !l.includes('via=api') && !l.includes('no saved')).slice(-5)) console.log(`a ${line.slice(14, 23)} ${line.split('\t').slice(1).join(' ').slice(0, 170)}`);
  for (const line of text(path.join(data, 'logs', 'bt.log')).trim().split('\n').filter((l) => !/agent API|launcher:|no saved|new ones are kept|tray:/.test(l)).slice(-7)) console.log(`l ${line.slice(14, 23)} ${line.split('\t').slice(1).join(' ').slice(0, 200)}`);
  const said = text(path.join(folder, of, 'said.txt')).trim();
  if (/panick|error/i.test(said)) console.log(`said: ${said.slice(-300)}`);
}
console.log('\n== trial.log');
for (const line of text(path.join(folder, 'login-updating', 'app', 'update', 'trial.log')).trim().split('\n').slice(-14)) console.log(line.slice(0, 220));
for (const one of result.strangers ?? []) console.log(`came later: ${one.name} ${one.pid} parent ${one.parent} ${one.created} seen at ${result.looks.filter((look) => look.strangers?.some((s) => s.pid === one.pid)).map((look) => look.second)}`);
if (process.platform === 'darwin') {
  const wanted = targets.filter((one) => ['host', 'next', 'holder', 'shell'].includes(one.role) && /^(login-(serving|killed|updating)|explorer-(serving|killed))$/.test(one.of));
  const local = (ms) => { const d = new Date(ms); return `${d.getFullYear()}-${`${d.getMonth() + 1}`.padStart(2, 0)}-${`${d.getDate()}`.padStart(2, 0)} ${d.toTimeString().slice(0, 8)}`; };
  const log = spawnSync('log', ['show', '--info', '--debug', '--style', 'compact', '--start', local(from - 5000), '--end', local(from + 22000)], { encoding: 'utf8', maxBuffer: 2 ** 30 });
  const lines = (log.stdout ?? '').split('\n');
  console.log(`\n== log: ${lines.length} lines ${log.stderr?.slice(0, 200) ?? ''}`);
  const names = new Map(wanted.map((one) => [`${one.pid}`, `${one.of}/${one.role}`]));
  const seen = new Map();
  for (const line of lines) {
    if (!/kill|signal|term|exit|jetsam|reap|SIG/i.test(line)) continue;
    const pid = (line.match(/\d{3,6}/g) ?? []).find((n) => names.has(n));
    if (!pid) continue;
    seen.set(pid, (seen.get(pid) ?? 0) + 1);
    if (seen.get(pid) <= 3) console.log(`${names.get(pid)} ${line.slice(14, 23)} ${line.slice(24).replace(/\s+/g, ' ').slice(0, 210)}`);
  }
  console.log('-- the list of logins');
  for (const line of lines.filter((l) => /ConsoleUser|SessionInfo|session.*(destroy|clos|remov)/i.test(l)).slice(0, 14)) console.log(`${line.slice(14, 23)} ${line.slice(24).replace(/\s+/g, ' ').slice(0, 170)}`);
}

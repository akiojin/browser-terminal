// Reads what a sign-out has left (logout.cjs) and changes nothing.
// node look.cjs <folder>
const fs = require('fs'), path = require('path');
const folder = path.resolve(process.argv[2]);
const read = (f) => { try { return JSON.parse(fs.readFileSync(f, 'utf8')); } catch (e) { return { error: e.code || e.message }; } };
const time = (f) => { try { return new Date(fs.statSync(f).mtimeMs).toISOString().slice(11, 23); } catch (e) { return e.code; } };
const tail = (f, n) => { try { return fs.readFileSync(f, 'utf8').trimEnd().split('\n').slice(-n).map((l) => '    ' + l.slice(0, 260)); } catch (e) { return ['    ' + e.code]; } };
const result = read(path.join(folder, 'result.json'));
console.log(`at ${result.at} ${result.system} passed ${result.passed}`);
for (const row of result.rows ?? []) {
  const data = path.join(folder, row.of, 'data');
  console.log(`\n== ${row.of} passed ${row.passed} notes ${JSON.stringify(row.notes)}`);
  console.log(`  left: ${result.looks.map((look) => { const n = {}; for (const one of look.left) if (one.of === row.of) n[one.role] = (n[one.role] || 0) + 1; return `${look.second}s ${JSON.stringify(n)}`; }).filter((l, i) => i < 1 || !l.endsWith('{}')).join(' ')}`);
  const store = read(path.join(data, 'sessions.index.json'));
  console.log(`  store ${time(path.join(data, 'sessions.index.json'))}: open ${(store.sessions ?? []).map((s) => `${s.id} ${s.name} alive=${s.alive} history=${s.history?.start}-${s.history?.end}`).join(' | ') || JSON.stringify(store).slice(0, 200)}`);
  for (const key of Object.keys(store)) if (!['version', 'migrated_from', 'tab_order', 'groups', 'sessions'].includes(key)) console.log(`  store.${key}: ${JSON.stringify(store[key]).slice(0, 300)}`);
  try { console.log(`  history: ${fs.readdirSync(path.join(data, 'history')).map((f) => `${f} ${time(path.join(data, 'history', f))} ${fs.statSync(path.join(data, 'history', f)).size}`).join(', ')}`); } catch (e) { console.log('  history', e.code); }
  const area = path.join(data, 'pty-supervisor');
  try {
    for (const seat of fs.readdirSync(area)) {
      const dir = path.join(area, seat);
      if (fs.statSync(dir).isDirectory()) console.log(`  ${seat}: ${fs.readdirSync(dir).filter((f) => f !== 'secret').map((f) => `${f} ${time(path.join(dir, f))}`).join(', ')}`);
      else console.log(`  ${seat} ${time(dir)}`);
    }
  } catch (e) { console.log('  seats', e.code); }
  console.log('  audit:'); console.log(tail(path.join(data, 'audit.log'), 4).join('\n'));
  console.log('  log:'); console.log(tail(path.join(data, 'logs', 'bt.log'), 7).join('\n'));
}

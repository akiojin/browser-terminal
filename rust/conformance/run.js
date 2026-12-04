// Conformance run: every check against the Node server (reference) and the
// Rust server, verdicts side by side.
//
//   node run.js                 everything
//   node run.js --only protocol | ui | scrollback
//
// Exit code 0 only when every verdict is the expected one. A check may
// declare that the Node server is expected to FAIL it (a known bug of the
// reference that the Rust server must not reproduce); that is reported as
// "FAIL (known)" and does not fail the run. An unexpected verdict on
// either side does.
'use strict';

const fs = require('fs');
const path = require('path');
const { RUST_EXE } = require('./lib');
const { runProtocol } = require('./protocol');
const { runUi } = require('./ui');
const { runScrollbackParity } = require('./scrollback-parity');

const OUT_DIR = path.join(__dirname, 'out');

function cell(r) {
  if (!r) return '—';
  if (r.verdict === r.expect) return r.verdict === 'PASS' ? 'PASS' : 'FAIL (known)';
  return r.verdict === 'PASS' ? 'PASS (unexpected)' : '**FAIL**';
}

function table(title, node, rust) {
  const lines = [`### ${title}`, '', '| # | Check | Node (reference) | Rust |', '|---|---|---|---|'];
  for (const [i, n] of node.entries()) {
    const r = rust[i];
    lines.push(`| ${n.id} | ${n.title} | ${cell(n)} | ${cell(r)} |`);
  }
  const notes = [];
  for (const [i, n] of node.entries()) {
    const r = rust[i];
    for (const [who, x] of [['Node', n], ['Rust', r]]) {
      if (x && x.detail && (x.verdict === 'FAIL' || /^(printed|rendered|19 bytes|replay|"hello")/.test(x.detail))) {
        notes.push(`- ${x.id} ${who}: ${x.detail.split('\n')[0]}`);
      }
    }
  }
  if (notes.length) lines.push('', ...notes);
  return lines.join('\n');
}

async function main() {
  const only = process.argv.includes('--only') ? process.argv[process.argv.indexOf('--only') + 1] : null;
  const want = (name) => !only || only === name;
  if (!fs.existsSync(RUST_EXE)) {
    console.error(`Rust server not built: ${RUST_EXE}\nRun \`cargo build\` in rust/ first.`);
    process.exit(2);
  }
  const sections = [];
  const all = [];
  const log = (line) => console.log(line);

  if (want('scrollback')) {
    console.log('== scrollback trim parity (Node function vs Rust binary) ==');
    const r = runScrollbackParity();
    const ok = r.mismatches.length === 0;
    console.log(`  ${ok ? 'PASS' : 'FAIL'}  ${r.total - r.mismatches.length}/${r.total} inputs trimmed identically`);
    for (const m of r.mismatches.slice(0, 10)) console.log('  MISMATCH', JSON.stringify(m));
    sections.push(['### Scrollback trim parity', '',
      `${r.total - r.mismatches.length}/${r.total} inputs cut identically by \`src/scrollback.js\` and the Rust binary ` +
      `(${r.trimmed} were cut, ${r.overCap} kept more than the cap — alt-screen entry / sequence retention). ` +
      `**${ok ? 'PASS' : 'FAIL'}**`].join('\n'));
    all.push({ id: 'S01', verdict: ok ? 'PASS' : 'FAIL', expect: 'PASS', who: 'both' });
  }

  for (const [name, title, runner] of [
    ['protocol', 'Protocol checks (HTTP + WebSocket)', runProtocol],
    ['ui', 'UI checks (Playwright, headless, the real ui.html)', runUi],
  ]) {
    if (!want(name)) continue;
    const res = {};
    for (const kind of ['node', 'rust']) {
      console.log(`== ${name}: ${kind} server ==`);
      res[kind] = await runner(kind, log);
      for (const r of res[kind]) all.push({ ...r, who: kind });
    }
    sections.push(table(title, res.node, res.rust));
  }

  const unexpected = all.filter((r) => r.verdict !== r.expect);
  const count = (who) => {
    const mine = all.filter((r) => r.who === who);
    return `${mine.filter((r) => r.verdict === 'PASS').length}/${mine.length} PASS`;
  };
  const summary = [
    `Node (reference): ${count('node')}` +
      `, ${all.filter((r) => r.who === 'node' && r.verdict === 'FAIL' && r.expect === 'FAIL').length} known FAIL`,
    `Rust: ${count('rust')}`,
    unexpected.length ? `UNEXPECTED: ${unexpected.map((r) => `${r.id}(${r.who})`).join(', ')}` : 'no unexpected verdicts',
  ].join(' · ');
  const report = [`## Conformance verdicts — ${new Date().toISOString()}`, '', summary, '', sections.join('\n\n'), ''].join('\n');
  fs.mkdirSync(OUT_DIR, { recursive: true });
  fs.writeFileSync(path.join(OUT_DIR, 'report.md'), report);
  fs.writeFileSync(path.join(OUT_DIR, 'report.json'), JSON.stringify(all, null, 2) + '\n');
  console.log('\n' + report);
  console.log(`report written to ${path.join(OUT_DIR, 'report.md')}`);
  process.exit(unexpected.length ? 1 : 0);
}

main().catch((e) => { console.error(e); process.exit(2); });

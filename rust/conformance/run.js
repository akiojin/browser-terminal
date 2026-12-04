// Conformance run: every check against the Node server (reference) and the
// Rust server, verdicts side by side.
//
//   node run.js                 everything
//   node run.js --only protocol | ui | scrollback
//
// Exit code 0 only when every verdict is the expected one. A check may
// confirm a known bug of the reference server (its symptom, under its
// precondition — see KnownIssue in lib.js); that is reported as
// "FAIL (known)" and does not fail the run. Any other failure, on either
// side, does. Exit code 2: the run itself broke (bad arguments, a server
// or the browser did not start); whatever was collected is still written
// to the report.
'use strict';

const fs = require('fs');
const path = require('path');
const { RUST_EXE } = require('./lib');
const { runProtocol } = require('./protocol');
const { runUi } = require('./ui');
const { runScrollbackParity } = require('./scrollback-parity');
const { runSelftest } = require('./selftest');

const OUT_DIR = path.join(__dirname, 'out');

function cell(r) {
  if (!r || !r.verdict) return '—';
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
      if (x && x.detail && (x.verdict !== x.expect || x.verdict === 'FAIL' || /^(printed|rendered|19 bytes|replay|"hello")/.test(x.detail))) {
        notes.push(`- ${x.id} ${who}: ${x.detail.split('\n')[0]}`);
      }
    }
  }
  if (notes.length) lines.push('', ...notes);
  return lines.join('\n');
}

const SUITES = ['protocol', 'ui', 'scrollback'];

function usage(problem) {
  console.error(`${problem}\nusage: node run.js [--only ${SUITES.join(' | ')}]`);
  process.exit(2);
}

// The suite named by --only, or null for all. Anything else is refused: a
// mistyped suite must not turn into a run that checks nothing and exits 0.
function parseOnly(argv) {
  if (argv.length === 0) return null;
  if (argv[0] !== '--only' || argv.length !== 2) usage(`unexpected arguments: ${argv.join(' ')}`);
  if (!SUITES.includes(argv[1])) usage(`unknown suite: ${argv[1]}`);
  return argv[1];
}

async function main() {
  const only = parseOnly(process.argv.slice(2));
  const want = (name) => !only || only === name;
  if (!fs.existsSync(RUST_EXE)) {
    console.error(`Rust server not built: ${RUST_EXE}\nRun \`cargo build\` in rust/ first.`);
    process.exit(2);
  }
  // The harness's own judgement first: verdicts mean nothing if that is off.
  const selfFailures = await runSelftest();
  if (selfFailures.length) {
    console.error(`harness selftest failed:\n${selfFailures.map((f) => `  ${f}`).join('\n')}`);
    process.exit(2);
  }
  const sections = [];
  const all = [];
  const log = (line) => console.log(line);

  // A suite that breaks (server or browser does not start, …) ends the run,
  // but not before what was collected so far is in the report.
  let runError = null;
  const attempt = async (what, body) => {
    if (runError) return;
    try {
      await body();
    } catch (e) {
      runError = { what, message: e && e.stack ? e.stack : String(e) };
      console.error(`RUN ERROR in ${what}: ${runError.message}`);
    }
  };

  if (want('scrollback')) await attempt('scrollback parity', async () => {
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
  });

  for (const [name, title, runner] of [
    ['protocol', 'Protocol checks (HTTP + WebSocket)', runProtocol],
    ['ui', 'UI checks (Playwright, headless, the real ui.html)', runUi],
  ]) {
    if (!want(name)) continue;
    const res = { node: [], rust: [] };
    for (const kind of ['node', 'rust']) {
      await attempt(`${name} (${kind} server)`, async () => {
        console.log(`== ${name}: ${kind} server ==`);
        res[kind] = await runner(kind, log);
        for (const r of res[kind]) all.push({ ...r, who: kind });
      });
    }
    // With only one side collected, the table still shows it.
    const rows = res.node.length ? res.node : res.rust;
    if (rows.length) sections.push(table(title, rows.map((r, i) => res.node[i] || { ...r, verdict: null }), res.rust));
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
  const incomplete = runError
    ? ['', `**RUN INCOMPLETE** — ${runError.what} broke; the verdicts below are partial and prove nothing about what did not run.`,
      '', '```', runError.message, '```']
    : [];
  const report = [`## Conformance verdicts — ${new Date().toISOString()}`, '', summary, ...incomplete, '',
    sections.join('\n\n'), ''].join('\n');
  fs.mkdirSync(OUT_DIR, { recursive: true });
  fs.writeFileSync(path.join(OUT_DIR, 'report.md'), report);
  fs.writeFileSync(path.join(OUT_DIR, 'report.json'),
    JSON.stringify({ complete: !runError, runError, results: all }, null, 2) + '\n');
  console.log('\n' + report);
  console.log(`report written to ${path.join(OUT_DIR, 'report.md')}`);
  process.exit(runError ? 2 : unexpected.length ? 1 : 0);
}

main().catch((e) => { console.error(e); process.exit(2); });

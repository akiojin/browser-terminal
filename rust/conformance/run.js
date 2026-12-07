// Conformance run: every check against the server (the Rust binary built
// in rust/target/debug).
//
//   node run.js                 everything
//   node run.js --only protocol | persistence | ui | features | shells | heavy | posix
//
// Windows drives PowerShell sessions; Linux and macOS drive bash (lib.js,
// `sh`). The `posix` suite — login shell, cwd read back from the OS, file
// modes — exists only there and is left out of a Windows run; the suites
// that drive Windows shells and the Windows console (WINDOWS_ONLY below)
// are left out of a POSIX run, and the report says so.
//
// Exit code 0 only when every verdict is the expected one. A check may
// confirm a known, tracked defect (its symptom, under its precondition —
// see KnownIssue in lib.js); that is reported as "FAIL (known)" and does
// not fail the run. Any other failure does. Exit code 2: the run itself
// broke (bad arguments, the server or the browser did not start); whatever
// was collected is still written to the report.
'use strict';

const fs = require('fs');
const path = require('path');
const { RUST_EXE, POSIX } = require('./lib');
const { runProtocol } = require('./protocol');
const { runUi } = require('./ui');
const { runPersistence } = require('./persistence');
const { runFeatures } = require('./features');
const { runShells } = require('./shells');
const { runHeavy } = require('./heavy');
const { runSelftest } = require('./selftest');
const { runPosix } = require('./posix');

const OUT_DIR = path.join(__dirname, 'out');

function cell(r) {
  if (r.verdict === r.expect) return r.verdict === 'PASS' ? 'PASS' : 'FAIL (known)';
  return r.verdict === 'PASS' ? 'PASS (unexpected)' : '**FAIL**';
}

function table(title, results, everyNote = false) {
  const lines = [`### ${title}`, '', '| # | Check | Verdict |', '|---|---|---|'];
  for (const r of results) lines.push(`| ${r.id} | ${r.title} | ${cell(r)} |`);
  const notes = [];
  for (const x of results) {
    if (x.detail && (everyNote || x.verdict !== x.expect || x.verdict === 'FAIL' || /^(printed|rendered|19 bytes|replay|"hello"|output after|503 x|200 at once|shell pid|reopened as|2 tabs restored|login shell|cwd |sessions\.json |session_create_failed)/.test(x.detail))) {
      notes.push(`- ${x.id}: ${x.detail.split('\n')[0]}`);
    }
  }
  if (notes.length) lines.push('', ...notes);
  return lines.join('\n');
}

const SUITES = ['protocol', 'persistence', 'ui', 'features', 'shells', 'heavy', 'posix'];

function usage(problem) {
  console.error(`${problem}\nusage: node run.js [--only ${SUITES.join(' | ')}]`);
  process.exit(2);
}

// { only: the suite named by --only, or null for all }. Anything else is
// refused: a mistyped suite must not turn into a run that checks nothing
// and exits 0.
function parseArgs(argv) {
  const opts = { only: null };
  for (let i = 0; i < argv.length; i += 2) {
    const [flag, value] = [argv[i], argv[i + 1]];
    if (value === undefined) usage(`${flag} needs a value`);
    if (flag === '--only') {
      if (!SUITES.includes(value)) usage(`unknown suite: ${value}`);
      opts.only = value;
    } else {
      usage(`unexpected arguments: ${argv.join(' ')}`);
    }
  }
  return opts;
}

// Suites that drive Windows shells and the Windows console. `features` is
// among them for what its checks type and send (PowerShell pipelines, OSC 7
// with drive paths, Ctrl+C through the console helper), not for what they
// are about: it has no bash form yet, so on Linux and macOS it is skipped
// and the report says so.
const WINDOWS_ONLY = ['features', 'shells', 'heavy'];

async function main() {
  const { only } = parseArgs(process.argv.slice(2));
  // Asked for by name where it cannot run: an error, not an empty green run.
  if (only === 'posix' && !POSIX) usage('the posix suite runs on Linux and macOS only');
  // Asked for by name where it cannot run: say so, instead of a run that
  // checks nothing and reports no unexpected verdict.
  if (only && WINDOWS_ONLY.includes(only) && process.platform !== 'win32') {
    console.error(`the ${only} suite runs on Windows only (this is ${process.platform}): nothing was checked`);
    process.exit(2);
  }
  const skipped = [];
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

  for (const [name, title, runner] of [
    ['protocol', 'Protocol checks (HTTP + WebSocket, agent API, audit log)', runProtocol],
    ['persistence', 'Persistence and restore (the real store path, real restarts)', runPersistence],
    ['ui', 'UI checks (Playwright, headless, the real ui.html)', runUi],
    ['features', 'Feature checks (past-session transcript, /perf, no idle timeout, config keys, wire cases, start and stop of the process)', runFeatures],
    ['shells', 'Shell checks (Windows PowerShell 5.1 and cmd.exe: Japanese output, #73)', runShells],
    ['heavy', 'Heavy checks (large output, a client that stops reading and loses nothing, resize storm, restore of a long history — AT-PTY-2)', runHeavy],
    ...(POSIX ? [['posix', 'POSIX-only checks (login shell, cwd from the OS, file modes, shell start and exit)', runPosix]] : []),
  ]) {
    if (!want(name)) continue;
    if (WINDOWS_ONLY.includes(name) && process.platform !== 'win32') {
      // A full run goes on with what can run here, and says what did not.
      console.log(`== ${name}: SKIPPED (Windows only) ==`);
      sections.push([`### ${title}`, '', `SKIPPED: this suite runs on Windows only (this is ${process.platform}).`].join('\n'));
      skipped.push(name);
      continue;
    }
    let results = [];
    await attempt(name, async () => {
      console.log(`== ${name} ==`);
      results = await runner(log);
      // A suite asked for by name that ran nothing (BT_ONLY matched no
      // check of it) is not a pass.
      if (only && results.length === 0) {
        throw new Error(`no check of the ${name} suite was run` +
          (process.env.BT_ONLY ? ` (BT_ONLY=${process.env.BT_ONLY} matches none)` : ''));
      }
      all.push(...results);
    });
    if (results.length) sections.push(table(title, results, ['features', 'shells', 'heavy'].includes(name)));
  }

  const unexpected = all.filter((r) => r.verdict !== r.expect);
  const summary = [
    `${all.filter((r) => r.verdict === 'PASS').length}/${all.length} PASS` +
      `, ${all.filter((r) => r.verdict === 'FAIL' && r.expect === 'FAIL').length} known FAIL`,
    unexpected.length ? `UNEXPECTED: ${unexpected.map((r) => r.id).join(', ')}` : 'no unexpected verdicts',
    ...(skipped.length ? [`SKIPPED (Windows only): ${skipped.join(', ')}`] : []),
  ].join(' · ');
  const incomplete = runError
    ? ['', `**RUN INCOMPLETE** — ${runError.what} broke; the verdicts below are partial and prove nothing about what did not run.`,
      '', '```', runError.message, '```']
    : [];
  const report = [`## Conformance verdicts — ${new Date().toISOString()}`, '',
    `Platform: ${process.platform} (${POSIX ? 'bash sessions' : 'PowerShell sessions'})`, '', summary, ...incomplete, '',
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

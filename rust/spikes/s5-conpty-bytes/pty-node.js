// pty-node.js <session> <out-prefix>: the fixed session on node-pty, spawned
// with the same options the Node product uses (src/server.js: name
// 'xterm-256color', cols/rows, cwd, env; everything else default). Mirrors
// src/lib.rs: same delays, same recorded facts. ASCII-only source.
//
// node-pty on Windows hands output to onData as strings (decoded as UTF-8);
// the bytes recorded here are those strings encoded back to UTF-8.
'use strict';
const fs = require('fs');
const crypto = require('crypto');
const pty = require('node-pty');

const [sessionPath, outPrefix] = process.argv.slice(2);
const answerDsr = process.argv.includes('--answer-dsr');
const steps = fs.readFileSync(sessionPath, 'utf8').split(/\r?\n/)
  .filter((l) => l.trim() !== '' && !l.startsWith('#'))
  .map((l) => {
    const p = l.split('|');
    return { name: p[0], delay: Number(p[1]), action: p[2], payload: p.slice(3).join('|') };
  });
const size = (s) => s.split('x').map(Number);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

(async () => {
  const t0 = Date.now();
  const now = () => Date.now() - t0;
  const parts = [];
  const chunks = [];
  let total = 0;
  const dsrSeen = [];
  let dsrAnswered = 0;
  let exit = null;
  let exitMs = null;
  let offsetAtExit = null;
  const writeErrors = [];

  const [cols, rows] = size(steps[0].payload);
  const p = pty.spawn('pwsh.exe', ['-NoProfile'], {
    name: 'xterm-256color',
    cols,
    rows,
    cwd: process.cwd(),
    env: Object.assign({}, process.env, { TERM: 'xterm-256color' }),
  });
  p.onData((d) => {
    const b = Buffer.from(d, 'utf8');
    let from = 0;
    for (;;) {
      const i = b.indexOf('\x1b[6n', from, 'latin1');
      if (i < 0) break;
      dsrSeen.push({ t_ms: now(), offset: total + i });
      if (answerDsr) { p.write('\x1b[1;1R'); dsrAnswered += 1; }
      from = i + 4;
    }
    chunks.push('t_ms=' + now() + ' offset=' + total + ' len=' + b.length);
    parts.push(b);
    total += b.length;
  });
  p.onExit((e) => { exit = e; exitMs = now(); offsetAtExit = total; });

  const marks = [];
  for (const s of steps) {
    marks.push({ name: s.name, action: s.action, t_ms: now(), offset: total });
    try {
      if (s.action === 'type') p.write(s.payload + '\r');
      else if (s.action === 'resize') { const [c, r] = size(s.payload); p.resize(c, r); }
    } catch (e) { writeErrors.push(s.name + ': ' + e.message); }
    await sleep(s.delay);
  }

  // End of stream: wait for the exit event (10 s), then 3 s for late data.
  const waitStart = Date.now();
  while (exit === null && Date.now() - waitStart < 10000) await sleep(10);
  const killed = exit === null;
  if (killed) { try { p.kill(); } catch (e) { writeErrors.push('kill: ' + e.message); } exitMs = now(); offsetAtExit = total; }
  await sleep(3000);

  const bytes = Buffer.concat(parts);
  fs.writeFileSync(outPrefix + '.bin', bytes);
  fs.writeFileSync(outPrefix + '.chunks.txt', chunks.join('\n') + '\n');
  const summary = {
    harness: 'pty-node',
    session: sessionPath,
    facts: 'node-pty ' + require('node-pty/package.json').version + ' on node ' + process.version + ', default options (as the Node product spawns it)',
    shell_pid: p.pid,
    bytes: bytes.length,
    sha256: crypto.createHash('sha256').update(bytes).digest('hex'),
    chunks: chunks.length,
    steps: marks,
    cursor_position_requests_seen: dsrSeen,
    cursor_position_requests_answered: dsrAnswered,
    write_errors: writeErrors,
    exit_code: exit ? exit.exitCode : null,
    killed_by_harness: killed,
    exit_detected_ms: exitMs,
    offset_at_exit: offsetAtExit,
    bytes_after_exit: bytes.length - offsetAtExit,
    note: 'node-pty closes the pseudoconsole itself; the exit event is the only end-of-stream signal it exposes',
  };
  fs.writeFileSync(outPrefix + '.json', JSON.stringify(summary, null, 2) + '\n');
  console.log('pty-node bytes=' + bytes.length + ' sha256=' + summary.sha256.slice(0, 12) + ' exit_code=' + summary.exit_code + ' killed=' + killed + ' dsr_seen=' + dsrSeen.length);
  process.exit(0);
})();

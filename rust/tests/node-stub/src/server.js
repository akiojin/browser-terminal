// The stand-in's server. The stable Node versions omit pid on /version.
// Starting with v0.4.0-rc.23, they report their own process.
'use strict';
const fs = require('fs');
const http = require('http');
const path = require('path');

const configPath = process.argv[process.argv.indexOf('--config') + 1];
const text = fs.readFileSync(configPath, 'utf8');
const pick = (re, or) => { const m = text.match(re); return m ? m[1] : or; };
const port = Number(pick(/^port\s*=\s*(\d+)/m, '17337'));
const bind = pick(/^bind\s*=\s*"([^"]*)"/m, '127.0.0.1');

let firstPid;
http.createServer((req, res) => {
  const reply = { name: 'browser-terminal', version: '0.4.0' };
  if (process.env.NODE_STUB_REPORT_PID) reply.pid = process.pid;
  if (req.url === '/version' && firstPid !== undefined) {
    reply.pid = firstPid;
    firstPid = undefined;
  }
  res.writeHead(200, { 'content-type': 'application/json' });
  res.end(JSON.stringify(reply));
}).listen(port, bind, () => {
  fs.mkdirSync(process.env.NODE_STUB_STATE, { recursive: true });
  fs.writeFileSync(path.join(process.env.NODE_STUB_STATE, 'server.pid'), String(process.pid));

  // Only the foreground fixture has a command after --config <file>.
  // A line on its private stdin runs the installer as a child while
  // the server continues to answer. No command is accepted over HTTP.
  const [installer, ...args] = process.argv.slice(4);
  if (!installer) return;
  require('readline').createInterface({ input: process.stdin }).on('line', (mode) => {
    const env = { ...process.env };
    const flags = mode === 'interactive' || mode === 'no-lsof' ? [] : ['--yes'];
    if (mode === 'no-lsof') {
      env.PATH = process.env.NODE_STUB_STATE;
      flags.push('--node', process.execPath);
    }
    // Another `node`, which hosts nobody.
    const other = mode === 'late' && require('child_process').spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { stdio: 'ignore', windowsHide: true });
    const child = require('child_process').execFile(installer, [...args, ...flags], { env, timeout: 60000 },
      (error, stdout, stderr) => {
        if (other) other.kill();
        console.log(JSON.stringify({ code: error ? error.code : 0, stdout, stderr }));
      });
    child.stdin.end();
    // Simulate an unrelated answer at step 1 only. The next look sees
    // the real server (with or without pid) in time for step 4.
    if (other) firstPid = other.pid;
  });
  process.stdin.on('end', () => process.exit(0));
});

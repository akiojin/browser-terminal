// A stand-in for the Node version's command line (src/tray.js at the tag
// node-final), for the installer's tests: the same commands, the same
// lines on stdout, and the same behaviour where the installer depends on
// it —
//
//   * `status` says the server is running when ANYTHING answers on the
//     port (the Node version probes the port, it does not ask who it is);
//   * `stop` ends the server without a final save (Windows);
//   * `autostart` uses the value `browser-terminal` under the user's Run
//     key (the Node version's fallback form) and calls it its own by its
//     NAME, whatever it holds; `on` writes the wrapper script into the
//     config directory, `off` removes it;
//   * macOS: `autostart` is the agent file `com.browser-terminal.plist`
//     (in the directory BT_DEBUG_AUTOSTART_KEY names — never the one the
//     system reads, and launchd is never asked). A file of that name is
//     the Node version's own whatever it starts: `tray` if it names
//     `tray.js`, `server` otherwise; `off` removes it. The older agent
//     `com.akiojin.browser-terminal.plist` is not known to `autostart`.
//
// It keeps what it has to remember (the server's pid) in the directory
// NODE_STUB_STATE names — never in its own tree, which the installer
// must leave byte for byte. The Run key is the one BT_DEBUG_AUTOSTART_KEY
// names: a test's own, never the one the system reads.
'use strict';
const fs = require('fs');
const http = require('http');
const path = require('path');
const { spawn, spawnSync } = require('child_process');

const VERSION = '0.4.0';
const VALUE = 'browser-terminal';

function parseArgs(argv) {
  const out = { bare: [], configPath: null };
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === '--config' && i + 1 < argv.length) out.configPath = argv[++i];
    else out.bare.push(argv[i]);
  }
  return out;
}

function readConfig(configPath) {
  let text;
  try { text = fs.readFileSync(configPath, 'utf8'); } catch (_) { return null; }
  const pick = (re, or) => { const m = text.match(re); return m ? m[1] : or; };
  return { port: Number(pick(/^port\s*=\s*(\d+)/m, '17337')), bind: pick(/^bind\s*=\s*"([^"]*)"/m, '127.0.0.1') };
}

function probe(cfg) {
  return new Promise((resolve) => {
    const req = http.get({ host: cfg.bind, port: cfg.port, path: '/', timeout: 2000 }, (res) => { res.resume(); resolve('running'); });
    req.on('timeout', () => { req.destroy(); resolve('running'); });
    req.on('error', (e) => resolve(e.code === 'ECONNREFUSED' ? 'stopped' : 'running'));
  });
}

const stateDir = () => process.env.NODE_STUB_STATE;
const pidFile = () => path.join(stateDir(), 'server.pid');
const runKey = () => `HKCU\\${process.env.BT_DEBUG_AUTOSTART_KEY}`;
const reg = (...args) => spawnSync('reg', args, { stdio: 'ignore', windowsHide: true }).status;
const mac = process.platform === 'darwin';
const agent = () => path.join(process.env.BT_DEBUG_AUTOSTART_KEY, 'com.browser-terminal.plist');
function autostartMode() {
  if (!mac) return reg('query', runKey(), '/v', VALUE) === 0 ? 'tray' : 'off';
  let text;
  try { text = fs.readFileSync(agent(), 'utf8'); } catch (_) { return 'off'; }
  return text.includes('tray.js') ? 'tray' : 'server';
}
function agentText(configPath) {
  const strings = [process.execPath, path.join(__dirname, 'tray.js'), '--config', configPath].map((s) => `    <string>${s}</string>`).join('\n');
  return '<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0">\n<dict>\n  <key>Label</key>\n  <string>com.browser-terminal</string>\n' +
    `  <key>ProgramArguments</key>\n  <array>\n${strings}\n  </array>\n  <key>RunAtLoad</key>\n  <true/>\n</dict>\n</plist>\n`;
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function main() {
  const args = parseArgs(process.argv.slice(2));
  const configPath = args.configPath;
  const cfg = readConfig(configPath);
  const vbs = path.join(path.dirname(configPath), 'start-browser-terminal.vbs');
  const state = cfg ? await probe(cfg) : 'unknown';
  switch (args.bare[0]) {
    case 'status':
      console.log(`config: ${configPath} (${cfg ? 'present' : 'not created yet'})`);
      console.log(`version: v${VERSION}`);
      console.log(`server: ${state} (port ${cfg ? cfg.port : 17337})`);
      console.log(`autostart: ${autostartMode()}`);
      return;
    case 'start': {
      if (state === 'running') { console.log('server already running'); return; }
      if (process.env.NODE_STUB_START_FAILS) throw new Error('the server could not be started');
      const child = spawn(process.execPath, [path.join(__dirname, 'server.js'), '--config', configPath],
        { detached: true, stdio: 'ignore', windowsHide: true });
      child.unref();
      for (let i = 0; i < 100 && (await probe(cfg)) !== 'running'; i++) await sleep(100);
      console.log('server started');
      return;
    }
    case 'stop': {
      if (state === 'stopped') { console.log('server already stopped'); return; }
      if (process.env.NODE_STUB_STOP_DOES_NOTHING) { console.log('server stopped'); return; }
      try { process.kill(Number(fs.readFileSync(pidFile(), 'utf8'))); } catch (_) { /* gone */ }
      if (process.env.NODE_STUB_HOLDER_ON_STOP) {
        fs.mkdirSync(path.join(path.dirname(configPath), 'pty-supervisor'));
      }
      console.log('server stopped');
      return;
    }
    case 'autostart':
      if (args.bare[1] === 'on' && mac) {
        fs.mkdirSync(path.dirname(agent()), { recursive: true });
        fs.writeFileSync(agent(), agentText(configPath));
      } else if (args.bare[1] === 'on') {
        fs.writeFileSync(vbs, 'stand-in wrapper\r\n');
        reg('add', runKey(), '/v', VALUE, '/t', 'REG_SZ', '/d', `wscript.exe "${vbs}"`, '/f');
      } else if (args.bare[1] === 'off') {
        if (!process.env.NODE_STUB_AUTOSTART_OFF_DOES_NOTHING) {
          if (mac) {
            try { fs.unlinkSync(agent()); } catch (_) { /* none */ }
          } else {
            reg('delete', runKey(), '/v', VALUE, '/f');
            try { fs.unlinkSync(vbs); } catch (_) { /* none */ }
          }
        }
      }
      console.log(`autostart: ${autostartMode()}`);
      return;
    default:
      console.error('usage: node src/tray.js [status|start|stop|autostart on|off]');
      process.exit(1);
  }
}

main().catch((e) => { console.error(e.message); process.exit(1); });

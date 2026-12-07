// The stand-in's server: holds the configured port and answers every
// request as the Node version answers GET /version. Nothing is saved when
// it ends.
'use strict';
const fs = require('fs');
const http = require('http');
const path = require('path');

const configPath = process.argv[process.argv.indexOf('--config') + 1];
const text = fs.readFileSync(configPath, 'utf8');
const pick = (re, or) => { const m = text.match(re); return m ? m[1] : or; };
const port = Number(pick(/^port\s*=\s*(\d+)/m, '17337'));
const bind = pick(/^bind\s*=\s*"([^"]*)"/m, '127.0.0.1');

http.createServer((req, res) => {
  res.writeHead(200, { 'content-type': 'application/json' });
  res.end(JSON.stringify({ name: 'browser-terminal', version: '0.4.0' }));
}).listen(port, bind, () => {
  fs.mkdirSync(process.env.NODE_STUB_STATE, { recursive: true });
  fs.writeFileSync(path.join(process.env.NODE_STUB_STATE, 'server.pid'), String(process.pid));
});

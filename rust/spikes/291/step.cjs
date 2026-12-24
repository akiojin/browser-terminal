// What an agent CLI is asked to run, again and again, while its host is away
// (BT-008 FR-20): `node step.cjs <number>`. It prints the number that the next
// call has to be made with. That number comes from a file the test writes, so a
// call that has it was made up after the test wrote it.
'use strict';
const fs = require('fs');
const path = require('path');
const at = (name) => path.join(__dirname, name);
const read = (name) => { try { return fs.readFileSync(at(name), 'utf8').trim(); } catch (_) { return ''; } };

const started = Date.now();
const log = read('log').split('\n').filter(Boolean);
const count = log.length;
const bulk = count % 3 === 2 ? 2000 : 0;
fs.appendFileSync(at('log'), `${JSON.stringify({ arg: process.argv[2] || '', started, bulk, pid: process.pid, parent: process.ppid })}\n`);
for (let i = 0; i < bulk; i++) console.log(`bulk ${count} line ${i} ${'.'.repeat(60)}`);
setTimeout(() => {
  // (The number backwards: an answer that nobody typed.)
  const back = [...(process.argv[2] || '')].reverse().join('');
  console.log(read('stop') ? `stop ${back}` : `next ${read('nonce')}${count}`);
}, 3000);

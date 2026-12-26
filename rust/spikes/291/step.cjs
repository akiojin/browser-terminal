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
// While nobody serves, the test has to see who runs this: it stays until the
// test says so, for a while. (To list the processes can take seconds.)
const until = started + 20000;
const looked = () => {
  const watched = read('watch');
  if (!watched || !(process.argv[2] || '').startsWith(watched)) return true;
  return Date.now() > until || read('seen').split('\n').includes(String(process.pid));
};
// The test writes `here` every 5 s. Without it nobody will ever say stop, and
// every round spends of somebody's plan. (Nor is any run this long.)
const alone = () => {
  try { return Date.now() - fs.statSync(at('here')).mtimeMs > 60000 || count > 500; } catch (_) { return count > 500; }
};
const answer = () => {
  if (!looked()) return void setTimeout(answer, 50);
  // (The number backwards: an answer that nobody typed.)
  const back = [...(process.argv[2] || '')].reverse().join('');
  console.log(read('stop') || alone() ? `stop ${back}` : `next ${read('nonce')}${count}`);
};
setTimeout(answer, 1000);

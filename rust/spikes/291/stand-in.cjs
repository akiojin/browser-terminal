// Stands in for an agent CLI where there is none, to try the test itself
// (rust/tests/support/real_cli.rs). It counts for nothing in BT-008 FR-20.
'use strict';
const { spawnSync } = require('child_process');
const readline = require('readline');
const step = (number) => {
  console.log(`> node step.cjs ${number}`);
  const said = spawnSync(process.execPath, ['step.cjs', number], { encoding: 'utf8' }).stdout.trim().split('\n');
  console.log(said.length > 3 ? `${said[0]}\n… ${said.length - 2} lines …\n${said.at(-1)}` : said.join('\n'));
  return said.at(-1);
};
console.log('ready');
readline.createInterface({ input: process.stdin }).on('line', (line) => {
  if (line.trim() === '/exit') process.exit(0);
  const asked = /node step\.cjs (\S+)/.exec(line);
  if (!asked) return;
  let last = step(asked[1]);
  while (/repeat/.test(line) && last.startsWith('next ')) last = step(last.slice(5));
  console.log('ready');
});

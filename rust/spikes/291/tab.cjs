// Which settings of an agent CLI are there where this runs: `node tab.cjs`
// prints them, `node tab.cjs <file>` writes them beside this. A tab's shell
// reads its user's startup files, so it can have others than the test that
// opened it (BT-008 FR-20). Of all but the folder only the names are said:
// a value can be a key.
'use strict';
const fs = require('fs');
const path = require('path');

const names = Object.keys(process.env)
  .map((name) => name.toUpperCase())
  .filter((name) => /^(ANTHROPIC|CLAUDE|OPENAI|CODEX)/.test(name) && name !== 'CODEX_HOME')
  .filter((name, at, all) => all.indexOf(name) === at)
  .sort();
const said = JSON.stringify({ names, codex_home: process.env.CODEX_HOME || null });
const file = process.argv[2];
if (!file) {
  console.log(said);
} else {
  // (Whole, or not there.)
  const to = path.join(__dirname, path.basename(file));
  fs.writeFileSync(`${to}.new`, said);
  fs.renameSync(`${to}.new`, to);
}

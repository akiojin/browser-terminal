// Stands in for an agent CLI where there is none, to try the test itself
// (rust/tests/support/real_cli.rs). It counts for nothing in BT-008 FR-20.
// `full`: it keeps the whole screen to itself, draws only the rows that change
// and folds what is done, as Codex does.
'use strict';
const { spawn, spawnSync } = require('child_process');
const readline = require('readline');
const full = process.argv[2] === 'full';
const step = (number) => {
  console.log(`> node step.cjs ${number}`);
  const said = spawnSync(process.execPath, ['step.cjs', number], { encoding: 'utf8' }).stdout.trim().split('\n');
  console.log(said.length > 3 ? `${said[0]}\n… ${said.length - 2} lines …\n${said.at(-1)}` : said.join('\n'));
  return said.at(-1);
};
function plain() {
  console.log('ready');
  readline.createInterface({ input: process.stdin }).on('line', (line) => {
    if (line.trim() === '/exit') process.exit(0);
    const asked = /node step\.cjs (\S+)/.exec(line);
    if (!asked) return;
    let last = step(asked[1]);
    while (/repeat/.test(line) && last.startsWith('next ')) last = step(last.slice(5));
    console.log('ready');
  });
}
function whole() {
  const turns = [];
  let typed = '';
  let up = 0;
  let drawn = [];
  const screen = () => {
    const rows = [];
    const at = [];
    const put = (text, what) => { rows.push(text); at.push(what); };
    for (const turn of turns) {
      put(`> ${turn.asked}`);
      const { ran } = turn;
      // (Every second turn is folded as a whole, as one that ends with a text is.)
      const whole = turn.last && turns.indexOf(turn) % 2 === 1;
      if (whole) put(`${turn.shown ? '▾' : '▸'} Worked for 4s`, turn);
      if (whole && !turn.shown) { put('• Done.'); continue; }
      if (ran.length > 1) put(`${turn.open ? '▾' : '▸'} Ran ${ran.length} commands`, turn);
      if (ran.length && (turn.open || ran.length === 1)) for (const one of ran) put(`  ▸ Ran node step.cjs ${one}`);
      if (turn.now) put(`• Running node step.cjs ${turn.now}`);
      // (What the command said stays folded, as Codex can leave it.)
      if (turn.last) put('Worked');
    }
    const height = process.stdout.rows - 2;
    const from = Math.max(0, rows.length - height - up);
    return { rows: [...rows.slice(from, from + height), ...Array(Math.max(0, height - rows.length)).fill(''), '', `> ${typed}`], at: at.slice(from, from + height) };
  };
  const draw = () => {
    const { rows } = screen();
    const wide = process.stdout.columns - 1;
    let text = '';
    rows.forEach((row, y) => {
      const cut = row.slice(0, wide);
      if (drawn[y] !== cut) text += `\x1b[${y + 1};1H\x1b[2K${cut}`;
      drawn[y] = cut;
    });
    if (text) process.stdout.write(`\x1b[?2026h${text}\x1b[?2026l`);
  };
  const run = (turn, number) => {
    turn.now = number;
    draw();
    let said = '';
    const one = spawn(process.execPath, ['step.cjs', number], { stdio: ['ignore', 'pipe', 'inherit'] });
    one.stdout.on('data', (data) => { said += data; });
    one.on('close', () => {
      const last = said.trim().split('\n').at(-1);
      turn.ran.push(number);
      turn.now = null;
      if (/repeat/.test(turn.asked) && last.startsWith('next ')) run(turn, last.slice(5));
      else { turn.last = last; draw(); }
    });
  };
  const enter = () => {
    const line = typed;
    typed = '';
    up = 0;
    if (line.trim() === '/exit') { process.stdout.write('\x1b[?1006l\x1b[?1000l\x1b[?1049l'); process.exit(0); }
    const asked = /node step\.cjs (\S+)/.exec(line);
    if (!asked) return draw();
    const turn = { asked: line, ran: [], now: null, last: null, open: false };
    turns.push(turn);
    run(turn, asked[1]);
  };
  process.stdin.setRawMode(true);
  process.stdout.write('\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[2J');
  process.stdout.on('resize', () => { drawn = []; process.stdout.write('\x1b[2J'); draw(); });
  process.stdin.on('data', (data) => {
    const rest = data.toString().replace(/\x1b\[<(\d+);(\d+);(\d+)([Mm])/g, (_, button, x, y, how) => {
      if (button === '64') up += 3;
      if (button === '65') up = Math.max(0, up - 3);
      const turn = button === '0' && how === 'M' && screen().at[y - 1];
      if (turn) { if (screen().rows[y - 1].includes('Worked')) turn.shown = !turn.shown; else turn.open = !turn.open; }
      return '';
    });
    for (const key of rest) {
      if (key === '\r') enter();
      else if (key >= ' ') typed += key;
    }
    draw();
  });
  draw();
}
if (full) whole(); else plain();

// Check the completed controls, independently of the Rust test names and
// filters. Never substitute operator trials or retries for a missing cell.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const windows = process.argv[2] === 'Windows';
assert(windows || process.argv[2] === 'macOS');

const pending = new Set();
for (const layout of ['seat', 'area']) {
  for (const route of ['console', 'explorer', 'login', 'job', 'inside']) {
    for (const end of ['update', 'kill', 'tree']) {
      if (windows) pending.add([layout, route, end].join('/'));
    }
  }
}
if (!windows) {
  for (const cell of ['seat/inside/update', 'area/inside/kill', 'seat/login/kill',
                      'area/explorer/update', 'area/console/update', 'seat/console/kill']) {
    pending.add(cell);
  }
}

const runs = new Map();
function checkProcess(p) {
  assert(p && Number.isSafeInteger(p.pid) && p.pid > 0);
  assert.equal(typeof p.created, 'string');
  assert.match(p.created, /^[1-9]\d*$/);
}

for (const line of fs.readFileSync(0, 'utf8').split(/\r?\n/)) {
  const match = line.match(/\bBT291_(ROUTE_START|REQUEST|ROUTE) (\{.*\})$/);
  if (!match) continue;
  const [, kind, body] = match;
  // Windows creation times are wider than a JavaScript safe integer.
  const r = JSON.parse(body.replace(/"created":\s*(\d+)/g, '"created":"$1"'));
  assert(r.run && typeof r.run === 'string');
  if (kind === 'ROUTE_START') {
    assert.equal(r.source, 'control');
    assert.equal(typeof r.by_seat, 'boolean');
    assert(!runs.has(r.run), 'duplicate trial id');
    const cell = [r.by_seat ? 'seat' : 'area', r.route, r.end].join('/');
    assert(pending.delete(cell), 'duplicate or unexpected route');
    runs.set(r.run, {start:r, requests:[], done:false});
    continue;
  }
  const trial = runs.get(r.run);
  assert(trial && !trial.done, 'orphan or repeated observation');
  if (kind === 'REQUEST') {
    checkProcess(r.outer);
    checkProcess(r.shell);
    assert(r.session && typeof r.session === 'string');
    trial.requests.push(r);
    continue;
  }
  for (const key of ['source', 'by_seat', 'route', 'end']) {
    assert.equal(r[key], trial.start[key]);
  }
  const gui = ['login', 'explorer'].includes(r.route);
  const via = gui ? 'driver-no-args' : 'driver-console';
  const update = r.end === 'update';
  const job = r.route === 'job';
  const inside = r.route === 'inside';
  checkProcess(r.old);
  checkProcess(r.new);
  assert.notDeepEqual(r.old, r.new);
  assert.deepEqual(r.initial.process, r.old);
  assert.deepEqual(r.successor.process, r.new);
  assert.equal(r.initial.via, job ? 'job-wrapper' : via);
  assert.equal(r.successor.via, update ? 'updater-relay' : via);
  assert.equal(r.initial.test_job, job ? true : null);
  assert.equal(r.successor.test_job, job ? false : null);
  assert.equal(r.phase, update ? 'handover' : inside ? 'quiescing' : 'serving');
  assert.equal(r.continued, 2);
  assert.equal(r.away_samples, 2);
  assert.deepEqual(trial.requests.map(v => v.phase), inside ? ['before', 'away', 'after'] : []);
  for (const v of trial.requests) {
    for (const key of ['session', 'outer', 'shell']) assert.deepEqual(v[key], trial.requests[0][key]);
    assert.equal(v.answered, v.phase === 'after');
  }
  trial.done = true;
}
assert.equal(pending.size, 0, 'missing controls: ' + [...pending].join(', '));
assert([...runs.values()].every(t => t.done), 'a started control did not finish');
console.log('BT291_CONTROLS ' + JSON.stringify({platform:process.argv[2], completed:runs.size}));

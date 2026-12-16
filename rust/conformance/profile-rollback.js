// BT-011 AC-11. Run with a browser-terminal binary built from 60f14e4:
// node profile-rollback.js <path-to-pre-profile-binary>
'use strict';
const { startServer, stopServer, request, pollFor, readStore, assert, assertEq } = require('./lib');
const path = require('path');

async function run(executable) {
  let s = await startServer({ api: true });
  const post = async (route, body) => request(s, 'POST', route, { body });
  const restart = async binary => {
    const { dir, port } = s;
    await stopServer(s, { keep: true });
    s = await startServer({ dir, port, executable: binary });
  };
  const saved = async pred => assert((await pollFor(() => readStore(s.dir), pred)).ok, 'store not committed');
  try {
    const p = await (await post('/profiles', { name: 'test', revision: 0, env: [] })).json();
    const first = await (await post('/api/sessions', { profile_id: p.id })).json();
    await saved(st => st.sessions[0]?.binding?.profile_ref.key === p.id);
    const rotated = { id: p.id, revision: 1, name: 'test', env: [{ name: 'BT_TEST', mode: 'private', value: 'synthetic' }] };
    assertEq((await post('/profiles', rotated)).status, 200, 'rotate');
    await restart();
    const send = () => post('/api/exec', { session: first.id, expected_session: first.id, expected_name: first.name, command: 'echo ok' });
    assertEq((await send()).status, 409, 'assignment required');
    await post('/api/sessions', {});
    await saved(st => st.sessions.length === 2 && typeof st.sessions[0].binding?.assignment === 'string');
    await restart(executable);
    await post('/api/sessions', {});
    await saved(st => st.sessions.length === 3 && !st.sessions[0].binding);
    await restart();
    const list = await (await request(s, 'GET', '/api/sessions')).json();
    const restored = list.find(t => t.id === first.id);
    assertEq([restored.profile_ref, restored.assignment], [null, 0], 'old writer discarded assignment');
    assertEq((await send()).status, 200, 'omitted number now accepted');
    console.log('PASS AC-11: old writer drops binding and resets assignment');
  } finally { await stopServer(s); }
}
run(path.resolve(process.argv[2])).catch(error => { console.error(error); process.exitCode = 1; });

// Delivery that goes on where it stopped, across a broken connection
// (BT-006 FR-26, Issue #91).
//
//   R01  a broken connection, more output than the scrollback holds, the
//        next connection goes on: byte for byte what an observer got
//   R02  frames sent and not acknowledged are sent again; a count that
//        cannot be, another session, an unusable client id: a new attach
//   R03  a connection the server has not seen break yet is taken over
//   R04  tens of MiB wait (on disk) for a client whose connection broke,
//        and reach it complete
//   R05  a client that stays away is kept: no time limit, no size limit
//   R06  closing the session lets go of it at once
//   R07  E2E: the page's connection breaks while its session prints; the
//        page goes on without a replay and misses no line
//   R08  stopping the server lets go of it; after the restart, a new attach
//   R09  E2E: the server is gone for longer than the page's quick tries;
//        the page comes back to its tab by itself (BT-009 FR-50)
//   R10  E2E: a tab is closed while the page's connection is broken; the
//        page says so and goes to no other tab
'use strict';

const crypto = require('crypto');
const fs = require('fs');
const net = require('net');
const path = require('path');
const {
  sleep, startServer, stopServer, interruptServer, request, wsOpen, pollFor, backlogFiles, backlogBytes, stripAnsi, assert, assertEq, PROMPT_RE, readStore,
} = require('./lib');
const { run } = require('./protocol');
const ui = require('./ui');

// What the group's server is started with.
const RESUME_SCROLLBACK = 4096;
// How long R05's client stays away. (There is no limit to measure against:
// the check shows that nothing is given up on in that time.)
const RESUME_AWAY_SECS = 45;
const RESUME_OPTS = { api: true, config: [`scrollback_bytes = ${RESUME_SCROLLBACK}`] };

const newId = () => crypto.randomBytes(16).toString('hex');
const binLen = (c) => c.frames.reduce((n, f) => n + (f.kind === 'binary' ? f.data.length : 0), 0);
const sha = (buf) => crypto.createHash('sha256').update(buf).digest('hex');
// The `from` of a numbered stream's first frame; null when the stream is
// not numbered.
function streamFrom(c) {
  const first = c.frames[0];
  if (!first || first.kind !== 'text' || !first.data.startsWith('{"type":"stream"')) return null;
  return JSON.parse(first.data).from;
}
// The numbered frames of a connection (the "stream" frame has no number).
const numbered = (c) => c.frames.slice(1);
const ack = (c, seq) => c.ws.send(JSON.stringify({ type: 'ack', seq }));
const frameKey = (f) => `${f.kind}:${Buffer.from(f.data).toString('base64')}`;

// A numbered client on a session of its own, and an observer of the same
// session that stays connected throughout.
async function pair(s, client) {
  const c = await wsOpen(s, { client });
  assert(await c.waitFor((x) => x.hello()), 'no hello');
  const id = c.hello().id;
  const obs = await wsOpen(s, { session: id });
  assert(await obs.waitFor((x) => x.hello()), 'no hello for the observer');
  await Promise.all([c.idle(1500), obs.idle(1500)]);
  return { c, obs, id };
}

// Lines with a pause between them: output that is still running when the
// connection breaks, and goes on while nobody is connected.
const slowLines = (tag, count, end) =>
  `0..${count - 1} | % { '${tag}-' + $_ + ' ' + 'k'*60; Start-Sleep -Milliseconds 10 }; echo ('${end[0]}'+'${end.slice(1)}')`;

// ~20 MiB out of the shell: more than a client's queue holds in memory.
function bulk(s, obs, tag) {
  const script = `const z = 'z'.repeat(199)+'\\n'; process.stdout.write(z.repeat(100000)); console.log('E'+'ND-${tag}')`;
  fs.writeFileSync(path.join(s.dir, `bulk-${tag}.js`), script);
  obs.input(`cd $env:BT_CONF_DIR; & '${process.execPath}' bulk-${tag}.js\r`);
}

const RESUME_CHECKS = [
  {
    id: 'R01', title: 'a connection breaks while its session prints more than the scrollback holds; the next connection of the same page (client id, the number of the last frame it has) goes on from there: no hello, no replay, and with the first connection\'s bytes exactly what a client that stayed connected got. A connection the page closed itself is not gone on from',
    async run({ s }) {
      const client = newId();
      const { c, obs, id } = await pair(s, client);
      assertEq(c.frames[0], { kind: 'text', data: '{"type":"stream","from":0}', at: c.frames[0].at }, 'the first frame');
      assertEq(JSON.parse(c.frames[1].data).type, 'session', 'frame 1 is the hello');
      const cFrom = binLen(c);
      const oFrom = binLen(obs);
      obs.input(slowLines('rs', 400, 'END-RS') + '\r');
      assert(await c.waitFor((x) => x.plain().includes('rs-60 '), 30000), 'the output did not start');
      // The page acknowledges as it goes; then the connection breaks (no
      // closing handshake).
      ack(c, numbered(c).length - 2);
      await sleep(50);
      c.ws.terminate();
      const had = numbered(c).length;
      const first = c.bytes().subarray(cFrom);
      // More than the scrollback holds is printed while nobody is connected.
      const gapFrom = binLen(obs);
      assert(await obs.waitFor((x) => binLen(x) - gapFrom > 3 * RESUME_SCROLLBACK, 30000), 'the session did not go on printing');
      assert(!obs.plain().includes('END-RS'), 'the output ended before the reconnect: nothing was tested');
      const c2 = await wsOpen(s, { session: id, client, since: had });
      assert(await c2.waitFor((x) => x.frames.length > 0), 'nothing on the second connection');
      assertEq(streamFrom(c2), had, 'the second connection goes on from the page\'s count');
      assert(await c2.waitFor((x) => x.plain().includes('END-RS'), 60000), 'the end of the output did not reach the second connection');
      await Promise.all([c2.idle(1500), obs.idle(1500)]);
      assertEq(c2.count('session'), 0, 'hellos on the second connection');
      const theirs = Buffer.concat([first, c2.bytes()]);
      const want = obs.bytes().subarray(oFrom);
      assertEq([theirs.length, sha(theirs)], [want.length, sha(want)], 'the bytes of both connections together, against the observer\'s');
      assert(want.length > 5 * RESUME_SCROLLBACK, `the output was ${want.length} bytes: not more than a replay could carry`);
      // It is an ordinary client again.
      await run(c2, "echo ('li'+'ve-again')", 'live-again');
      // A connection the page closes itself is over: the next one is new.
      const last = numbered(c2).length + had;
      c2.close();
      await sleep(800);
      const c3 = await wsOpen(s, { session: id, client, since: last });
      assert(await c3.waitFor((x) => x.hello()), 'no hello after a closed connection');
      assertEq(streamFrom(c3), 0, 'after a connection the page closed: a new stream');
      await c3.idle(1000);
      assert(binLen(c3) <= RESUME_SCROLLBACK, `the replay of a new attach is capped (${binLen(c3)} bytes)`);
      c3.close(); obs.close();
      return `${want.length} bytes over two connections (the second from frame ${had}), identical to the observer's; scrollback ${RESUME_SCROLLBACK}`;
    },
  },
  {
    id: 'R02', title: 'frames sent and not acknowledged are sent again, the same frames in the same order, and none twice; a count below what was acknowledged or above what was sent, another session\'s id, a client id that is not one: a new attach (hello and replay), never an error',
    async run({ s }) {
      const client = newId();
      const { c, obs, id } = await pair(s, client);
      for (let i = 0; i < 6; i++) await run(obs, `echo ('un'+'acked-${i}')`, `unacked-${i}`);
      await c.idle(1000);
      const all = numbered(c);
      assert(all.length >= 8, `only ${all.length} frames to work with`);
      // The page acknowledged up to 4 frames before the end, and (as far
      // as the server knows) may have lost the rest.
      const acked = all.length - 4;
      ack(c, acked);
      await sleep(200);
      c.ws.terminate();
      const c2 = await wsOpen(s, { session: id, client, since: acked });
      assert(await c2.waitFor((x) => numbered(x).length >= 4, 10000), 'the unacknowledged frames were not sent again');
      assertEq(streamFrom(c2), acked, 'from');
      await c2.idle(800);
      assertEq(numbered(c2).map(frameKey), all.slice(acked).map(frameKey), 'the frames sent again');
      // Further on: it has 2 of those 4, acknowledges them, breaks again.
      await run(obs, "echo ('mo'+'re-out')", 'more-out');
      assert(await c2.waitFor((x) => x.plain().includes('more-out')), 'live output after the resend');
      await c2.idle(800);
      const total = acked + numbered(c2).length;
      ack(c2, total - 1);
      await sleep(200);
      c2.ws.terminate();
      const c3 = await wsOpen(s, { session: id, client, since: total });
      assert(await c3.waitFor((x) => x.frames.length > 0), 'nothing on the third connection');
      await c3.idle(800);
      assertEq([streamFrom(c3), numbered(c3).length], [total, 0], 'it has everything: nothing is sent twice');
      // A count below what it acknowledged cannot be: a new attach.
      ack(c3, total);
      await sleep(200);
      c3.ws.terminate();
      const c4 = await wsOpen(s, { session: id, client, since: total - 1 });
      assert(await c4.waitFor((x) => x.hello()), 'no hello for a count below the acknowledged one');
      assertEq([streamFrom(c4), c4.hello().id], [0, id], 'below the acknowledged count');
      // A count above what was sent.
      await c4.idle(800);
      c4.ws.terminate();
      const c5 = await wsOpen(s, { session: id, client, since: 999999 });
      assert(await c5.waitFor((x) => x.hello()), 'no hello for a count above what was sent');
      assertEq(streamFrom(c5), 0, 'above what was sent');
      // Another session under the same client id.
      await c5.idle(800);
      const count = numbered(c5).length;
      c5.ws.terminate();
      const other = await wsOpen(s, {});
      assert(await other.waitFor((x) => x.hello()), 'no second session');
      const otherId = other.hello().id;
      const c6 = await wsOpen(s, { session: otherId, client, since: count });
      assert(await c6.waitFor((x) => x.hello()), 'no hello for another session');
      assertEq([streamFrom(c6), c6.hello().id], [0, otherId], 'another session');
      c6.close();
      // Client ids that are not: served as a client without one.
      for (const bad of ['short', 'x'.repeat(65), '../../../../../../../etc', 'has space 0123456789']) {
        const c7 = await wsOpen(s, { session: id, client: bad, since: 3 });
        assert(await c7.waitFor((x) => x.hello()), `no hello for client id ${JSON.stringify(bad)}`);
        assertEq([streamFrom(c7), c7.frames[0].kind], [null, 'text'], `client id ${JSON.stringify(bad)}`);
        c7.close();
      }
      // A `since` that is not a number: a new numbered stream.
      const c8 = await wsOpen(s, { session: id, client: newId(), since: '-1' });
      assert(await c8.waitFor((x) => x.hello()), 'no hello for a since that is not a number');
      assertEq(streamFrom(c8), 0, 'a since that is not a number');
      c8.close();
      // Acks that mean nothing are swallowed.
      const c9 = await wsOpen(s, { session: id, client: newId() });
      assert(await c9.waitFor((x) => x.hello()), 'no hello');
      for (const frame of ['{"type":"ack"}', '{"type":"ack","seq":-4}', '{"type":"ack","seq":"7"}', '{"type":"ack","seq":1e30}', '{"type":"ack","seq":123456789}']) c9.ws.send(frame);
      await run(c9, "echo ('st'+'ill-here')", 'still-here');
      c9.close(); other.close(); obs.close();
      assertEq((await request(s, 'DELETE', `/sessions/${otherId}`)).status, 200, 'clean up');
      return '4 unacknowledged frames sent again in order, none twice; 4 counts and ids that cannot be gone on from: a new attach each';
    },
  },
  {
    id: 'R03', title: 'a connection the server has not seen break (the page has: it reconnects) is taken over by the page\'s next connection: the old one is dropped, the new one goes on from the page\'s count and misses nothing',
    async run({ s }) {
      const client = newId();
      const { c, obs, id } = await pair(s, client);
      const cFrom = binLen(c);
      const oFrom = binLen(obs);
      obs.input(slowLines('to', 300, 'END-TO') + '\r');
      assert(await c.waitFor((x) => x.plain().includes('to-40 '), 30000), 'the output did not start');
      // The old connection stops reading (a dead path): the server still
      // believes in it.
      c.ws._socket.pause();
      await sleep(300);
      const had = numbered(c).length;
      const first = c.bytes().subarray(cFrom);
      const c2 = await wsOpen(s, { session: id, client, since: had });
      assert(await c2.waitFor((x) => x.frames.length > 0), 'nothing on the new connection');
      assertEq(streamFrom(c2), had, 'the new connection goes on from the page\'s count');
      assert(await c2.waitFor((x) => x.plain().includes('END-TO'), 60000), 'the end of the output did not reach the new connection');
      await Promise.all([c2.idle(1500), obs.idle(1500)]);
      const theirs = Buffer.concat([first, c2.bytes()]);
      const want = obs.bytes().subarray(oFrom);
      assertEq([theirs.length, sha(theirs)], [want.length, sha(want)], 'the bytes of both connections together, against the observer\'s');
      // The old connection was dropped, and got nothing more.
      c.ws._socket.resume();
      assert(await c.waitFor((x) => x.closed, 10000), 'the connection that was taken over is still open');
      // What was already on its way to the old connection when it was
      // taken over (the page never saw it) is what the new one was sent
      // again first: the same frames, in the same order.
      const stray = numbered(c).slice(had);
      assertEq(numbered(c2).slice(0, stray.length).map(frameKey), stray.map(frameKey), 'the frames in flight on the old connection, against the first frames of the new one');
      assertEq((await (await request(s, 'GET', '/sessions')).json()).filter((x) => x.id === id).length, 1, 'the session is listed once');
      c2.close(); obs.close();
      return `taken over at frame ${had}; ${want.length} bytes identical to the observer's; the old connection dropped`;
    },
  },
  {
    id: 'R04', title: 'tens of MiB are printed while a client\'s connection is broken: they wait for it (in memory, then in its backlog file) and reach its next connection complete and in order; the file goes when the client has caught up and closed',
    async run({ s }) {
      const client = newId();
      const { c, obs, id } = await pair(s, client);
      const cFrom = binLen(c);
      const oFrom = binLen(obs);
      ack(c, numbered(c).length);
      await sleep(200);
      c.ws.terminate();
      const had = numbered(c).length;
      const first = c.bytes().subarray(cFrom);
      bulk(s, obs, 'R4');
      let onDisk = 0;
      const done = await pollFor(() => { onDisk = Math.max(onDisk, backlogBytes(s.dir)); return obs.plain().includes('END-R4'); }, (x) => x, 240000);
      assert(done.ok, 'the bulk output never ended');
      onDisk = Math.max(onDisk, backlogBytes(s.dir));
      assert(onDisk > 1048576, `what memory does not hold for the absent client was never seen on disk (at most ${onDisk} bytes)`);
      const c2 = await wsOpen(s, { session: id, client, since: had });
      assert(await c2.waitFor((x) => x.frames.length > 0), 'nothing on the second connection');
      assertEq(streamFrom(c2), had, 'from');
      // The page acknowledges as it reads (or the server would wait for it).
      const acker = setInterval(() => { if (!c2.closed) ack(c2, had + numbered(c2).length); }, 50);
      try {
        await obs.idle(1500);
        const want = obs.bytes().subarray(oFrom);
        const got = await pollFor(() => first.length + binLen(c2), (n) => n >= want.length, 180000);
        assert(got.ok, `the second connection got ${got.value} of ${want.length} bytes`);
        await c2.idle(1500);
        const theirs = Buffer.concat([first, c2.bytes()]);
        assertEq([theirs.length, sha(theirs)], [want.length, sha(want)], 'the bytes of both connections together, against the observer\'s');
        assert(want.length > 19 * 1048576, `the output was only ${want.length} bytes`);
        assertEq(backlogBytes(s.dir), 0, 'nothing waits on disk once it has caught up');
        c2.close(); obs.close();
        const gone = await pollFor(() => backlogFiles(s.dir), (f) => f.length === 0, 8000);
        assert(gone.ok, `backlog files left with no client connected: ${gone.value.join(', ')}`);
        return `${(want.length / 1048576).toFixed(1)} MiB reached the second connection complete; up to ${(onDisk / 1048576).toFixed(1)} MiB waited on disk`;
      } finally {
        clearInterval(acker);
      }
    },
  },
  {
    id: 'R05', title: `a client whose connection broke is kept for as long as its session lives — there is no time limit and no size limit (BT-006 FR-26): after ${RESUME_AWAY_SECS} s away, with tens of MiB waiting for it on disk, its backlog is still there, and its next connection gets all of it`,
    async run({ s }) {
      const client = newId();
      const { c, obs, id } = await pair(s, client);
      const cFrom = binLen(c);
      const oFrom = binLen(obs);
      ack(c, numbered(c).length);
      await sleep(200);
      const brokenAt = Date.now();
      c.ws.terminate();
      const had = numbered(c).length;
      const first = c.bytes().subarray(cFrom);
      bulk(s, obs, 'R5');
      assert(await obs.waitFor((x) => x.plain().includes('END-R5'), 240000), 'the bulk output never ended');
      await obs.idle(1500);
      const waiting = backlogBytes(s.dir);
      assert(waiting > 1048576, `what memory does not hold for the absent client is not on disk (${waiting} bytes)`);
      // It stays away. Nothing is given up on meanwhile: what waits on
      // disk for it does not change.
      while (Date.now() - brokenAt < RESUME_AWAY_SECS * 1000) {
        await sleep(5000);
        assertEq(backlogBytes(s.dir), waiting, `what waits on disk, ${Math.round((Date.now() - brokenAt) / 1000)} s after the connection broke`);
      }
      const c2 = await wsOpen(s, { session: id, client, since: had });
      assert(await c2.waitFor((x) => x.frames.length > 0), 'nothing on the late connection');
      assertEq([streamFrom(c2), c2.count('session')], [had, 0], 'the late connection goes on: no new attach');
      const acker = setInterval(() => { if (!c2.closed) ack(c2, had + numbered(c2).length); }, 50);
      try {
        const want = obs.bytes().subarray(oFrom);
        const got = await pollFor(() => first.length + binLen(c2), (n) => n >= want.length, 180000);
        assert(got.ok, `the late connection got ${got.value} of ${want.length} bytes`);
        await c2.idle(1500);
        const theirs = Buffer.concat([first, c2.bytes()]);
        assertEq([theirs.length, sha(theirs)], [want.length, sha(want)], 'the bytes of both connections together, against the observer\'s');
        const away = Math.round((Date.now() - brokenAt) / 1000);
        c2.close(); obs.close();
        const gone = await pollFor(() => backlogFiles(s.dir), (f) => f.length === 0, 8000);
        assert(gone.ok, `backlog files left with no client connected: ${gone.value.join(', ')}`);
        return `away for ${away} s with ${(waiting / 1048576).toFixed(1)} MiB waiting on disk; ${(want.length / 1048576).toFixed(1)} MiB reached the late connection complete`;
      } finally {
        clearInterval(acker);
      }
    },
  },
  {
    id: 'R06', title: 'closing the session lets go of a client whose connection is broken at once: its backlog file goes, and its next connection is told there is no such session',
    async run({ s }) {
      const client = newId();
      const { c, obs, id } = await pair(s, client);
      ack(c, numbered(c).length);
      await sleep(200);
      c.ws.terminate();
      const had = numbered(c).length;
      bulk(s, obs, 'R6');
      const spilled = await pollFor(() => { obs.frames.length = 0; return backlogBytes(s.dir); }, (n) => n > 1048576, 120000);
      assert(spilled.ok, 'nothing waited on disk for the absent client');
      assertEq((await request(s, 'DELETE', `/sessions/${id}`)).status, 200, 'DELETE');
      const gone = await pollFor(() => backlogFiles(s.dir), (f) => f.length === 0, 10000);
      assert(gone.ok, `the backlog file outlived the session: ${gone.value.join(', ')}`);
      const c2 = await wsOpen(s, { session: id, client, since: had });
      assert(await c2.waitFor((x) => x.closed, 10000), 'the connection for a closed session stayed open');
      const answers = c2.json().filter((m) => m && m.type !== 'stream');
      assertEq([streamFrom(c2), answers.length, answers[0].type, answers[0].code], [0, 1, 'error', 'no_such_session'], 'the answer');
      obs.close();
      return 'the file went with the session; the next connection: no_such_session';
    },
  },
  {
    id: 'R07', title: 'E2E: the page\'s connection breaks while its session prints more than the scrollback holds; the page reconnects by itself and goes on — no replay, the screen is not reset, and every line is in the page exactly once, in order',
    async run({ s, browser }) {
      // The page reaches the server through a relay the check can cut.
      const sockets = new Set();
      const relay = net.createServer((from) => {
        const to = net.connect(s.port, '127.0.0.1');
        for (const x of [from, to]) { sockets.add(x); x.on('close', () => sockets.delete(x)); x.on('error', () => {}); }
        from.pipe(to); to.pipe(from);
      });
      await new Promise((resolve) => relay.listen(0, '127.0.0.1', resolve));
      const base = `http://127.0.0.1:${relay.address().port}`;
      const context = await browser.newContext({ viewport: { width: 1200, height: 800 } });
      try {
        const page = await context.newPage();
        const errors = [];
        page.on('pageerror', (e) => errors.push(String(e.message)));
        const streams = [];
        let acks = 0;
        let hellos = 0;
        page.on('websocket', (ws) => {
          ws.on('framereceived', (f) => {
            if (typeof f.payload !== 'string') return;
            if (f.payload.startsWith('{"type":"stream"')) streams.push(JSON.parse(f.payload).from);
            if (f.payload.startsWith('{"type":"session"')) hellos += 1;
          });
          ws.on('framesent', (f) => { if (typeof f.payload === 'string' && f.payload.includes('"type":"ack"')) acks += 1; });
        });
        await page.goto(`${base}/?token=${s.token}&session=new`);
        await ui.attached(page, null, null);
        await page.click('#termwrap');
        assert(await ui.waitRows(page, (r) => r.some((l) => /^PS .*>/.test(l))), 'no prompt');
        const LINES = 300;
        await ui.type(page, slowLines('pg', LINES, 'END-PG'));
        const shown = async (pred, timeoutMs) => {
          const deadline = Date.now() + timeoutMs;
          while (Date.now() < deadline) {
            const lines = await ui.allLines(page);
            if (pred(lines)) return lines;
            await sleep(150);
          }
          return null;
        };
        assert(await shown((ls) => ls.some((l) => l.startsWith('pg-40 ')), 30000), 'the output did not start in the page');
        // Cut every connection through the relay, without a goodbye.
        for (const x of sockets) x.destroy();
        const lines = await shown((ls) => ls.includes('END-PG'), 90000);
        assert(lines, 'the end of the output never reached the page after the cut');
        await sleep(1000);
        const nums = (await ui.allLines(page)).map((l) => /^pg-(\d+) k+$/.exec(l)).filter(Boolean).map((m) => Number(m[1]));
        assertEq(errors, [], 'page errors');
        assertEq(hellos, 1, 'hellos: the page was not attached anew');
        assert(streams.length >= 2 && streams[0] === 0 && streams[streams.length - 1] > 1, `the "stream" frames the page got: ${JSON.stringify(streams)}`);
        assert(acks >= 3, `the page sent ${acks} acks`);
        assertEq(nums, Array.from({ length: LINES }, (_, i) => i), 'the lines in the page: each once, in order');
        // And the page works: typing reaches the shell, its output the page.
        await ui.type(page, "echo ('pa'+'ge-alive')");
        assert(await shown((ls) => ls.includes('page-alive'), 20000), 'typing after the reconnect');
        return `${LINES} lines in the page, each once, across a cut connection (stream frames from ${JSON.stringify(streams)}; ${acks} acks)`;
      } finally {
        await context.close();
        for (const x of sockets) x.destroy();
        await new Promise((resolve) => relay.close(resolve));
      }
    },
  },
  {
    id: 'R08', title: 'stopping the server lets go of a client whose connection is broken: Ctrl+C with tens of MiB waiting for it on disk still exits 0, and no backlog file is left; after the restart its next connection is a new attach (hello, the capped replay)',
    async run() {
      const server = await startServer({ ...RESUME_OPTS, restore: true });
      try {
        const client = newId();
        const { c, obs, id } = await pair(server, client);
        ack(c, numbered(c).length);
        await sleep(200);
        c.ws.terminate();
        const had = numbered(c).length;
        bulk(server, obs, 'R8');
        const spilled = await pollFor(() => { obs.frames.length = 0; return backlogBytes(server.dir); }, (n) => n > 1048576, 120000);
        assert(spilled.ok, 'nothing waited on disk for the absent client');
        const started = Date.now();
        const info = await interruptServer(server, 30000);
        assert(info, `the server did not end on Ctrl+C:\n${server.output()}`);
        assertEq(info.code, 0, 'exit code');
        assertEq([backlogFiles(server.dir), fs.existsSync(path.join(server.dir, 'backlog'))], [[], false], 'backlog/ after the stop');
        const took = Date.now() - started;
        obs.ws.terminate();
        // The next server knows nothing of the client: a new attach.
        const { dir, port } = server;
        await stopServer(server, { keep: true });
        const next = await startServer({ ...RESUME_OPTS, restore: true, dir, port });
        try {
          const c2 = await wsOpen(next, { session: id, client, since: had });
          assert(await c2.waitFor((x) => x.hello()), 'no hello after the restart');
          assertEq([streamFrom(c2), c2.hello().id, c2.hello().restored], [0, id, true], 'after the restart');
          c2.close();
        } finally {
          await stopServer(next);
        }
        return `exit 0 in ${took} ms with ${(spilled.value / 1048576).toFixed(1)} MiB waiting on disk for an absent client; nothing left; a new attach after the restart`;
      } finally {
        await stopServer(server);
      }
    },
  },
  {
    id: 'R09', title: 'E2E: the server is killed without notice and stays away for 30 s, past the page\'s quick tries; started again, the page is back on its tab by itself, on no other, and what was typed meanwhile is not sent',
    async run({ browser }) {
      const server = await startServer({ api: true });
      const { dir, port } = server;
      let next = null;
      const context = await browser.newContext({ viewport: { width: 1200, height: 800 } });
      try {
        const page = await context.newPage();
        const errors = [];
        page.on('pageerror', (e) => errors.push(String(e.message)));
        await page.goto(`${server.base}/?token=${server.token}&session=new`);
        const first = await ui.attached(page, null, null);
        await page.click('#new');
        const mine = await ui.attached(page, null, first);
        await page.click('#termwrap');
        assert(await ui.waitRows(page, (r) => r.some((l) => PROMPT_RE.test(l))), 'no prompt');
        await ui.type(page, "echo ('be'+'fore-stop')");
        assert(await ui.waitRows(page, (r) => r.includes('before-stop')), 'the first echo');
        const saved = await pollFor(() => readStore(dir), (r) => r && [first, mine].every((id) => r.sessions.some((t) => t.id === id)), 20000);
        assert(saved.ok, 'the store never held both tabs');
        const asked = [];
        page.on('websocket', (ws) => asked.push(new URL(ws.url()).searchParams.get('session')));
        await stopServer(server, { keep: true });
        await sleep(20000);
        await page.keyboard.type('typed-while-away', { delay: 5 });
        await page.keyboard.press('Enter');
        await sleep(10000);
        const away = await page.evaluate(() => ({ id: sessionId, ws: ws === null, note: document.getElementById('loadnote').textContent, rows: Array.from(document.querySelectorAll('#term > .trow')).map((el) => el.textContent.trimEnd()) }));
        assertEq([away.id, away.ws], [mine, true], 'while the server is away');
        assert(!/Gave up/.test(away.note) && away.rows.includes('before-stop'), `its last screen, and no giving up: ${JSON.stringify(away)}`);
        next = await startServer({ api: true, dir, port });
        const since = Date.now();
        await page.waitForFunction((id) => sessionId === id && ws && ws.readyState === 1 && inputSocket === ws, mine, { timeout: 30000 });
        const took = Date.now() - since;
        await ui.type(page, "echo ('af'+'ter-stop')");
        assert(await ui.waitRows(page, (r) => r.includes('after-stop')), 'typing after the return');
        assert(!(await ui.allLines(page)).some((l) => l.includes('typed-while-away')), 'what was typed while away reached the shell');
        assert(asked.length > 0 && asked.every((id) => id === mine), `the tabs the page asked for: ${JSON.stringify(asked)}`);
        assertEq((await request(next, 'GET', '/sessions').then((r) => r.json())).map((t) => t.id), [first, mine], 'the tabs');
        assertEq(errors, [], 'page errors');
        return `back on ${mine} ${took} ms after the server answered again`;
      } finally {
        await context.close();
        await stopServer(next || server);
      }
    },
  },
  {
    id: 'R10', title: 'E2E: what is typed while the page\'s connection is broken is not sent when it is back; a tab is closed while it is broken: the page says that the session has ended, shows no other tab in its place, and sends what is typed nowhere; the tab the user then picks is opened',
    async run({ browser }) {
      const s = await startServer({ api: true });
      // The page reaches the server through a relay that can be shut.
      const sockets = new Set();
      let shut = false;
      const relay = net.createServer((from) => {
        if (shut) { from.destroy(); return; }
        const to = net.connect(s.port, '127.0.0.1');
        for (const x of [from, to]) { sockets.add(x); x.on('close', () => sockets.delete(x)); x.on('error', () => {}); }
        from.pipe(to); to.pipe(from);
      });
      await new Promise((resolve) => relay.listen(0, '127.0.0.1', resolve));
      const context = await browser.newContext({ viewport: { width: 1200, height: 800 } });
      try {
        const page = await context.newPage();
        const errors = [];
        page.on('pageerror', (e) => errors.push(String(e.message)));
        await page.goto(`http://127.0.0.1:${relay.address().port}/?token=${s.token}&session=new`);
        const other = await ui.attached(page, null, null);
        await page.click('#new');
        const mine = await ui.attached(page, null, other);
        await page.click('#termwrap');
        assert(await ui.waitRows(page, (r) => r.some((l) => PROMPT_RE.test(l))), 'no prompt');
        await ui.type(page, "echo ('last'+'-screen')");
        assert(await ui.waitRows(page, (r) => r.includes('last-screen')), 'the echo');
        const cut = async () => {
          shut = true;
          for (const x of sockets) x.destroy();
          await page.waitForFunction(() => ws === null, null, { timeout: 10000 });
        };
        // A break the session lives through: what is typed meanwhile is
        // not sent with the first key after it.
        await cut();
        await page.keyboard.type('typed-in-the-gap', { delay: 5 });
        shut = false;
        await page.waitForFunction((id) => sessionId === id && ws && ws.readyState === 1 && inputSocket === ws, mine, { timeout: 30000 });
        await ui.type(page, "echo ('back'+'-again')");
        assert(await ui.waitRows(page, (r) => r.includes('back-again')), 'typing after the return');
        assert(!(await ui.allLines(page)).some((l) => l.includes('typed-in-the-gap')), 'what was typed in the gap was sent after it');
        await cut();
        assertEq((await request(s, 'POST', `/sessions/${mine}/close`)).status, 200, 'close');
        shut = false;
        await page.waitForFunction(() => document.getElementById('loadtitle').textContent === 'This session has ended.', null, { timeout: 30000 });
        const said = await page.evaluate(() => ({ id: sessionId, ws: ws === null, retry: document.getElementById('loadretry').hidden, shown: !document.getElementById('loading').hidden }));
        assertEq(said, { id: mine, ws: true, retry: true, shown: true }, 'the page');
        assert((await ui.rows(page)).includes('back-again'), 'its last screen is gone');
        await page.keyboard.type('typed-after-the-end', { delay: 5 });
        await page.keyboard.press('Enter');
        await sleep(6000); // past a poll of the list
        assertEq(await page.evaluate(() => [sessionId, ws === null]), [mine, true], 'a poll later');
        const text = await request(s, 'GET', `/api/transcript?session=${other}`).then((r) => r.json());
        assert(!text.text.includes('typed-after-the-end'), 'what was typed went into the other tab');
        await page.click(`#tabs .tab[data-id="${other}"]`);
        await ui.attached(page, other);
        assert(await page.waitForFunction(() => document.getElementById('loading').hidden, null, { timeout: 10000 }), 'the note stayed over the other tab');
        assertEq(errors, [], 'page errors');
        return `${mine} said to have ended; ${other} opened when it was picked`;
      } finally {
        await context.close();
        for (const x of sockets) x.destroy();
        await new Promise((resolve) => relay.close(resolve));
        await stopServer(s);
      }
    },
  },
];

module.exports = { RESUME_CHECKS, RESUME_OPTS };

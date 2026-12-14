// Heavy checks (BT-008 AT-PTY, BT-009): a large output, a client that
// stops reading, a storm of resizes, and the restore of a long history —
// each on the wire and in the real page, on a real console (ConPTY).
//
// The restore checks (H07-H09) are the repaint / markerClear /
// dangling-tail cases: the page attaches for real and the console repaints
// for real (not a hand-built repaint string fed to the page's terminal
// model, as in the test suite of the former Node implementation).
//
// Windows only (the shell commands are PowerShell, the repaint is
// ConPTY's): on another platform the suite has nothing to run.
'use strict';

const crypto = require('crypto');
const fs = require('fs');
const path = require('path');
const { spawnSync } = require('child_process');
const {
  sleep, startServer, stopServer, request, wsOpen, pollFor, readStore, backlogFiles, backlogBytes,
  assert, assertEq, runChecks, CheckError, KnownIssue, UnexpectedPass,
} = require('./lib');
const { run, RESTORE_BOUNDARY } = require('./protocol');
const ui = require('./ui');

const CAP = 256 * 1024; // scrollback_bytes default
const MARKER_TEXT = 'session restored after restart';
// The Node.js executable the harness runs on: the sessions run small
// scripts with it (emit.js, bulk.js) to print a known stream.
const NODE = process.execPath;

// Working set of a process in bytes (tasklist: "12,345 K").
function workingSet(pid) {
  const out = spawnSync('tasklist', ['/FI', `PID eq ${pid}`, '/FO', 'CSV', '/NH'], { encoding: 'utf8', windowsHide: true }).stdout || '';
  const m = /"([\d,.]+) K"\s*$/m.exec(out.trim());
  return m ? Number(m[1].replace(/[,.]/g, '')) * 1024 : null;
}

// The list, within `ms` at most (an answer that never comes is a failed check, not a hang).
const sessionsOf = async (s, ms = 30000) => {
  try {
    return await (await request(s, 'GET', '/sessions', { signal: AbortSignal.timeout(Math.max(1, ms)) })).json();
  } catch (e) {
    throw new CheckError(`/sessions did not answer within ${ms} ms: ${e && e.message}`);
  }
};
const transcriptText = async (s, id) => {
  const res = await request(s, 'GET', `/api/transcript?session=${id}`);
  assertEq(res.status, 200, 'transcript status');
  return (await res.json()).text;
};

const CLEAR_SCREEN = '\x1b[2J';

// The lines of a stream with its control sequences taken out.
function plainLines(bytes) {
  return bytes.toString('utf8').replace(/\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x07]*\x07/g, '').split(/\r?\n/).map((l) => l.trim());
}

// The numbers n of the lines reading `<prefix><n> <fill…>` among `lines`.
function numbered(lines, prefix) {
  const re = new RegExp(`^${prefix}(\\d+) [a-z]+$`);
  return lines.map((l) => re.exec(l)).filter(Boolean).map((m) => Number(m[1]));
}

async function openPage(browser, s, id, viewport = { width: 1200, height: 800 }) {
  const context = await browser.newContext({ viewport });
  const page = await context.newPage();
  const errors = [];
  page.on('pageerror', (e) => errors.push(String(e.message)));
  // The page's WebSocket frames, for a check that wants to watch them
  // (listening from before the page connects).
  const taps = { sent: [], received: [] };
  page.on('websocket', (ws) => {
    ws.on('framesent', (f) => taps.sent.forEach((cb) => cb(f)));
    ws.on('framereceived', (f) => taps.received.forEach((cb) => cb(f)));
  });
  await page.goto(`${s.base}/?token=${s.token}&session=${id || 'new'}`);
  await ui.attached(page, id || null, null);
  await page.click('#termwrap');
  return { context, page, errors, taps };
}

const gridOf = (page) => page.evaluate(() => ({ cols: term.cols, rows: term.rows }));

async function pageLines(page, pred, timeoutMs = 30000) {
  const deadline = Date.now() + timeoutMs;
  let lines = [];
  while (Date.now() < deadline) {
    lines = await ui.allLines(page);
    if (pred(lines)) return lines;
    await sleep(150);
  }
  return null;
}

// --- files the sessions print --------------------------------------------------

// emit.js: write a file to stdout in 8 KiB slices, 20 ms apart.
const EMIT_JS = `const fs = require('fs');
const data = fs.readFileSync(process.argv[2]);
let at = 0;
(function next() {
  if (at >= data.length) return;
  process.stdout.write(data.subarray(at, at + 8192));
  at += 8192;
  setTimeout(next, 20);
})();
`;

const PROMPT = 'PS C:\\Users\\test> ';

function capScaleStream() {
  let s = '';
  for (let i = 0; i < 6000; i++) s += `\x1b]0;powershell\x07line ${i} ${'a'.repeat(40)}\r\n`;
  return `${s}echo FINAL_CMD_A\r\nFINAL_CMD_A\r\necho FINAL_CMD_B\r\nFINAL_CMD_B\r\n`;
}

function era1Stream() {
  let s = '';
  for (let i = 0; i < 40; i++) s += `\x1b]0;powershell\x07${PROMPT}echo line-${i}\r\nline-${i} output\r\n`;
  return `${s}${PROMPT}echo PREV_FINAL\r\nPREV_FINAL_CMD\r\n`;
}

function era2Stream() {
  let s = `\x1b[2J\x1b[H${PROMPT}echo POST\r\nPOST_RESTORE_CMD\r\n`;
  for (let i = 0; i < 4; i++) s += `${PROMPT}echo post-${i}\r\npost-${i} output\r\n`;
  return `${s}${PROMPT}echo POST_FINAL\r\nPOST_FINAL_CMD\r\n`;
}

function prepareEmitter(dir) {
  fs.writeFileSync(path.join(dir, 'emit.js'), EMIT_JS);
  fs.writeFileSync(path.join(dir, 'stream.bin'), capScaleStream());
  fs.writeFileSync(path.join(dir, 'era1.bin'), era1Stream());
  fs.writeFileSync(path.join(dir, 'era2.bin'), era2Stream());
}

// Print `file` in the session of `c` and wait until `last` has arrived.
async function emit(c, file, last, timeoutMs = 90000) {
  await c.idle(1000);
  await run(c, `cd $env:BT_CONF_DIR; & '${NODE}' emit.js ${file}`, last, timeoutMs);
}

// Wait until the store holds `text` for session `id`, then one more
// debounce period, then kill the server hard and start it again on the
// same directory.
async function hardRestart(ctx, id, text) {
  const saved = await pollFor(() => readStore(ctx.s.dir),
    (st) => st && st.sessions.some((r) => r.id === id && r.bytes.includes(text)), 20000);
  assert(saved.ok, `the store never held ${text}`);
  await sleep(1800);
  const { dir, port } = ctx.s;
  await stopServer(ctx.s, { keep: true });
  ctx.s = await startServer({ dir, port, api: true });
  return readStore(dir).sessions.find((r) => r.id === id);
}

const count = (text, piece) => text.split(piece).length - 1;

// --- large output -----------------------------------------------------------------

const FLOOD_LINES = 20000;

const OUTPUT_CHECKS = [
  {
    id: 'H01', title: 'large output on the wire: 20 000 lines reach a reading client complete and in order; a client attaching mid-flood gets a capped replay and then the rest; the server answers throughout; the transcript and the store stay capped',
    async run({ s }) {
      const c = await wsOpen(s, {});
      await c.waitFor((x) => x.hello());
      const id = c.hello().id;
      await c.idle(1500);
      const from = c.frames.length;
      c.input(`0..${FLOOD_LINES - 1} | % { 'fl-' + $_ + ' ' + 'q'*50 }; echo ('E'+'ND-FLOOD')\r`);
      // Mid-flood: the list answers, and a late client attaches.
      assert(await c.waitFor((x) => x.plain().includes('fl-2000 '), 60000), 'the flood did not start');
      let slowest = 0;
      // The whole flood has three minutes; no single answer may take longer
      // than what is left of them.
      const floodDeadline = Date.now() + 180000;
      let polls = 0;
      let pollError = null;
      // Its failure is kept from the moment it starts, whatever fails first.
      const poll = (async () => {
        while (!c.plain().includes('END-FLOOD') && Date.now() < floodDeadline) {
          const t = Date.now();
          const list = await sessionsOf(s, floodDeadline - t);
          slowest = Math.max(slowest, Date.now() - t);
          assertEq(list.length, 1, 'sessions listed during the flood');
          if (!c.plain().includes('END-FLOOD')) polls += 1; // answered while the flood ran
          await sleep(200);
        }
      })().catch((e) => { pollError = e; });
      const late = await wsOpen(s, { session: id });
      await late.waitFor((x) => x.frames.some((f) => f.kind === 'binary'));
      const replay = late.frames.find((f) => f.kind === 'binary').data;
      assert(replay.length <= CAP, `the replay on attach is capped (${replay.length} bytes)`);
      // The flood was still running when it attached: what follows the
      // replay is live output, and the end is not in the replay.
      assert(!replay.includes('END-FLOOD'), 'the flood had ended before the late client attached: nothing was tested mid-flood');
      const replayNums = numbered(plainLines(replay), 'fl-');
      const replayLast = replayNums.length ? Math.max(...replayNums) : -1;
      assert(replayLast < FLOOD_LINES - 1000, `the replay already reached line ${replayLast}: the late client attached too late`);
      await poll;
      if (pollError) throw pollError;
      assert(polls >= 3, `/sessions was asked only ${polls} time(s) while the flood ran`);
      assert(c.plain().includes('END-FLOOD'), 'the flood did not end within the time allowed');
      assert(slowest < 3000, `/sessions took ${slowest} ms during the flood`);
      await c.idle(1000);
      const lines = plainLines(Buffer.concat(c.frames.slice(from).filter((f) => f.kind === 'binary').map((f) => f.data)));
      const nums = numbered(lines, 'fl-');
      const seen = new Set(nums);
      const missing = [];
      for (let i = 0; i < FLOOD_LINES; i++) if (!seen.has(i)) missing.push(i);
      assertEq(missing.slice(0, 10), [], 'lines that never reached the reading client');
      // First appearances are in order (a console repaint may print a line twice).
      const firsts = [];
      const had = new Set();
      for (const n of nums) if (!had.has(n)) { had.add(n); firsts.push(n); }
      assert(firsts.every((n, i) => i === 0 || n > firsts[i - 1]), 'the lines arrived in order');
      // The late client got the end too.
      assert(await late.waitFor((x) => x.plain().includes('END-FLOOD'), 20000), 'the late client did not get the end of the flood');
      // And everything between: from the first line of its replay to the
      // last line of the flood, nothing is missing where the replay ends
      // and the live output begins.
      await late.idle(1000);
      const lateSeen = new Set(numbered(plainLines(late.bytes()), 'fl-'));
      assert(lateSeen.size > 0, 'the late client got no whole line of the flood');
      const lateFirst = Math.min(...lateSeen);
      const lateMissing = [];
      for (let i = lateFirst; i < FLOOD_LINES; i++) if (!lateSeen.has(i)) lateMissing.push(i);
      assertEq(lateMissing.slice(0, 10), [], `lines the late client never got (its replay starts at fl-${lateFirst})`);
      // Capped where it is kept.
      const text = await transcriptText(s, id);
      assert(text.includes('END-FLOOD'), 'the transcript holds the end of the flood');
      // The transcript keeps about four times the scrollback cap (whole entries).
      assert(Buffer.byteLength(text) <= 4 * CAP + 65536, `the transcript is capped (${Buffer.byteLength(text)} bytes)`);
      const saved = await pollFor(() => readStore(s.dir), (st) => st && st.sessions[0] && st.sessions[0].bytes.includes('END-FLOOD'), 15000);
      assert(saved.ok, 'the store did not get the end of the flood');
      assert(saved.value.sessions[0].bytes.length <= CAP, `the saved history is capped (${saved.value.sessions[0].bytes.length} bytes)`);
      // And the session still works.
      await run(c, "echo ('aft'+'er-flood')", 'after-flood');
      const total = c.bytes().length;
      c.close(); late.close();
      return `${FLOOD_LINES} lines, ${(total / 1048576).toFixed(1)} MiB on the wire; /sessions at most ${slowest} ms`;
    },
  },
  {
    id: 'H02', title: 'a client that stops reading while its session prints tens of MiB: the other client and the API are not held up; once it reads again it gets every byte the reading client got, in order, and stays connected. The server\'s memory stays bounded — what passes 16 MiB waits in a file under backlog/, which empties when the client has caught up and is gone with the client (BT-006 FR-25)',
    async run({ s }) {
      const reader = await wsOpen(s, {});
      await reader.waitFor((x) => x.hello());
      const id = reader.hello().id;
      await reader.idle(1500);
      const stalled = await wsOpen(s, { session: id });
      await stalled.waitFor((x) => x.frames.some((f) => f.kind === 'binary'));
      await Promise.all([reader.idle(1500), stalled.idle(1500)]);
      const before = workingSet(s.child.pid);
      assert(before !== null, 'the server\'s working set could not be read before the load');
      let samples = 0;
      // From here on both clients are owed the same bytes. The reader's
      // are hashed as they come (and dropped); the stalled client's are
      // compared with them at the end.
      const binLen = (c) => c.frames.reduce((n, f) => n + (f.kind === 'binary' ? f.data.length : 0), 0);
      const stalledFrom = binLen(stalled);
      reader.frames.length = 0;
      const readerHash = crypto.createHash('sha256');
      let got = 0;
      let tail = '';
      let sawEnd = false;
      const readerCwds = [];
      const fold = () => {
        for (const f of reader.frames) {
          if (f.kind !== 'binary') {
            // A control message, and where in the output it came.
            if (String(f.data).includes('"type":"cwd"')) readerCwds.push([String(f.data), got]);
            continue;
          }
          readerHash.update(f.data);
          got += f.data.length;
          // END-BULK may be split across frames: keep a short tail.
          const text = tail + f.data.toString('latin1');
          if (text.includes('END-BULK')) sawEnd = true;
          tail = text.slice(-64);
        }
        reader.frames.length = 0;
      };
      stalled.ws._socket.pause();
      // ~28 MiB out of the shell, far more than a socket buffer holds.
      // Three quarters in (past what memory holds for the stalled client),
      // the shell's program reports a working directory: a control message
      // that must keep its place among the output for both clients.
      const script = "const z = 'z'.repeat(199)+'\\n'; process.stdout.write(z.repeat(105000)); " +
        "process.stdout.write('\\x1b]7;file:///C:/Windows\\x07'); process.stdout.write(z.repeat(35000)); console.log('E'+'ND-BULK')";
      fs.writeFileSync(path.join(s.dir, 'bulk.js'), script);
      reader.input(`cd $env:BT_CONF_DIR; & '${NODE}' bulk.js\r`);
      let peak = before;
      let slowest = 0;
      let onDisk = 0;
      const deadline = Date.now() + 240000;
      let done = false;
      while (!done && Date.now() < deadline) {
        fold();
        done = sawEnd;
        const t = Date.now();
        assertEq((await sessionsOf(s)).length, 1, 'sessions listed while a client is stalled');
        slowest = Math.max(slowest, Date.now() - t);
        const now = workingSet(s.child.pid);
        if (now !== null) { samples += 1; peak = Math.max(peak, now); }
        onDisk = Math.max(onDisk, backlogBytes(s.dir));
        await sleep(250);
      }
      assert(done, `the reading client never saw the end (${got} bytes read)`);
      assert(got > 20 * 1048576, `the shell printed tens of MiB (${got} bytes read)`);
      assert(slowest < 3000, `/sessions took ${slowest} ms while a client was stalled`);
      const held = binLen(stalled) - stalledFrom;
      assert(held < 4 * 1048576, `the stalled client was reading after all (${held} bytes since it stopped)`);
      assertEq(stalled.closed, false, 'the client that stopped reading is still connected');
      // The session works for the client that reads.
      await run(reader, "echo ('aft'+'er-bulk')", 'after-bulk');
      await reader.idle(1500);
      fold();
      assert(samples >= 3, `the server's working set could be read only ${samples} time(s) during the load: its growth is not known`);
      const grew = peak - before;
      onDisk = Math.max(onDisk, backlogBytes(s.dir));
      assert(grew < 96 * 1048576, `the server's memory stayed bounded (+${grew} bytes)`);
      assert(onDisk > 4 * 1048576, `what memory does not hold was never seen on disk (at most ${onDisk} bytes under backlog/)`);
      assert(backlogFiles(s.dir).length >= 1, 'the stalled client has a backlog file');
      // The stalled client reads again: everything it is owed arrives.
      stalled.ws._socket.resume();
      const caughtUp = await pollFor(() => binLen(stalled) - stalledFrom, (n) => n >= got, 120000);
      assertEq(stalled.closed, false, 'the client is still connected after catching up');
      assert(caughtUp.ok, `the client that read again got ${caughtUp.value} of ${got} bytes`);
      // The same range of the stream for both: the first `got` bytes since
      // the stall (whatever the shell prints later reaches both, and is
      // outside the comparison).
      const theirs = stalled.bytes().subarray(stalledFrom, stalledFrom + got);
      assertEq(theirs.length, got, 'the bytes it got since it stopped reading');
      assertEq(crypto.createHash('sha256').update(theirs).digest('hex'), readerHash.digest('hex'),
        'they are the bytes the reading client got, in order');
      // The control message kept its place: the same message, after the
      // same number of output bytes, for both clients — and for the stalled
      // one that place was in what waited for it.
      const theirCwds = [];
      let at = -stalledFrom;
      for (const f of stalled.frames) {
        if (f.kind === 'binary') at += f.data.length;
        else if (at >= 0 && String(f.data).includes('"type":"cwd"')) theirCwds.push([String(f.data), at]);
      }
      assertEq(readerCwds.length, 1, `working-directory messages the reading client got: ${JSON.stringify(readerCwds)}`);
      assertEq(readerCwds[0][0], '{"type":"cwd","cwd":"C:/Windows"}', 'the message');
      assert(readerCwds[0][1] > 17 * 1048576, `the message came ${readerCwds[0][1]} bytes into the output: not past what memory holds`);
      assertEq(theirCwds, readerCwds, 'the control message and its place in the output, for the client that had stopped reading');
      // Caught up, it is an ordinary client: it sees what is typed now.
      stalled.frames.length = 0;
      await run(reader, "echo ('caught'+'-up')", 'caught-up');
      assert(await stalled.waitFor((x) => x.plain().includes('caught-up'), 10000), 'live output reaches it again');
      assertEq(backlogBytes(s.dir), 0, 'nothing waits on disk once the client has caught up');
      // Its file goes with it. (The reading client may have fallen behind
      // for a moment under this load too: a client that did keeps one
      // empty file for as long as it is connected.)
      const filesBefore = backlogFiles(s.dir);
      stalled.close();
      assert(filesBefore.length >= 1 && filesBefore.length <= 2, `backlog files with two clients connected: ${filesBefore.join(', ')}`);
      const gone = await pollFor(() => backlogFiles(s.dir), (f) => f.length === filesBefore.length - 1, 5000);
      assert(gone.ok, `the backlog file outlived its client: ${gone.value.join(', ')} (before it closed: ${filesBefore.join(', ')})`);
      // A new attach is served the capped replay, as ever.
      const back = await wsOpen(s, { session: id });
      assert(await back.waitFor((x) => x.plain().includes('caught-up'), 10000), 'a new attach is served the replay');
      back.close();
      reader.close();
      const none = await pollFor(() => backlogFiles(s.dir), (f) => f.length === 0, 5000);
      assert(none.ok, `backlog files left with no client connected: ${none.value.join(', ')}`);
      return `the reader got ${(got / 1048576).toFixed(1)} MiB; working set +${(grew / 1048576).toFixed(0)} MiB at the peak; ` +
        `on disk at most ${(onDisk / 1048576).toFixed(1)} MiB; the stalled client got all of it after reading again`;
    },
  },
  {
    id: 'H03', title: 'E2E large output: 5 000 lines in the page — the end is on the screen, the history above it has no gap and no repeat, the page still takes input, no script error',
    async run({ s, browser }) {
      const { context, page, errors } = await openPage(browser, s, null);
      try {
        const n = 5000;
        await ui.runInTab(page, `0..${n - 1} | % { 'pg-' + $_ + ' ' + 'k'*40 }; echo ('E'+'ND-PAGE')`, 'END-PAGE');
        await sleep(1500);
        const lines = await ui.allLines(page);
        const nums = numbered(lines, 'pg-');
        assert(nums.length >= 1000, `the page keeps a long history (${nums.length} lines)`);
        assertEq(nums[nums.length - 1], n - 1, 'the last line');
        const breaks = nums.filter((v, i) => i > 0 && v !== nums[i - 1] + 1);
        assertEq(breaks, [], 'gaps or repeats in the history the page holds');
        const limit = await page.evaluate(() => ({ kept: term.scrollback.length, limit: term.scrollbackLimit }));
        assert(limit.kept <= limit.limit, `the page's history is capped (${JSON.stringify(limit)})`);
        // The visible rows end with the end marker and a prompt.
        const screen = (await ui.rows(page)).filter(Boolean);
        assertEq(screen[screen.length - 2], 'END-PAGE', 'the row above the prompt');
        assert(/^PS .*>$/.test(screen[screen.length - 1]), `the last row is the prompt: ${screen[screen.length - 1]}`);
        await ui.runInTab(page, "echo ('still-'+'here')", 'still-here');
        assertEq(errors, [], 'page errors');
        return `the page holds ${nums.length} of ${n} lines (pg-${nums[0]} … pg-${n - 1}), contiguous`;
      } finally {
        await context.close();
      }
    },
  },
];

// --- resize storm -----------------------------------------------------------------

const JUNK_RESIZES = [
  '{"type":"resize","cols":0,"rows":0}', '{"type":"resize","cols":-5,"rows":20}', '{"type":"resize","cols":80,"rows":-1}',
  '{"type":"resize","cols":1e9,"rows":1e9}', '{"type":"resize","cols":"wide","rows":"tall"}', '{"type":"resize"}',
  '{"type":"resize","cols":null,"rows":null}', '{"type":"resize","cols":80}', '{"type":"resize","rows":24}',
  '{"type":"resize","cols":80.5,"rows":24.5}', '{"type":"resize","cols":[80],"rows":{"n":24}}', '{"type":"resize","cols":99999,"rows":3}',
];

const RESIZE_CHECKS = [
  {
    id: 'H04', title: 'resize storm on the wire: 600 resizes from two clients — usable and unusable mixed — while the shell prints; the output completes, the last usable size is the shell\'s size, the server and the session are as before',
    async run({ s }) {
      const a = await wsOpen(s, {});
      await a.waitFor((x) => x.hello());
      const id = a.hello().id;
      const b = await wsOpen(s, { session: id });
      await a.idle(1500);
      a.input("0..199 | % { 'rs-' + $_ + ' ' + 'm'*30; Start-Sleep -Milliseconds 15 }; echo ('E'+'ND-STORM')\r");
      let seed = 7;
      const rnd = (lo, hi) => { seed = (seed * 1103515245 + 12345) & 0x7fffffff; return lo + (seed % (hi - lo + 1)); };
      for (let i = 0; i < 600; i++) {
        const who = i % 3 === 0 ? b : a;
        if (i % 5 === 4) who.ws.send(JUNK_RESIZES[(i / 5 | 0) % JUNK_RESIZES.length]);
        else who.resize(rnd(20, 220), rnd(5, 70));
        if (i % 20 === 19) await sleep(60);
      }
      // Bursts with no pause at all.
      for (let i = 0; i < 300; i++) a.resize(40 + (i % 100), 10 + (i % 40));
      for (const junk of JUNK_RESIZES) a.ws.send(junk);
      a.resize(101, 33);
      assert(await a.waitFor((x) => x.plain().includes('END-STORM'), 90000), 'the output did not complete during the storm');
      await a.idle(1500);
      assertEq([a.closed, b.closed], [false, false], 'the clients are still attached');
      await run(a, "echo ('W='+[Console]::WindowWidth+';H='+[Console]::WindowHeight)", 'W=101;H=33');
      assert(await b.waitFor((x) => x.plain().includes('W=101;H=33'), 10000), 'the second client sees the same stream');
      const list = await sessionsOf(s);
      assertEq([list.length, list[0].id, list[0].alive], [1, id, true], 'the session after the storm');
      // Every line of the output is in what the server keeps.
      const text = await transcriptText(s, id);
      const missing = [];
      for (let i = 0; i < 200; i++) if (!text.includes(`rs-${i} `)) missing.push(i);
      assertEq(missing, [], 'lines missing from the transcript');
      a.close(); b.close();
      return '900 resizes, 101x33 at the end';
    },
  },
  {
    id: 'H05', title: 'E2E resize storm: the window is resized 40 times while the page prints — afterwards the page\'s grid is the shell\'s size, the end of the output is on the screen, input works, no script error',
    async run({ s, browser }) {
      const { context, page, errors, taps } = await openPage(browser, s, null);
      try {
        assert(await ui.waitRows(page, (r) => r.some((l) => /^PS .*>/.test(l))), 'no prompt');
        await ui.type(page, "0..399 | % { 'pz-' + $_ + ' ' + 'n'*30; Start-Sleep -Milliseconds 20 }; echo ('E'+'ND-PZ')");
        const sizes = [[900, 600], [1500, 900], [700, 420], [1300, 500], [1000, 950], [640, 480], [1600, 1000], [820, 700]];
        let resizes = 0;
        let resizesDuring = 0;
        let ended = false;
        taps.sent.push((f) => {
          if (typeof f.payload !== 'string' || !f.payload.includes('"type":"resize"')) return;
          resizes += 1;
          if (!ended) resizesDuring += 1;
        });
        taps.received.push((f) => {
          if (Buffer.from(f.payload).includes('END-PZ')) ended = true;
        });
        assert(await pageLines(page, (ls) => ls.some((l) => /^pz-\d+ /.test(l)), 30000), 'the output did not start');
        for (let i = 0; i < 40; i++) {
          const [width, height] = sizes[i % sizes.length];
          await page.setViewportSize({ width: width + i, height: height - i });
          await sleep(i % 4 === 0 ? 250 : 30); // some within the page's debounce, some past it
        }
        await page.setViewportSize({ width: 1100, height: 720 });
        assert(await pageLines(page, (l) => l.includes('END-PZ'), 60000), 'the output did not complete in the page');
        assert(resizesDuring >= 5, `only ${resizesDuring} of ${resizes} resize frames were sent while the output ran: the storm missed it`);
        await sleep(1500);
        const grid = await gridOf(page);
        const want = `g=${grid.cols}x${grid.rows}`;
        await ui.type(page, "echo ('g='+[Console]::WindowWidth+'x'+[Console]::WindowHeight)");
        assert(await pageLines(page, (l) => l.includes(want), 20000), `the shell is not at the page's size ${want}`);
        const screen = (await ui.rows(page)).filter(Boolean);
        assert(/^PS .*>$/.test(screen[screen.length - 1]), `the last row is the prompt: ${JSON.stringify(screen.slice(-3))}`);
        assertEq(screen.length <= grid.rows, true, 'no more rows than the grid');
        assertEq(errors, [], 'page errors');
        return `settled at ${grid.cols}x${grid.rows}`;
      } finally {
        await context.close();
      }
    },
  },
  {
    id: 'H06', title: 'the page keeps its history when the window shrinks and grows: every line is there once, in order (Issue #84)',
    async run({ s, browser }) {
      const { context, page } = await openPage(browser, s, null, { width: 1200, height: 800 });
      try {
        const n = 300;
        await ui.runInTab(page, `0..${n - 1} | % { 'gr-' + $_ + ' ' + 'g'*40 }`, `gr-${n - 1} ${'g'.repeat(40)}`);
        await sleep(1500);
        const kept = async () => new Set(numbered(await ui.allLines(page), 'gr-'));
        assertEq((await kept()).size, n, 'lines before any resize');
        await page.setViewportSize({ width: 1200, height: 500 });
        await sleep(2500);
        assertEq((await kept()).size, n, 'lines after the window shrank');
        const small = await gridOf(page);
        // The first line on the small screen: the history ends right above it.
        const top = numbered((await ui.rows(page)).map((l) => l.trim()), 'gr-')[0];
        assert(Number.isInteger(top), 'no numbered line on the screen before the window grows');
        await page.setViewportSize({ width: 1200, height: 900 });
        await sleep(2500);
        const big = await gridOf(page);
        const after = await kept();
        const missing = [];
        for (let i = 0; i < n; i++) if (!after.has(i)) missing.push(i);
        assertEq(missing, [], `lines lost from the page when the window grew from ${small.rows} to ${big.rows} rows`);
        // …each of them once, in order: the page took no row out of its
        // history, and the console's repaint put none there a second time.
        const all = numbered(await ui.allLines(page), 'gr-');
        assertEq(all.filter((v, i) => i > 0 && v !== all[i - 1] + 1), [], 'gaps or repeats in the lines the page holds');
        assert(Number.isInteger(top) && all.includes(top), 'the line that was the top of the small screen is still there');
        return `${n} lines, contiguous, after ${small.rows} -> ${big.rows} rows`;
      } finally {
        await context.close();
      }
    },
  },
  {
    id: 'H11', title: 'the history as a text file (history.txt), from a real console: every line is there once and whole — after another client attached (the console draws its screen again), for lines longer than the terminal is wide (the console wraps them by positions), after the terminal became smaller, larger and of another width, and after a clear (Issue #140; BT-003 FR-55)',
    async run({ s }) {
      const c = await wsOpen(s, {});
      await c.waitFor((x) => x.hello());
      const id = c.hello().id;
      const text = async () => {
        const res = await request(s, 'GET', `/sessions/${id}/history.txt`);
        assertEq(res.status, 200, 'history.txt status');
        return (await res.text()).split('\n');
      };
      // `tag`-1 … `tag`-n, each with `fill` characters behind it; back
      // when the last one and the end marker are through.
      const print = async (tag, n, fill) => {
        c.input(`1..${n} | % { '${tag}-' + $_ + '-' + '${tag[1]}'*${fill} }; echo ('E'+'ND-${tag}')\r`);
        assert(await c.waitFor((x) => x.plain().includes(`END-${tag}`), 120000), `the lines of ${tag} did not end`);
        await c.idle(1000);
      };
      const wanted = [];
      const want = (tag, n, fill) => { for (let i = 1; i <= n; i++) wanted.push(`${tag}-${i}-${tag[1].repeat(fill)}`); };
      // Each wanted line once, in order, and no other line that looks like one.
      const judge = (lines, what) => {
        const got = lines.filter((l) => /^h[a-e]-/.test(l));
        const at = got.findIndex((l, i) => l !== wanted[i]);
        const shown = (l) => (l === undefined ? 'nothing' : JSON.stringify(l.length > 60 ? `${l.slice(0, 40)}… (${l.length} characters)` : l));
        if (at < 0 && got.length === wanted.length) return;
        // For whoever reads the failure: the text as it was given, and
        // what the session sent (out/ is kept with the run's report).
        const out = path.join(__dirname, 'out');
        fs.mkdirSync(out, { recursive: true });
        fs.writeFileSync(path.join(out, 'H11-history.txt'), lines.join('\n'));
        fs.writeFileSync(path.join(out, 'H11-stream.bin'), c.bytes());
        const where = at < 0 ? got.length : at;
        throw new CheckError(`${what}: ${got.length} lines of ${wanted.length}; the first that differs is line ${where}: ${shown(got[where])} where ${shown(wanted[where])} belongs (the text and the session's stream are in out/H11-history.txt and out/H11-stream.bin)`);
      };
      c.resize(100, 20);
      await c.idle(1500);
      // Lines longer than the terminal is wide, more of them than a screen.
      await print('ha', 300, 150); want('ha', 300, 150);
      const before = await text();
      judge(before, 'lines wider than the terminal');
      // Another client attaches, as a page that is loaded again does.
      const again = await wsOpen(s, { session: id });
      await again.waitFor((x) => x.frames.some((f) => f.kind === 'binary'));
      again.resize(100, 20);
      await c.idle(1500);
      assertEq((await text()).join('\n'), before.join('\n'), 'the text after another client attached');
      // Smaller, with another width; larger; a clear; and small again.
      again.resize(60, 12);
      await c.idle(1500);
      judge(await text(), 'after the terminal became smaller');
      await print('hb', 120, 150); want('hb', 120, 150);
      again.resize(120, 30);
      await c.idle(1500);
      await print('hc', 120, 150); want('hc', 120, 150);
      judge(await text(), 'after the terminal became larger');
      c.input('cls\r');
      await c.idle(1500);
      await print('hd', 5, 3); want('hd', 5, 3);
      again.resize(80, 10);
      await c.idle(1500);
      await print('he', 60, 100); want('he', 60, 100);
      const all = await text();
      judge(all, 'at the end');
      again.close();
      c.close();
      return `${wanted.length} lines, each once and whole, in ${all.length} lines of text`;
    },
  },
];

// --- restore of a long history (AT-PTY-2) -------------------------------------------
//
// In these checks the PAGE is the first to attach to the restored session:
// `replay_end` — on which the page seals the replay into its history — is
// sent once, to the first attach (R05).

const isPrompt = (l) => /^PS .*>/.test(l);
const markerRows = (lines) => lines.map((l, i) => (l === ui.RESTORE_LINE ? i : -1)).filter((i) => i >= 0);

const RESTORE_CHECKS = [
  {
    id: 'H07', title: 'AT-PTY-2 repaint: a history past the cap survives a hard kill; restored, the page attaches at its own size and the console repaints — the marker is there once, the last commands and the long history are still there, also after another resize; a new session gets no replay_end',
    async run(ctx) {
      const c = await wsOpen(ctx.s, {});
      await c.waitFor((x) => x.hello());
      const id = c.hello().id;
      await emit(c, 'stream.bin', 'FINAL_CMD_B');
      c.close();
      const record = await hardRestart(ctx, id, 'FINAL_CMD_B');
      assert(record.bytes.length > 200 * 1024 && record.bytes.length <= CAP, `the saved history is at the cap scale (${record.bytes.length} bytes)`);
      // The page, at a size that is not the one the history was printed at.
      const { context, page, errors } = await openPage(ctx.browser, ctx.s, id, { width: 1000, height: 640 });
      try {
        await sleep(4000); // the replay, the seal, and the console's repaint after the page's resize
        const check = async (when) => {
          const lines = await ui.allLines(page);
          assertEq(ui.count(lines, ui.RESTORE_LINE), 1, `marker lines in the page ${when}`);
          const [a, b] = [lines.lastIndexOf('FINAL_CMD_A'), lines.lastIndexOf('FINAL_CMD_B')];
          assert(a >= 0 && b > a, `the last commands are in the page, in order, ${when}: ${JSON.stringify([a, b])}`);
          assert(lines.findIndex((x, i) => i > b && /^PS .*>$/.test(x)) > b, `the fresh shell's prompt is below them ${when}`);
          const nums = numbered(lines, 'line ');
          assert(nums.length > 1000 && nums[nums.length - 1] === 5999, `the long history is in the page ${when} (${nums.length} lines, last ${nums[nums.length - 1]})`);
          assert(nums.every((v, i) => i === 0 || v > nums[i - 1]), `the history is in order ${when}`);
          // Whole, but for the rows the marker is drawn over (see H10).
          const absent = nums[nums.length - 1] - nums[0] + 1 - nums.length;
          assert(absent <= 2, `history lines missing from the page ${when}: ${absent}`);
          return nums.length;
        };
        const kept = await check('after attaching');
        // The window shrinks: another repaint by the console. Nothing more is lost.
        await page.setViewportSize({ width: 1000, height: 420 });
        await sleep(3000);
        // (The page's history is at its own limit here: the rows the
        // shrinking screen hands to it push as many of the oldest out.)
        const after = await check('after the window shrank');
        assert(after <= kept && after >= kept - 40, `history lines after the window shrank: ${after} of ${kept}`);
        // The restored session's shell works, in the page.
        await ui.runInTab(page, "echo ('fresh-'+'shell')", 'fresh-shell');
        assertEq(errors, [], 'page errors');
        // The wire, for a second attach: the same replay, the marker once
        // and after the last command; no second replay_end.
        const w = await wsOpen(ctx.s, { session: id });
        await w.waitFor((x) => x.frames.some((f) => f.kind === 'binary'));
        await sleep(600);
        const replay = w.frames.find((f) => f.kind === 'binary').data.toString('utf8');
        assertEq(count(replay, MARKER_TEXT), 1, 'markers in the replay');
        assert(replay.indexOf('FINAL_CMD_B') >= 0, 'the last command is in the replay');
        assert(replay.indexOf('FINAL_CMD_B') < replay.indexOf(MARKER_TEXT), 'the last command is before the marker in the replay');
        assertEq([w.hello().restored, w.count('replay_end')], [true, 0], 'second attach: restored, no replay_end');
        w.close();
        // A new session on the same server gets no replay_end.
        const fresh = await wsOpen(ctx.s, {});
        await fresh.waitFor((x) => x.hello());
        await sleep(600);
        assertEq(fresh.count('replay_end'), 0, 'replay_end for a new session');
        fresh.close();
        return `${record.bytes.length} bytes restored; ${kept} history lines in the page, marker once`;
      } finally {
        await context.close();
      }
    },
  },
  {
    id: 'H08', title: 'AT-PTY-2 marker and a later clear: restored twice, with a screen clear printed after the first marker — the page shows both markers and the last commands of both eras (the clear does not eat the history before it)',
    async run(ctx) {
      const c = await wsOpen(ctx.s, {});
      await c.waitFor((x) => x.hello());
      const id = c.hello().id;
      assert(!c.hello().restored, 'a new session is not restored');
      await emit(c, 'era1.bin', 'PREV_FINAL_CMD');
      c.close();
      await hardRestart(ctx, id, 'PREV_FINAL_CMD');
      // Era 2: the restored session prints a clear and more.
      const c2 = await wsOpen(ctx.s, { session: id });
      assert(await c2.waitFor((x) => x.count('replay_end') === 1, 15000), 'no replay_end in era 2');
      assertEq(c2.hello().restored, true, 'hello.restored in era 2');
      await emit(c2, 'era2.bin', 'POST_FINAL_CMD');
      c2.close();
      const record = await hardRestart(ctx, id, 'POST_FINAL_CMD');
      const saved = record.bytes.toString('utf8');
      assertEq(count(saved, MARKER_TEXT), 1, 'markers in the store (the third start adds its own to the replay)');
      // The clear is what this check is about: it must have reached the
      // saved stream, after the first marker and before era 2's output.
      const fromMarker = saved.slice(saved.indexOf(MARKER_TEXT));
      const clearAt = fromMarker.indexOf(CLEAR_SCREEN);
      assert(clearAt >= 0, 'no screen clear after the first marker in the saved history');
      assert(fromMarker.indexOf('POST_RESTORE_CMD') > clearAt, 'the screen clear is not before era 2\'s output in the saved history');
      // Era 3, in the page.
      const { context, page, errors } = await openPage(ctx.browser, ctx.s, id, { width: 1140, height: 560 }); // (900 px of terminal beside the sidebar: the marker is one line)
      try {
        await sleep(5000);
        const lines = await ui.allLines(page);
        assertEq(markerRows(lines).length, 2, 'marker lines in the page');
        const at = (t) => lines.lastIndexOf(t);
        assert(at('PREV_FINAL_CMD') >= 0, 'era 1\'s last command is in the page');
        assert(at('POST_FINAL_CMD') > at('PREV_FINAL_CMD'), 'era 2\'s last command is in the page, below era 1\'s');
        const absent = ['line-0 output', 'line-20 output', 'line-39 output', 'POST_RESTORE_CMD', 'post-0 output', 'post-3 output'].filter((t) => at(t) < 0);
        assert(absent.length <= 2, `lines of either era missing from the page: ${JSON.stringify(absent)}`);
        await ui.runInTab(page, "echo ('era-'+'three')", 'era-three');
        assertEq(errors, [], 'page errors');
        // The wire (a second attach): two markers.
        const w = await wsOpen(ctx.s, { session: id });
        await w.waitFor((x) => x.frames.some((f) => f.kind === 'binary'));
        const replay = w.frames.find((f) => f.kind === 'binary').data.toString('utf8');
        w.close();
        assertEq(count(replay, MARKER_TEXT), 2, 'markers in the replay');
        assert(replay.indexOf('PREV_FINAL_CMD') >= 0 && replay.indexOf('POST_FINAL_CMD') >= 0, 'the last commands of both eras are in the replay');
        assert(replay.indexOf('PREV_FINAL_CMD') < replay.indexOf(MARKER_TEXT), 'era 1 is before the first marker');
        assert(replay.indexOf('POST_FINAL_CMD') > replay.indexOf(MARKER_TEXT) && replay.indexOf('POST_FINAL_CMD') < replay.lastIndexOf(MARKER_TEXT), 'era 2 is between the markers');
        return 'two markers in the page; the screen clear is in the saved history, after the first marker and before era 2';
      } finally {
        await context.close();
      }
    },
  },
];

// A store whose sessions end the awkward ways.
const TAIL_IDS = { osc: 'a0000001', nl: 'a0000002', dcs: 'a0000003', half: 'a0000004', empty: 'a0000005' };

function tailsStore() {
  const body = (tag) => Array.from({ length: 30 }, (_, i) => `${tag}-${i}\r\n`).join('');
  const record = (id, n, bytes) => ({
    id, name: `shell-${n}`, user_name: null, cwd: null, created_at: `2026-12-01T09:0${n}:00.000+09:00`, alive: true,
    scrollback: Buffer.from(bytes).toString('base64'),
  });
  return JSON.stringify({ version: 1, sessions: [
    // Ends inside an unterminated title sequence.
    record(TAIL_IDS.osc, 1, `${body('osc')}osc-last\r\n\x1b]0;half a tit`),
    // Ends with a line break: the marker needs none of its own.
    record(TAIL_IDS.nl, 2, `${body('nl')}nl-last\r\n`),
    // Ends inside a device control string, in the alternate screen, with a scroll region set.
    record(TAIL_IDS.dcs, 3, `${body('dcs')}dcs-last\r\n\x1b[5;10r\x1b[?1049h\x1bPq#0;2;0;0;0`),
    // Ends on a half-typed line.
    record(TAIL_IDS.half, 4, `${body('half')}half-last\r\nPS C:\\work> Get-Chil`),
    // No history at all.
    record(TAIL_IDS.empty, 5, ''),
  ] });
}

const BOUNDARY = RESTORE_BOUNDARY; // the product's, written out in protocol.js

const TAIL_CHECKS = [
  {
    id: 'H09', title: 'restore of awkward history ends, in the page: cut inside a title sequence / ending with a line break / cut inside a control string in the alternate screen / a half-typed line — the marker shows once, alone on its row, and the last line and a working prompt are there; no doubled line break before the marker; a session with no history shows no marker',
    async run({ s, browser }) {
      const notes = [];
      for (const [what, id] of Object.entries(TAIL_IDS)) {
        const { context, page, errors } = await openPage(browser, s, id, { width: 1000, height: 640 });
        try {
          assert(await pageLines(page, (l) => l.some((x) => /^PS .*>$/.test(x)), 30000), `${what}: no prompt in the page`);
          await sleep(2500);
          const lines = await ui.allLines(page);
          const w = await wsOpen(s, { session: id });
          await w.waitFor((x) => x.frames.some((f) => f.kind === 'binary'), 5000);
          const first = w.frames.find((f) => f.kind === 'binary');
          const replay = first ? first.data.toString('utf8') : '';
          w.close();
          if (what === 'empty') {
            assertEq(count(replay, MARKER_TEXT), 0, 'empty: markers in the replay');
            assertEq(markerRows(lines).length, 0, 'empty: marker lines in the page');
            notes.push('empty: no marker');
          } else {
            assertEq(count(replay, MARKER_TEXT), 1, `${what}: markers in the replay`);
            // Exactly one row reads the marker and nothing else: no
            // leftover of an older line glued behind it (#59).
            assertEq(lines.filter((l) => l.includes(MARKER_TEXT)), [ui.RESTORE_LINE], `${what}: rows holding the marker`);
            assert(lines.includes(`${what}-last`), `${what}: the last history line is in the page`);
            assert(lines.findIndex((x, i) => i > lines.lastIndexOf(`${what}-last`) && /^PS .*>$/.test(x)) >= 0, `${what}: the fresh shell's prompt is below the history`);
            // The stream: a line break before the boundary exactly when the history does not end with one.
            const before = replay.slice(0, replay.indexOf(BOUNDARY));
            assert(replay.includes(BOUNDARY), `${what}: the marker opens with the boundary`);
            if (what === 'nl') assert(before.endsWith('nl-last\r\n'), `nl: no line break added (${JSON.stringify(before.slice(-12))})`);
            else assert(before.endsWith('\r\n') && !before.endsWith('\r\n\r\n'), `${what}: one line break added (${JSON.stringify(before.slice(-14))})`);
            if (what === 'half') assert(lines.includes('PS C:\\work> Get-Chil'), 'half: the half-typed line is still a line of its own');
            notes.push(`${what}: marker once`);
          }
          await ui.runInTab(page, `echo ('ok-'+'${what}')`, `ok-${what}`);
          assertEq(errors, [], `${what}: page errors`);
        } finally {
          await context.close();
        }
      }
      return notes.join('; ');
    },
  },
  {
    id: 'H10', title: 'the restore marker is drawn below the last line of the history and over none of it (Issue #80)',
    async run({ s, browser }) {
      // A session of its own: the page must be its first attach.
      const id = 'b0000001';
      const { context, page } = await openPage(browser, s, id, { width: 1000, height: 640 });
      try {
        assert(await pageLines(page, (l) => l.some((x) => /^PS .*>$/.test(x)), 30000), 'no prompt in the page');
        await sleep(2500);
        const lines = await ui.allLines(page);
        const marks = markerRows(lines);
        assertEq(marks.length, 1, 'marker lines in the page');
        const nums = numbered(lines, 'pos-');
        const last = lines.lastIndexOf('pos-79 x');
        assert(last >= 0, 'the last history line is in the page');
        const missing = [];
        for (let i = 0; i < 80; i++) if (!nums.includes(i)) missing.push(i);
        assertEq(missing, [], 'history lines the marker (or anything else) was drawn over');
        // Below the last line, with nothing but the one empty row the
        // marker's own leading line break leaves (the history ends with a
        // line break here).
        assert(marks[0] > last, `the marker is below the last history line (marker row ${marks[0]}, last line row ${last})`);
        assertEq(lines.slice(last + 1, marks[0]), [''], 'the rows between the last history line and the marker');
        // …and the fresh shell's prompt is below the marker.
        assert(lines.findIndex((x, i) => i > marks[0] && /^PS .*>$/.test(x)) > marks[0], 'the prompt of the fresh shell is below the marker');
        return `80 history lines, the marker below pos-79 (one empty row between), the prompt below it`;
      } finally {
        await context.close();
      }
    },
  },
];

function positionStore() {
  const bytes = Array.from({ length: 80 }, (_, i) => `pos-${i} x\r\n`).join('');
  return JSON.stringify({ version: 1, sessions: [{
    id: 'b0000001', name: 'shell-1', user_name: null, cwd: null, created_at: '2026-12-01T09:00:00.000+09:00', alive: true,
    scrollback: Buffer.from(bytes).toString('base64'),
  }] });
}

// Run the heavy checks.
async function runHeavy(log = console.log) {
  if (process.platform !== 'win32') return [];
  const results = [];
  const browser = await ui.launchBrowser();
  const only = process.env.BT_ONLY ? new RegExp(process.env.BT_ONLY) : null;
  const group = async (all, opts) => {
    const checks = only ? all.filter((c) => only.test(c.id)) : all;
    if (checks.length === 0) return;
    const ctx = { s: await startServer(opts), browser };
    try {
      results.push(...await runChecks(checks, ctx, log));
    } finally {
      await stopServer(ctx.s);
    }
  };
  try {
    await group(OUTPUT_CHECKS.slice(0, 1), { api: true });
    await group(OUTPUT_CHECKS.slice(1, 2), { api: true });
    await group(OUTPUT_CHECKS.slice(2), {});
    await group(RESIZE_CHECKS, { api: true });
    // One server each: both restart theirs.
    for (const check of RESTORE_CHECKS) await group([check], { api: true, prepare: prepareEmitter });
    await group(TAIL_CHECKS.slice(0, 1), { prepare: (dir) => fs.writeFileSync(path.join(dir, 'sessions.json'), tailsStore()) });
    await group(TAIL_CHECKS.slice(1), { prepare: (dir) => fs.writeFileSync(path.join(dir, 'sessions.json'), positionStore()) });
  } finally {
    await browser.close().catch(() => {});
  }
  return results;
}

module.exports = { runHeavy };

if (require.main === module) {
  runHeavy().then((results) => {
    const bad = results.filter((r) => r.verdict !== r.expect);
    console.log(`heavy: ${results.length - bad.length}/${results.length} as expected`);
    process.exit(bad.length ? 1 : 0);
  }).catch((e) => { console.error(e); process.exit(2); });
}

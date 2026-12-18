// #291 lab only. Install in an already attached Chrome document. No on-disk UI changes.
// No attempt to read or publish HTTP credentials or input frames.
const { lab, wait, sleep, ids, assert } = require('../../../rust/spikes/291/lab.cjs');
const { run, launch } = require('../../../rust/spikes/291/agents.cjs');
const fs = require('node:fs');

function watch(candidate) {
  const trace = window.trace291 = [];
  const log = (event, details = {}) => trace.push({
    t: Date.now(), event, id: sessionId, gen: attachGen, attempts: reconnectAttempts,
    count: fallbackCount, timer: !!reconnectTimer, socket: ws?.readyState ?? null,
    input: !!ws && inputSocket === ws, updating: serverUpdating(), ...details
  });
  const originalPlan = planReconnect;
  const originalFallback = fallbackAttach;
  const originalRefresh = refreshSessions;
  let outage = null, pending = 0, exhausted = false;
  planReconnect = function() {
    const result = originalPlan();
    if (!outage && sessionId && streamSession === sessionId && !serverUpdating()) {
      outage = { id: sessionId, until: performance.now() + 180000 };
    }
    exhausted = !reconnectTimer && fallbackCount > 3 && !serverUpdating();
    log(exhausted ? 'exhausted' : 'plan', { state: load?.state });
    return result;
  };
  fallbackAttach = async function() {
    pending++;
    log('fallback');
    try { return await originalFallback(); } finally { pending--; }
  };
  // Trial intervention: consume the existing five-second poll only after the
  // normal reconnect path has run out. Never call retryNow, reload or create.
  refreshSessions = async function() {
    const id = sessionId, gen = attachGen, wasExhausted = exhausted;
    const ok = await originalRefresh();
    if (ws?.readyState === WebSocket.OPEN && inputSocket === ws) {
      outage = null;
      exhausted = false;
    }
    if (!wasExhausted || !exhausted || id !== sessionId || gen !== attachGen) return ok;
    const mine = ok && sessionList.find(x => x.id === id);
    log('poll', { ok, alive: !!mine?.alive, state: load?.state });
    if (!candidate || !outage || outage.id !== id || performance.now() >= outage.until ||
        !ok || pending || reconnectTimer || ws || deadSession || newSessionWanted ||
        serverUpdating() || notLetInSeen || !id || streamSession !== id ||
        lastHello?.id !== id || load?.state !== 'failed') return ok;
    if (!mine?.alive || mine.profile_pending || mine.assignment !== lastHello.assignment) {
      log('hold', { present: !!mine, assignmentMatches: mine?.assignment === lastHello.assignment });
      outage = null;
      return ok;
    }
    exhausted = false;
    log('auto-attach');
    connect(); // existing same-ID WS, stream, session/hello, replay, input guard
    return ok;
  };
  log('watch');
}
async function instrument(s, page, label, candidate) {
  const frames = [];
  page.on('websocket', sock => {
    const q = new URL(sock.url()).searchParams;
    frames.push({ t: Date.now(), kind: 'ws', id: q.get('session'), since: q.has('since') });
    sock.on('framereceived', ({payload}) => {
      if (typeof payload !== 'string') return;
      let msg;
      try { msg = JSON.parse(payload); } catch { return; }
      if (['stream','session','updating','replay_end'].includes(msg.type))
        frames.push({ t: Date.now(), kind: msg.type, id: msg.id, from: msg.from, bytes: msg.replay_bytes, alive: msg.alive });
    });
  });
  await page.evaluate(watch, candidate);
  const start = await page.evaluate(() => performance.timeOrigin);
  const collect = async () => {
    const state = await page.evaluate(() => ({
      origin:performance.timeOrigin, id:sessionId, active:document.querySelector('#tabs .active')?.dataset.id,
      socket:ws?.readyState ?? null, input:!!ws && inputSocket === ws, stream:streamSession,
      screen:screenSession, ready:term.loaded, replay:awaitingReplay, count:fallbackCount,
      live:sessionList.some(x=>x.id===sessionId&&x.alive), timer:!!reconnectTimer,
      load:load?.state, trace:window.trace291 || []
    }));
    return {label, start, ...state, frames:frames.slice()};
  };
  return collect;
}
const text = page => page.evaluate(() => Array.from(document.querySelectorAll('#term > .trow'), e => e.textContent.trimEnd()).join('\n'));
const usable = page => page.evaluate(id => !!ws && ws.readyState === 1 && inputSocket === ws &&
  term.loaded && !awaitingReplay && !load && screenSession === sessionId &&
  sessionId === document.querySelector('#tabs .active')?.dataset.id);
async function send(page, line) {
  await page.locator('#ime').focus();
  await page.keyboard.type(line,{delay:4});
  await sleep(100);
  await page.keyboard.press('Enter');
}
async function controls(s, delay) {
  // Three independent pages, the SAME PTY and outage. Two unchanged recovery paths.
  const pages = [s.page];
  for (let i=0; i<2; i++) {
    const p=await s.browser.newPage({viewport:{width:1150,height:800}});
    await p.goto(s.base+'/?token='+s.token+'&session='+s.id);
    pages.push(p);
  }
  const labels=['reload','button','candidate'];
  const probes=[];
  for (const [i,page] of pages.entries()) {
    await wait(()=>usable(page),10000,'initial attach');
    probes.push(await instrument(s,page,labels[i],i===2));
  }
  s.write('progress.cjs',[
    "const fs=require('fs'),root=process.env.BT_CONF_DIR;",
    "console.log('WAITING-'+process.pid);",
    "fs.writeFileSync(root+'/pid',String(process.pid));",
    "const poll=setInterval(()=>{ if(fs.existsSync(root+'/release')){clearInterval(poll);console.log('OFFLINE-'+process.pid)}},100);",
    "process.stdin.on('data',b=>console.log('GOT-'+b.toString().trim().split('').reverse().join('')));"
  ].join('\n'));
  await s.type('node "$BT_CONF_DIR/progress.cjs"');
  await wait(()=>fs.existsSync(s.file('pid')));
  const pid=+fs.readFileSync(s.file('pid'));
  const pids=[s.sup.pid,s.attached[0].pid,pid];
  const before=ids(pids);
  const all=async()=>Promise.all(probes.map(f=>f()));
  const save=(key,value)=>s.write(key+'.json',JSON.stringify(value,null,2));
  await Promise.all(pages.map(p=>wait(async()=>(await text(p)).includes('WAITING-'+pid))));
  const old=s.child.pid;
  await s.stop('kill');
  const off=Date.now();
  assert.equal(ids([old])[0][1],null);
  s.write('release','go');
  await wait(()=>fs.readFileSync(s.file('stream')).includes('OFFLINE-'+pid));
  console.log('OFF',off,'old',old,'same PTY',before);
  await sleep(Math.max(0,delay-(Date.now()-off)));
  const down=await all();
  save('down',down);
  const restart=Date.now();
  await s.start();
  console.log('RESTART',restart,'new',s.child.pid);
  await wait(async()=>await usable(pages[2]) && (await text(pages[2])).includes('OFFLINE-'+pid),11500,'candidate not live');
  const shown=Date.now();
  await send(pages[2],'auto9');
  await wait(async()=>(await text(pages[2])).includes('GOT-9otua'));
  const answered=Date.now();
  await sleep(Math.max(0,restart+7800-Date.now()));
  const beforeManual=await all();
  save('beforeManual',beforeManual);
  assert.deepEqual(ids(pids),before);
  for (const [i,view] of beforeManual.entries()) {
    console.log(labels[i],JSON.stringify(view));
    assert.equal(view.origin,view.start);
    assert.equal(view.active,s.id);
    assert.equal(view.id,s.id);
    if (delay>=30000 && i<2) {
      assert(!view.socket && !view.timer && !view.input && view.live);
      assert.equal(view.count,4);
      assert(!view.frames.some(m=>m.kind==='session'));
      assert(!(await text(pages[i])).includes('OFFLINE-'+pid));
    } else {
      assert(view.input && view.live);
      assert(view.frames.some(m=>m.kind==='session' && m.id===s.id));
    }
  }
  if (delay>=30000) {
    await pages[0].screenshot({path:s.file('stalled.png')});
    await pages[2].screenshot({path:s.file('automatic.png')});
    await pages[1].locator('#loadretry').click();
    await pages[0].reload();
    for(const i of [0,1]) {
      const p=pages[i];
      await wait(async()=>await usable(p) && (await text(p)).includes('OFFLINE-'+pid));
      await send(p,'probe'+i);
      await wait(async()=>(await text(p)).includes('GOT-'+i+'eborp'));
    }
    const after=await all();
    assert.notEqual(after[0].origin,after[0].start);
    assert.equal(after[1].origin,after[1].start);
    assert(after.every(v=>v.id===s.id && v.input && v.frames.some(m=>m.kind==='stream' && m.from===0)));
    save('after',after);
    console.log('recovered',after.map(v=>[v.label,v.origin===v.start,v.frames.map(m=>m.kind)]));
  }
  save('report',{off,restart,shown,answered,before,old,current:s.child.pid,seat:s.id,after:ids(pids)});
  console.log('PASS',delay,{off,restart,shown,answered});
}
async function guards(s) {
  const endpoint='/api/sessions/'+s.id+'/lock';
  const lock=await (await s.api('POST',endpoint,{owner:'test-holder'})).json();
  assert(lock.key);
  try {
    const pages=[s.page], probes=[];
    const cases=['locked','gone','pending','changed'];
    for(let i=1;i<cases.length;i++) {
      const p=await s.browser.newPage({viewport:{width:1150,height:800}});
      await p.goto(s.base+'/?token='+s.token+'&session='+s.id);
      pages.push(p);
    }
    const old=s.child.pid;
    for (const [i,p] of pages.entries()) {
      await wait(()=>usable(p));
      probes.push(await instrument(s,p,cases[i],true));
      if (!i) continue;
      // Simulate only the response to a given page's list poll, after the
      // real restarted server is responding. The PTY and store stay intact.
      await p.route(url=>url.pathname==='/sessions',async route=>{
        if(s.child.pid===old) return route.continue();
        const list=await s.list();
        if(i===1) list[0].id='other-seat';
        if(i===2) list[0].profile_pending=true;
        if(i===3) list[0].assignment='changed';
        return route.fulfill({json:list});
      });
    }
    await s.stop('kill');
    await sleep(22000);
    await s.start();
    await wait(()=>usable(pages[0]),11000,'locked page');
    await wait(async()=>(await Promise.all(probes.slice(1).map(f=>f()))).every(v=>v.trace.some(e=>e.event==='hold')),11000,'hold');
    const views=await Promise.all(probes.map(f=>f()));
    s.write('guards.json',JSON.stringify(views,null,2));
    for(const v of views.slice(1)){
      assert(!v.input&&!v.socket);
      assert.equal(v.origin,v.start);
      assert(!v.trace.some(e=>e.event==='auto-attach'));
      assert(!v.frames.some(e=>e.kind==='session'));
    }
    assert(await pages[0].evaluate(()=>inputReadOnly() && !sendInput("echo not-allowed\r",true,false)));
    assert(!fs.readFileSync(s.file('stream')).includes('not-allowed'));
    console.log('PASS locked stays read-only; missing, pending and changed assignment held');
  }finally{
    if(!s.exitInfo()) await s.api('DELETE',endpoint,{}, {'X-BT-Operation-Key':lock.key});
  }
}

async function agents(s,tool,n) {
  const collect=await instrument(s,s.page,tool,true);
  const origin=(await collect()).start;
  // Replace the previous lab's reload fallback with an assertion.
  s.rejoin=async()=>{
    await wait(()=>usable(s.page),12000,'no automatic reattach');
    const state=await collect();
    assert.equal(state.origin,origin);
    assert.equal(state.id,s.id);
    assert.equal(state.active,s.id);
    return 'auto';
  };
  await launch(s,tool);
  for(let i=1;i<=n;i++) {
    await run(s,tool,i,'kill');
    const state=await collect();
    s.write('trace-'+i+'.json',JSON.stringify(state,null,2));
    assert.equal(state.trace.filter(e=>e.event==='auto-attach').length,i);
    assert.equal(state.frames.filter(e=>e.kind==='session' && e.id===s.id).length,i);
    assert.equal(state.frames.filter(e=>e.kind==='stream' && e.from===0).length,i);
    assert.equal(state.origin,origin);
    assert(state.input && state.live);
  }
}
(async()=>{
  const s=await lab();
  try {
    console.log('chrome',s.browser.version());
    const arg=process.argv[2];
    if (['claude','codex'].includes(arg)) await agents(s,arg,Number(process.argv[3]||3));
    else if(arg==="guards") await guards(s);
    else await controls(s, Number(arg||30000));
  } catch(e) {
    s.write('diagnostic.txt',await s.rows());
    throw e;
  } finally { await s.close(); }
})().then(()=>process.exit(0)).catch(e=>{console.error(e);process.exit(1)});

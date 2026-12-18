// macOS, only when explicitly invoked on a workstation with both CLI logins.
// No history, credentials, commands from the user's existing sessions or API keys
// are needed. Local browser evidence stays under the disposable run directory.
const fs=require('node:fs'), path=require('node:path'), os=require('node:os');
const {execFileSync}=require('node:child_process');
const {randomBytes}=require('node:crypto');
const {lab,ids,wait,win,sleep,assert,readStore}=require('./lab.cjs');

function agent(s,tool) {
  const shell=s.attached[0].pid;
  const child=execFileSync('ps',['-axo','pid=,ppid=,comm='],{encoding:'utf8'}).trim().split('\n')
    .map(l=>l.trim().split(/\s+/)).find(a=>+a[1]===shell && path.basename(a.at(-1))===tool);
  assert(child,'cannot identify agent');
  return +child[0];
}
async function screen(s,stage){
  const text=await s.rows();
  // Private originals. Only reviewed crops of the actual rendered rows may be shared.
  s.write(stage+'.txt',text);
  await s.page.screenshot({path:s.file(stage+'.png')});
  return text;
}
async function run(s,tool,i,mode){
  const name=tool+'-'+i;
  const write=(n,v)=>s.write('home/'+n,v);
  const file=n=>s.file('home/'+n);
  write('gate','#!/bin/bash\nset -eu\n: > "armed-$1"\nfor n in {1..240}; do if test -s "nonce-$1"; then cat "nonce-$1"; exit; fi; sleep 0.25; done\nexit 1\n');
  write('proof','#!/bin/bash\nset -eu\ntest "$2" = "$(cat "nonce-$1")"\nprintf "%s\\n" "$2" > "proof-$1"\necho "DONE-$1-$2"\n');
  for(const script of ['gate','proof']) fs.chmodSync(file(script),0o700);
  const pids=[s.sup.pid,s.attached[0].pid,agent(s,tool)];
  const before=ids(pids);
  assert(before.every(([,t])=>t));
  const r={name,mode,seat:s.id,generation:s.attached[0].generation,old:ids([s.child.pid])[0],before};
  await s.type('Test '+i+'. Run ./gate '+i+' alone and wait for its output. In a separate next shell tool call run ./proof '+i+' TOKEN replacing TOKEN with that literal output. No chaining. Reply only with the second command output.');
  await wait(()=>fs.existsSync(file('armed-'+i)),60000,'gate did not start');
  await sleep(300);
  await screen(s,name+'-before');
  r.stop=await s.stop(mode);
  r.off=Date.now();
  assert.equal(ids([r.old[0]])[0][1],null);
  r.nonce=randomBytes(5).toString('hex');
  write('nonce-'+i,r.nonce+'\n');
  r.issued=Date.now();
  console.log('OFF',name,mode,r.old,r.off);
  await wait(()=>fs.existsSync(file('proof-'+i)),28500,'no proof while bt down');
  r.proved=Date.now();
  assert.equal(fs.readFileSync(file('proof-'+i),'utf8').trim(),r.nonce);
  r.during=ids(pids);
  assert.deepEqual(r.during,before);
  console.log('PROOF',name,r.proved-r.off,r.during);
  await sleep(Math.max(0,30000-(Date.now()-r.off)));
  assert.equal(ids([r.old[0]])[0][1],null);
  r.restart=Date.now();
  await s.start();
  r.new=ids([s.child.pid])[0];
  assert.notEqual(r.old[0],r.new[0]);
  r.join=await s.rejoin();
  await wait(async()=>(await s.rows()).includes('DONE-'+i+'-'+r.nonce),12000,'proof absent on screen');
  r.display=Date.now();
  r.attach=s.attached.at(-1);
  assert.equal(r.attach.id,r.seat);
  assert.equal(r.attach.generation,r.generation);
  assert.equal(r.attach.attach.pid,r.new[0]);
  assert((await s.list()).find(x=>x.id===s.id)?.alive);
  const restored=await screen(s,name+'-replay');
  assert(!restored.includes('previous shell and its programs ended'));
  const challenge=randomBytes(3).toString('hex');
  await s.type('Test '+i+'. Reply with the single word LIVE immediately followed by '+challenge+' with no space. No tools.');
  await wait(async()=>(await s.rows()).includes('LIVE'+challenge),30000,'new reply missing');
  r.answered=Date.now();
  r.live='LIVE'+challenge;
  await sleep(650);
  await screen(s,name+'-after');
  r.after=ids(pids);
  assert.deepEqual(r.after,before);
  // Independently compare the complete byte history, not ANSI-stripped text.
  const target=fs.statSync(s.file('stream')).size;
  await wait(()=>{
    const index=readStore(s.dir)?.index?.sessions[0]?.history;
    if(!index || index.end < target) return false;
    assert.equal(index.from,0);
    const saved=fs.readFileSync(s.file('history/'+index.file)).subarray(16,16+index.end);
    assert(saved.equals(fs.readFileSync(s.file('stream')).subarray(0,index.end)),'history mismatch');
    r.compared=index.end;
    return true;
  },25000,'history not persisted');
  s.write(name+'.json',JSON.stringify(r,null,2));
  console.log('PASS',JSON.stringify(r));
}
async function launch(s,tool) {
  assert(!win && ['codex','claude'].includes(tool));
  s.write('home/go','export HOME="'+os.homedir()+'"\nexec '+(tool==='codex'?'codex --dangerously-bypass-approvals-and-sandbox -c model_reasoning_effort=\'"low"\'':'claude --dangerously-skip-permissions --no-chrome --strict-mcp-config --tools Bash')+'\n');
  await s.type('bash go');
  await wait(async()=>{
    const v=await s.rows();
    if(v.includes('Update now') && v.includes('esc skip')) {await s.page.keyboard.press('Escape');await sleep(800)}
    if(v.includes('Yes, I trust this folder') && v.includes(s.home) && v.includes('❯ No, exit')) {
      await s.page.keyboard.press('ArrowDown');await s.page.keyboard.press('Enter');await sleep(800)
    }
    return v.includes('YOLO mode')||v.includes('bypass permissions on');
  },25000,'inspect CLI startup');
  await s.type('Terminal integration test. Reply only with WARM291. Do not call tools.');
  await wait(async()=>(await s.rows()).split('WARM291').length>=3,30000,'check CLI login or usage');
}
module.exports={run,launch};
if(require.main===module)(async()=>{
  const tool=process.argv[2];
  assert(['codex','claude'].includes(tool));
  const s=await lab();
  try {
    await launch(s,tool);
    for(let i=1;i<=6;i++) await run(s,tool,i,i<=3?'normal':'kill');
  }finally{
    await screen(s,'last').catch(()=>{});
    await s.close();
  }
})().then(()=>process.exit(0)).catch(e=>{console.error(e);process.exit(1)});

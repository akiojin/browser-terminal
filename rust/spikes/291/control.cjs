const fs=require('node:fs');
const {lab,wait,ids,win,sleep,readStore,assert}=require('./lab.cjs');
const baseline=process.argv.includes('baseline');
async function main(){
 const s=await lab(baseline);
 try {
  console.log('browser',s.browser.version());
  s.write('ticks.cjs',[
   "const fs=require('fs'),dir=process.env.BT_CONF_DIR;",
   "fs.writeFileSync(dir+'/pid',String(process.pid));",
   "console.log('TICKS-'+process.pid);",
   "let i=0;setInterval(()=>{",
   " if(fs.existsSync(dir+'/go')&&!global.sent){for(let n=0;n<10000;n++)console.log('item-'+n+'-abcdefghijklmnopqrst');global.sent=true;}",
   " console.log('count-'+(++i)+'-'+process.pid);fs.writeFileSync(dir+'/count',String(i));",
   "},250);",
   "process.stdin.on('data',b=>console.log('answer-'+b.toString().trim().split('').reverse().join('')));",
   // A new process queries the PTY at this instant. Node on Windows did not
   // emit a resize event in the first run. Don't infer the width from events.
   "process.stdin.on('data',b=>{if(b.toString().trim()==='size')require('child_process').execFileSync(process.execPath,['-e',\"console.log('actual-cols-'+process.stdout.columns)\"],{stdio:['ignore','inherit','inherit']})});",
  ].join('\n'));
  await s.type(win?'node "$env:BT_CONF_DIR/ticks.cjs"':'node "$BT_CONF_DIR/ticks.cjs"');
  await wait(()=>fs.existsSync(s.file('pid')));
  const pid=+fs.readFileSync(s.file('pid'));
  const pids=baseline?[pid]:[s.sup.pid,s.attached[0].pid,pid];
  const before=ids(pids);
  await wait(async()=>(await s.rows()).includes('count-'));
  await s.browser.close(); await s.open();
  await wait(async()=>(await s.rows()).includes('count-'));
  assert.deepEqual(ids(pids),before);
  await s.type('a123');
  await wait(async()=>(await s.rows()).includes('answer-321a'));
  console.log('Browser-only restart OK',before);
  for(const mode of baseline?['normal']:['normal','kill']) {
    const old=s.child.pid;
    await s.stop(mode);
    const count=()=>Number(fs.readFileSync(s.file('count')));
    const from=count();
    s.write('go','1');
    await sleep(3500);
    const to=count();
    const during=ids(pids);
    await s.start();
    const how=await s.rejoin();
    console.log({mode,old,current:s.child.pid,seat:s.id,how,from,to,during,after:ids(pids)});
    if(baseline) {
      assert.equal(ids([pid])[0][1],null);
      await s.type(win?"'new-'+(22+11)":"echo new-$((22+11))");
      await wait(async()=>(await s.rows()).includes('new-33'));
      console.log('Baseline: same tab, child gone, replacement shell accepts input'); break;
    }
    assert(to>from);
    assert.deepEqual(during,before);
    assert.deepEqual(ids(pids),before);
    const info=s.attached.at(-1);
    assert.equal(info.generation,s.attached[0].generation);
    assert.equal(info.id,s.id);
    await wait(async()=> (await s.rows()).includes('count-'+to+'-'+pid),15000,'gap not on screen');
    await s.type('b456');
    await wait(async()=>(await s.rows()).includes('answer-654b'));
    const oldWidth=await s.page.evaluate(()=>term.cols);
    await s.page.setViewportSize({width:mode==='normal'?920:1140,height:800});
    await wait(async()=>await s.page.evaluate(()=>term.cols)!==oldWidth,6000,'browser resize');
    await sleep(500);
    const width=await s.page.evaluate(()=>term.cols);
    await s.type('size');
    await wait(async()=>(await s.rows()).includes('actual-cols-'+width),6000,'PTY width expected '+width);
    console.log('width',oldWidth,'->',width,'confirmed by child');
    const end=fs.statSync(s.file('stream')).size;
    await wait(()=>{
      const ref=readStore(s.dir)?.index.sessions[0]?.history;
      if(!ref||ref.end<end)return false;
      const saved=fs.readFileSync(s.file('history/'+ref.file)).subarray(16,16+ref.end);
      assert(saved.equals(fs.readFileSync(s.file('stream')).subarray(0,ref.end)));
      console.log('stream matched',saved.length,'bytes',info);
      return true;
    },18000,'checkpoint');
  }
  if(!baseline) {
    const result=await s.api('POST','/sessions/'+s.id+'/close',{});
    assert(result.ok);
    await wait(()=>ids(pids).every(([,t])=>t===null),8000,'close left processes');
    console.log('close: supervisor, shell, child all gone');
  }
 }catch(e){console.error((await s.rows()).split('\n').slice(-10));throw e}
 finally{await s.close()}
}
main().then(()=>process.exit(0)).catch(e=>{console.error(e);process.exit(1)});

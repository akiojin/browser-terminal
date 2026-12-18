// Only a private temporary config, random port, separate browser and one seat.
const fs = require('node:fs'), os = require('node:os'), path = require('node:path');
const {spawn, execFileSync} = require('node:child_process');
const {randomUUID,randomBytes} = require('node:crypto');
const {once} = require('node:events');
const assert = require('node:assert/strict');
const {chromium} = require('../../conformance/node_modules/playwright-core');
const {sleep,request,interruptServer,readStore} = require('../../conformance/lib');
const win = process.platform === 'win32';
const exe = name => path.resolve(__dirname, '../../target/debug', name + (win?'.exe':''));
const helper=exe('examples/supervisor291');
function ids(pids) {
  return execFileSync(helper,['identity', ...pids.map(String)],{encoding:'utf8'}).trim().split('\n').map(x=>JSON.parse(x));
}
async function wait(f,ms=10000,why='timeout') {
  const end=Date.now()+ms;
  do { const v=await f(); if(v) return v; await sleep(80); } while(Date.now()<end);
  throw Error(why);
}
async function lab(baseline=false) {
  const dir=fs.realpathSync(fs.mkdtempSync(path.join(win?os.tmpdir():'/tmp','bt291-')));
  const file=n=>path.join(dir,n);
  const write=(n,v)=>fs.writeFileSync(file(n),v,{mode:0o600});
  const token=randomBytes(24).toString('hex');
  const listener=require('node:net').createServer().listen(0,'127.0.0.1');
  await once(listener,'listening');
  const port=listener.address().port;
  listener.close();
  const home=file('home');
  fs.mkdirSync(home);
  const env={...process.env, BT_NO_TRAY:'1',BT_CONF_DIR:dir,HOME:home,SHELL:'/bin/bash',
    LANG:'en_US.UTF-8',LC_ALL:'en_US.UTF-8',TERM:'xterm-256color',BASH_SILENCE_DEPRECATION_WARNING:'1'};
  for (const k of ['BT291_DIR','ENV','BASH_ENV','PROMPT_COMMAND','PS1','TERM_PROGRAM','XDG_CONFIG_HOME','CLAUDECODE','CODEX_THREAD_ID','CODEX_SHELL','CODEX_CI','CODEX_INTERNAL_ORIGINATOR_OVERRIDE','BROWSER_TERMINAL_SESSION']) delete env[k];
  write('home/.bash_profile','cd "$HOME"\nexport PS1="bt$ "\nexport PATH="'+process.env.PATH+'"\n');
  write('config.toml',['port = '+port,'token = "'+token+'"','bind = "127.0.0.1"','api_enabled = true','tray_enabled = false',
    'persist_sessions = true',...(win?[]:['shell = "/bin/bash"'])].join('\n')+'\n');
  const s={base:'http://127.0.0.1:'+port,token,dir,home,file,write,attached:[],env,baseline};
  s.api=(method,p,body,headers)=>request(s,method,p,{body,headers,signal:AbortSignal.timeout(4000)});
  s.list=async()=>await (await s.api('GET','/sessions')).json();
  s.start=async()=>{
    const child=spawn(exe(baseline?'bt-baseline':'browser-terminal'),['--config',file('config.toml')],{env,cwd:dir,windowsHide:true,stdio:['ignore','pipe','pipe']});
    s.child=child;
    let output='';
    for(const stream of [child.stdout,child.stderr])stream.on('data',x=>{output+=x});
    s.exited=once(child,'exit').then(([code,signal])=>({code,signal}));
    s.exitInfo=()=>child.exitCode!==null||child.signalCode?{code:child.exitCode,signal:child.signalCode}:null;
    await wait(async()=>{
      if(s.exitInfo()) throw Error('bt stopped '+JSON.stringify(s.exitInfo())+' '+output.slice(-300));
      try {return (await s.api('GET','/sessions')).status===200} catch {return false}
    },20000,'bt startup');
    return child.pid;
  };
  s.stop=async(mode)=>{
    if(mode==='kill') { s.child.kill('SIGKILL'); return await s.exited; }
    const result=await interruptServer(s);
    assert.equal(result?.code,0,'bt failed graceful shutdown');
    return result;
  };
  s.rows=async()=>s.page.evaluate(()=>Array.from(document.querySelectorAll('#term > .trow'),x=>x.textContent.trimEnd()).join('\n'));
  s.connected=async()=>s.page.evaluate(id=>sessionId===id && ws?.readyState===1 && document.querySelector('#tabs .active')?.dataset.id===id,s.id);
  s.type=async line=>{
    await s.page.locator('#ime').focus();
    await s.page.keyboard.type(line,{delay:4});
    await sleep(120);
    await s.page.keyboard.press('Enter');
  };
  s.rejoin=async()=>{
    let how='auto';
    try { await wait(s.connected,win?11000:5500); }
    catch {how='reload';await s.page.reload();await wait(s.connected);}
    return how;
  };
  s.open=async()=>{
    s.browser=await chromium.launch({headless:true,channel:win?'msedge':'chrome'});
    s.page=await s.browser.newPage({viewport:{width:1150,height:800}});
    await s.page.goto(s.base+'/?token='+token+'&session='+s.id);
    await wait(s.connected,15000,'open tab');
  };
  s.close=async()=>{
    if(s.browser)await s.browser.close();
    if(s.child&&!s.exitInfo()){
      if(s.id)await s.api('POST','/sessions/'+s.id+'/close',{}).catch(()=>{});
      if(s.sup)await wait(()=>s.sup.exitCode!==null,4000).catch(()=>{});
      if(!s.exitInfo())s.child.kill('SIGKILL');
      await s.exited;
    }
    if(s.sup && s.sup.exitCode===null && s.sup.signalCode===null) s.sup.kill('SIGKILL');
  };
  try {
    if(!baseline){
      env.BT291_DIR=dir;
      write('secret',randomBytes(32).toString('hex')); write('pipe-id',randomUUID());
      const sup=s.sup=spawn(helper,[],{env,cwd:dir,windowsHide:true,detached:!win,stdio:['ignore','pipe','pipe']});
      sup.stderr.on('data',d=>process.stderr.write(d));
      let ready=false;
      require('node:readline').createInterface({input:sup.stdout}).on('line',x=>{
        if(x==='ready')ready=true;
        else if(x.startsWith('{'))s.attached.push(JSON.parse(x));
      });
      await wait(()=>ready,8000,'supervisor startup');
    }
    await s.start();
    const made=await s.api('POST','/api/sessions',{name:'spike-291'});
    assert.equal(made.status,200,'create');
    s.id=(await made.json()).id;
    await s.open();
    await wait(async()=>win?/PS .*?>/.test(await s.rows()):(await s.rows()).includes('bt$'),20000,'first prompt');
    console.log('lab',dir,'bt',s.child.pid,'supervisor',s.sup?.pid,'session',s.id,s.attached);
    return s;
  }catch(e){await s.close(); throw e}
}
module.exports={lab,ids,wait,win,sleep,readStore,assert};

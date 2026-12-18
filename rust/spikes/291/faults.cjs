// Unix fault injection. Only the specific processes created in this fixture.
const {lab,ids,wait,sleep,readStore,assert}=require('./lab.cjs');
const fs=require('node:fs'),net=require('node:net');
async function fake(s,op,version=1){
 const [[pid,created]]=ids([process.pid]);
 const bytes=Buffer.from(JSON.stringify({owner:{pid,created:Number(created)},version,generation:'stale',
    secret:fs.readFileSync(s.file('secret'),'utf8'),op}));
 const head=Buffer.alloc(4);head.writeUInt32LE(bytes.length);
 const socket=net.connect(s.file('socket'));
 socket.write(Buffer.concat([head,bytes]));
 const chunks=[];
 for await(const b of socket)chunks.push(b);
 return JSON.parse(Buffer.concat(chunks).subarray(4)).error;
}
async function lock(s){
 assert.match(await fake(s,'Probe',7),/protocol/);
 assert.match(await fake(s,'Close'),/stale/);
 const cp={id:s.id,restore:true,start:0,end:0,digest:'',binding:null,lock:null};
 const spec={program:'',args:[],cwd:s.dir,env:[],unset:[],cols:80,rows:24};
 assert.match(await fake(s,{Attach:[cp,spec]}),/already owned/);
 console.log('version, second bt and stale close refused');
 const route='/api/sessions/'+s.id+'/lock';
 const holder=async()=> (await s.api('POST',route,{owner:'test'})).json();
 const hdr=k=>({'X-BT-Operation-Key':k});
 const old=await holder();
 assert(old.key);
 assert((await s.api('DELETE',route,{},hdr(old.key))).ok);
 const current=await holder();
 assert(current.key);
 await s.stop('normal');
 const index='sessions.index.json', bytes=fs.readFileSync(s.file(index));
 const forged=JSON.parse(bytes);
 forged.sessions[0].lock=null;
 s.write(index,JSON.stringify(forged));
 await assert.rejects(s.start(),/refused restore/);
 s.write(index,bytes);
 await s.start();
 const input=k=>s.api('POST','/api/exec',{session:s.id,expected_session:s.id,expected_name:'spike-291',command:'echo lab$((6*7))'},hdr(k));
 assert.equal((await input(old.key)).status,409);
 assert.equal((await input(current.key)).status,200);
 await wait(()=>fs.readFileSync(s.file('stream')).includes('lab42'));
 assert((await s.api('DELETE',route,{},hdr(current.key))).ok);
 console.log('stale store refused, old key rejected, valid key works');
}
async function natural(s){
 await s.type('sleep 2; echo tail-$((50+8)); exit');
 await sleep(100);
 await s.stop('normal');
 await sleep(3000);
 assert.equal(ids([s.attached[0].pid])[0][1],null);
 await s.start();
 await wait(async()=>!(await s.list()).length);
 await wait(()=>readStore(s.dir)?.store.past_sessions?.length===1);
 const past=readStore(s.dir).store.past_sessions[0];
 assert.equal(past.id,s.id);
 assert.equal(Buffer.from(past.scrollback,'base64').toString().split('tail-58').length,2);
 console.log('natural exit while disconnected: 1 past seat, tail once');
}
async function lost(s){
 await wait(()=>readStore(s.dir)?.sessions[0]?.alive);
 s.sup.kill('SIGKILL');
 await wait(()=>s.exitInfo());
 assert.equal(s.exitInfo().code,75);
 await assert.rejects(s.start(),/refused restore/);
 await wait(()=>ids([s.attached[0].pid])[0][1]===null);
 assert.equal(readStore(s.dir).sessions[0].alive,true);
 console.log('loss of supervisor: shell gone, bt exits 75, no silent replacement');
}
(async()=>{
 for(const test of [lock,natural,lost]){
   const s=await lab();
   try {await test(s);}finally{await s.close()}
 }
})().then(()=>process.exit(0)).catch(e=>{console.error(e);process.exit(1)});

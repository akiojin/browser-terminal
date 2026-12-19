// Comparison build only. Exercise the product emulator, not a VT model.
'use strict';
const assert = require('node:assert/strict');
const test = require('node:test');
const fs = require('node:fs');
const path = require('node:path');
const html = fs.readFileSync(path.resolve(__dirname, '../../../src/ui.html'), 'utf8');
const part = (from, to) => html.slice(html.indexOf(from), html.indexOf(to));
const {TermCore, tcKeySeq, tcKeypadSeq, mouseReport} = new Function(
  part('/* === TERM-CORE-BEGIN', '/* === TERM-CORE-END') +
  part('function mouseTracking(', 'class SyncScan') +
  '\nreturn {TermCore,tcKeySeq,tcKeypadSeq,mouseReport}')();
const {capture, restore, boundary, Gate, notices} = require('./terminal.cjs');
const seat = {area:'one', birth:'first', id:'tab', assignment:2, lock:'a'};
const terminal = () => new TermCore(36, 8, {scrollbackLimit:40});
const ref = '\x1b]7373;bt;image;7;24;17;;;1;1\x07';
const polar = '\x1b[?1;66;1004;1002;1006;2004;2026h\x1b[?25l\x1b[4h\x1b[2;7r\x1b[?6h\x1b[5 q';
const prefix = 'main\x1b[34m' + ref + '\x1b7\x1b[?1049h' + polar +
    '\x1b[3g\x1b[4G\x1bH\x1b(0\x1b)0\x0e\x1b[>3u\x1b[<u\x1b[>4;2m';
const keys = t => Buffer.from([
  tcKeySeq('Enter',{shift:true},t.appCursor),tcKeySeq('ArrowUp',{ctrl:true},t.appCursor),
  tcKeySeq('ArrowRight',{},t.appCursor), t.appKeypad ? tcKeypadSeq('Numpad4','4') : '4',
  t.focusReport ? '\x1b[I' : '', mouseReport(t.mouseModes,{kind:'down', button:0, col:2, row:4}),
  t.pastePayload('text')
].join(''));
const view = t => [t.screenText(), t.historyText(), t.cx, t.cy, t.altActive,
  t.style, t.saved, t.altSaved, t.wrapPending, t.cursorShape, t.cursorBlink, t.cursorVisible,
  t.insertMode,t.originMode,t.wrapMode,t.scrollTop,t.scrollBottom,t.tabStops,
  t.g0,t.g1,t.gl,t.syncUpdate,t.imagesAt(t.scrollback.length),keys(t)];

test('modes outlive their setting bytes, alternate screen, saved main grid, image and resize', () => {
  const live=terminal();
  live.feed(prefix + ('界lqk\r\n'.repeat(12000)) + '\x1b[2J\x1b[Hx');
  const index = 1000000;
  const saved=capture(live,seat,index);
  const later=restore(terminal,saved.record,saved.witness,seat,index);
  assert.deepEqual(view(later),view(live));
  assert.deepEqual(saved.record.keys,{kitty:false,flags:0,stack:[],depth:0,modifyOtherKeys:0});
  for(const text of ['\u0301\x1b[3b','\tq\x1b[?2026l','\x1b[?1049l\x1b8']) {
    live.feed(text); later.feed(text);
    assert.deepEqual(view(later),view(live));
  }
  assert.equal(later.imagesAt(later.scrollback.length)[0].id,7);
  for (const cols of [20,62,36]) {
    later.resize(cols,8); live.resize(cols,8);
    assert.deepEqual(view(later),view(live));
  }
});

test('rewind to the last whole UTF-8 or VT boundary, silence replay-only side effects',()=>{
  for (const suffix of ['界','\x1b[?2004h', ref, '\x1b]52;c;dGVzdA==\x07','\x1b[?u']) {
    const bytes=Buffer.from('one'+suffix);
    for(let cut=4;cut<bytes.length;cut++) {
      const t=terminal();
      const at=boundary(t,bytes.subarray(0,cut));
      assert.equal(at,3);
      const {record,witness}=capture(t,seat,at);
      const replies=[];
      const resume=restore(terminal,record,witness,seat,at);
      resume.onResponse=resume.onClipboard=x=>replies.push(x);
      const tail=Buffer.concat([bytes.subarray(at),Buffer.from('\x1b[?u')]);
      resume.replay(at,tail);
      const uninterrupted=terminal(); uninterrupted.feed('one'+suffix+'\x1b[?u');
      assert.deepEqual(view(resume),view(uninterrupted));
      assert.deepEqual(replies,[]);
      assert.throws(()=>resume.replay(at,tail));
      resume.feed('\x1b[?u');
      assert.deepEqual(replies,['\x1b[?0u']);
    }
  }
});

test('unknown or incomplete state, wrong incarnation, bad witness and moved cursor are holds',()=>{
  const t=terminal(); t.feed('X'.repeat(36));
  const {record,witness}=capture(t,seat,36);
  const restored=restore(terminal,record,witness,seat,36);
  assert(restored.wrapPending);
  restored.feed('z'); t.feed('z'); assert.deepEqual(view(restored),view(t));
  for(const change of [{version:2},{extra:true},{state:Buffer.alloc(0)},{keys:{flags:3}}])
    assert.throws(()=>restore(terminal,{...record,...change},witness,seat,36));
  assert.throws(()=>restore(terminal,record,witness,{...seat,birth:'new'},36));
  assert.throws(()=>restore(terminal,record,witness,seat,37));
  assert.throws(()=>restore(terminal,record,'unknown',seat,36));
  t.unsupportedMode=true;
  assert.throws(()=>capture(t,seat,37));
  delete t.unsupportedMode;
  t.feed('\x1b[?'); assert.throws(()=>capture(t,seat,37));
});

test('loss is visible before a safe resume, even when nothing remains',()=>{
  const event={unit:'raw',from:80,evicted_to:140,resume:null};
  const early=notices(event);
  for(const target of ['cli','resume','audit']) {
    assert.deepEqual(early[target],{unit:'raw',from:80,to:null,evicted:60,skipped:null,total:null,hold:true});
    assert.deepEqual(notices({...event,resume:144})[target],
      {unit:'raw',from:80,to:144,evicted:60,skipped:4,total:64,hold:true});
    assert.equal(notices(null)[target].total,null);
  }
  assert.throws(()=>notices({...event,resume:120}));
  assert.throws(()=>notices({...event,unit:'mixed'}));
});

test('WS and HTTP stay closed through stale approval, failed sync or authority change',()=>{
  let current={...seat,authorized:true};
  const g=new Gate(seat,()=>current);
  for(const reason of ['unknown-version','unlisted-mode','gap']) {
    g.hold(reason);
    assert.equal(g.reason,reason);
    for(const via of ['ws','http']) assert.equal(g.enqueue(via,'test'),false);
  }
  for(const change of [{lock:'other'},{assignment:7},{authorized:false},{birth:'other'}]){
    current={...seat,authorized:true,...change};
    assert.throws(()=>g.reset());
  }
  current={...seat,authorized:true};
  const stale=g.reset(); const fresh=g.reset();
  const {record,witness}=capture(terminal(),seat,0);
  assert(!g.sync(stale,terminal,record,witness));
  assert(!g.sync(fresh,terminal,record,'screen-only'));
  assert.equal(g.reason,'restart-required');
  const pending=g.reset(); current.authorized=false;
  assert(!g.sync(pending,terminal,record,witness));
  current.authorized=true;
  const approved=g.reset();
  assert(g.sync(approved,terminal,record,{ticket:approved,witness,start:0}));
  assert(g.enqueue('ws','old') && g.enqueue('http','stale'));
  g.hold('gap');
  const replay=g.reset();
  assert(!g.sync(replay,terminal,record,{ticket:approved,witness,start:0}));
  const next=g.reset();
  assert(g.sync(next,terminal,record,{ticket:next,witness,start:0}));
  assert.deepEqual(g.take(),[]);
  assert(g.enqueue('http','new'));
  current.lock='changed';
  assert.deepEqual(g.take(),[]);
  assert(!g.enqueue('ws','other'));
});

test('a replay gap revokes input and only a fresh, verified reset can clear a hold',()=>{
  const g=new Gate(seat,()=>({...seat,authorized:true}));
  const t=terminal();
  t.feed(polar);
  const {record,witness}=capture(t,seat,42);
  assert(!g.enqueue('ws','early'));
  assert(g.resume(terminal,record,witness,42));
  assert(g.enqueue('ws','queued'));
  assert.equal(g.replay(43,Buffer.from('gap')),false);
  assert.equal(g.reason,'gap-or-duplicate');
  assert.deepEqual(g.take(),[]);
  assert(!g.resume(terminal,record,witness,42));
  assert(!g.enqueue('http','lost'));
  const ticket=g.reset();
  assert(!g.sync(ticket,terminal,record,{ticket,witness,start:43}));
  assert(!g.sync(ticket,terminal,record,{ticket,witness,start:42}));
  assert(!g.enqueue('ws','held'));
});

test('same screen after over 8 MiB is insufficient evidence of paste or cursor mode',()=>{
  const t=terminal();
  t.feed('\x1b[?1;2004h'+'\0'.repeat(8*1024*1024+1));
  const other=terminal();
  assert.equal(t.screenText(),other.screenText());
  assert.notDeepEqual(keys(t),keys(other));
  const at=8*1024*1024+Buffer.byteLength('\x1b[?1;2004h')+1;
  const {record,witness}=capture(t,seat,at);
  const after=restore(terminal,record,witness,seat,at);
  assert.deepEqual(keys(after),keys(t));
  if(process.platform==='darwin') {
    const result=require('node:child_process').spawnSync('python3',['-c',[
      'import sys, os, pty, tty, signal','signal.alarm(3)',
      'm,s=pty.openpty()','tty.setraw(s)','b=sys.stdin.buffer.read()','os.write(m,b)',
      'sys.stdout.buffer.write(os.read(s,len(b)))'
    ].join('\n')],{input:keys(after)});
    assert.equal(result.status,0);
    assert.deepEqual(result.stdout,keys(t));
  }
});

// BT-009 FR-51/52. In-memory comparison fixture only. Never load an
// arbitrary V8 payload from the network or disk. The independent witness
// is held by the same trial, apart from the simulated writer's record.
'use strict';
const {serialize, deserialize} = require('node:v8');
const {createHash} = require('node:crypto');
const {isDeepStrictEqual: same} = require('node:util');
const fields = ('scrollbackLimit termFg termBg cols rows scrollback grid altGrid keepScreen altActive ' +
  'cx cy wrapPending style saved altSaved scrollTop scrollBottom insertMode wrapMode originMode ' +
  'cursorShape cursorBlink focusReport appKeypad tabStops appCursor cursorVisible bracketedPaste ' +
  'syncUpdate syncClosed mouseModes g0 g1 gl link lastCell lastCellRow lastChar sbAdded sbDropped sbFolds ' +
  'sbEpoch histMarks histBroken histOldest fed whole').split(' ');
// Recreate page-local callbacks and caches. A ground-state boundary
// needs no parser scratch, clipboard, bell or pending terminal response.
const transient = ('rowVer onResponse onClipboard onImageRefused onCellSize bells csiInter state escBuf ' +
  'csiPrefix oscBuf oscKind oscMax oscOver replayGuard printed escapes').split(' ');
const known = new Set([...fields,...transient]);
const keys = {kitty:false,flags:0,stack:[],depth:0,modifyOtherKeys:0};
const offset = n => Number.isSafeInteger(n) && n>=0;
const check = (ok, reason='unverified-state') => { if (!ok) throw Error(reason); };
function validate(t) {
  check(t.state==='ground' && !t.replayGuard,'partial-control');
  check(Object.keys(t).every(k=>known.has(k)) && fields.every(k=>Object.hasOwn(t,k)), 'unlisted-mode');
  check([...t.mouseModes].every(m=>[1000,1002,1003,1006].includes(m)), 'unlisted-mode');
}
function witness({version,seat,start,keys,state}) {
  return createHash('sha256').update(JSON.stringify([version,seat,start,keys])).update(state).digest('hex');
}
function capture(term, seat, start) {
  validate(term);
  check(offset(start));
  // One graph preserves row metadata (wrapping, prompts and image
  // references), the last composing cell and references to its row.
  const state=serialize(Object.fromEntries(fields.map(k=>[k,term[k]])));
  check(state.length<=16*1024*1024,'oversize-state');
  const record={version:1,seat:structuredClone(seat),start,keys:structuredClone(keys),state};
  return {record,witness:witness(record)};
}

// Scan just the pending converted bytes. The last UTF-8 character or
// escape string may still be split. Leave the original at a safe point.
function boundary(term, bytes) {
  validate(term);
  const text=new TextDecoder('utf-8',{fatal:true,ignoreBOM:true}).decode(bytes,{stream:true});
  const parser=new term.constructor(term.cols,term.rows,{scrollbackLimit:1});
  let at=0, safe=0;
  for (const ch of text) {
    parser.feed(ch);
    at+=Buffer.byteLength(ch);
    if (parser.state==='ground') safe=at;
  }
  term.feed(bytes.subarray(0,safe).toString('utf8'));
  validate(term);
  return safe;
}

function restore(factory, record, expected, seat, start) {
  check(record.version===1,'unknown-version');
  check(Object.keys(record).length===5 && same(record.keys,keys),'unlisted-mode');
  check(same(record.seat,seat) && offset(start) && start===record.start);
  check(Buffer.isBuffer(record.state) && record.state.length<=16*1024*1024);
  check(witness(record)===expected);
  const state=deserialize(record.state);
  check(Object.keys(state).length===fields.length && fields.every(k=>Object.hasOwn(state,k)));
  const t=factory();
  for(const k of fields) t[k]=state[k];
  validate(t);
  let next=start;
  Object.defineProperty(t,'replay',{value(at,bytes) {
    check(at===next && bytes.length>0 && offset(at+bytes.length),'gap-or-duplicate');
    const callbacks=[t.onResponse,t.onClipboard,t.onImageRefused,t.bells];
    t.onResponse=t.onClipboard=t.onImageRefused=null;
    try {
      const consumed=boundary(t,bytes);
      next+=consumed;
      return consumed;
    } finally {
      [t.onResponse,t.onClipboard,t.onImageRefused,t.bells]=callbacks;
    }
  }});
  return t;
}

// Only numeric positions reach the three projections. Unknown loss and
// a known eviction still awaiting a safe restart are distinct.
function notices(event) {
  let value={unit:null,from:null,to:null,evicted:null,skipped:null,total:null,hold:true};
  if (event!==null) {
    const {unit,from,evicted_to:end,resume}=event;
    check(['raw','converted'].includes(unit) && offset(from) && offset(end) && end>from);
    check(resume===null || (offset(resume) && resume>=end));
    value={unit,from,to:resume,evicted:end-from,skipped:resume===null?null:resume-end,
      total:resume===null?null:resume-from,hold:true};
  }
  return {cli:{...value},resume:{...value},audit:{...value}};
}

// The authority callback models an independent query at each boundary.
// No real WS, HTTP, authorization or rendering code calls this fixture.
class Gate {
  #seat;
  #current;
  #ticket;
  #terminal;
  #initial=true;
  #pending=[];
  #reason='unverified-state';
  constructor(seat,current) {
    this.#seat=structuredClone(seat);
    this.#current=current;
  }
  get reason() { return this.#reason; }
  #allowed() {
    try {
      const {authorized,...live}=this.#current();
      return authorized===true && same(live,this.#seat);
    } catch { return false; }
  }
  hold(reason) {
    this.#initial=false;
    this.#terminal=null;
    this.#reason=reason || 'unverified-state';
    this.#ticket=null;
    this.#pending.length=0;
  }
  reset() {
    this.hold('resync-required');
    check(this.#allowed(),'authority-changed');
    return this.#ticket=Symbol();
  }
  resume(factory,record,proof,start) {
    if(!this.#initial) return false;
    this.hold();
    return this.#verify(factory,record,proof,start);
  }
  sync(ticket,factory,record,answer) {
    if(!ticket || ticket!==this.#ticket) return false;
    this.hold('restart-required');
    if(answer?.ticket!==ticket) return false;
    return this.#verify(factory,record,answer.witness,answer.start);
  }
  #verify(factory,record,proof,start) {
    try {
      check(this.#allowed(),'authority-changed');
      const t=restore(factory,record,proof,this.#seat,start);
      check(this.#allowed(),'authority-changed');
      this.#terminal=t;
      this.#reason=null;
      return true;
    } catch(e) { this.hold(e.message); return false; }
  }
  replay(at,bytes) {
    if(this.#reason) return false;
    try {
      check(this.#allowed(),'authority-changed');
      return this.#terminal.replay(at,bytes);
    } catch(e) { this.hold(e.message); return false; }
  }
  enqueue(via,bytes) {
    if(!this.#allowed()) this.hold('authority-changed');
    if(this.#reason || !['ws','http'].includes(via)) return false;
    this.#pending.push({via,bytes});
    return true;
  }
  take() {
    if(!this.#allowed()) this.hold('authority-changed');
    return this.#pending.splice(0);
  }
}
module.exports={capture,restore,boundary,Gate,notices};

import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import {test} from "node:test";
import vm from "node:vm";
const source = readFileSync(process.env.TERMINAL_SESSION_SOURCE || new URL("../../crates/termdeck-web-server/assets/terminal-session.js", import.meta.url), "utf8");
function fixture(options = {}) {
  let now=0, next=0, geometry={cols:80,rows:24}, layout, input, scrollOptions, wheelInput=false;
  const timers=new Map(), sockets=[], writes=[], callbacks=[];
  const timeout=(fn,ms=0)=>{timers.set(++next,{fn,at:now+ms});return next};
  function advance(ms) { const end=now+ms;for(;;){const due=[...timers].filter(([,t])=>t.at<=end).sort((a,b)=>a[1].at-b[1].at)[0];if(!due)break;timers.delete(due[0]);now=due[1].at;due[1].fn()}now=end; }
  class Socket {
    static OPEN=1;static CONNECTING=0;
    constructor(){this.readyState=0;this.bufferedAmount=0;this.events={};this.sent=[];sockets.push(this)}
    addEventListener(n,f){(this.events[n] ||= []).push(f)}
    emit(n,v){for(const f of this.events[n] || [])f(v)}
    send(v){this.sent.push(typeof v==='string'?JSON.parse(v):v)}
    close(code,reason){this.closed={code,reason};this.readyState=3}
  }
  class Element {constructor(){this.dataset={};this.hidden=false;this.textContent='';this.children=[];this.beforeNodes=[]} addEventListener(){} setAttribute(){} contains(){return false} append(...nodes){this.children.push(...nodes)} before(...nodes){this.beforeNodes.push(...nodes)} remove(){} replaceChildren(){this.children=[]}}
  const host=new Element(), status=new Element(), overlay=new Element();
  const api={terminal:{rows:24,blur(){},resize(){},refresh(){}},
    fit:()=>({...geometry}),dimensions:()=>({...geometry}),fitGrid(){},reset(){},
    write(bytes,done){writes.push(bytes);callbacks.push(done)},onData(fn){input=fn},focus(){},dispose(){},activateWebgl(){}};
  const window={fetch:options.fetch || (async()=>({ok:false,status:404})),TermDeckTerminal:{createTerminal(_host,options){layout=options.onLayoutChange;return api}},T1000UI:{preferences:()=>({})},
    T1000TerminalCopy:{install:()=>()=>{}},T1000TerminalScroll:{install:(_host,_api,options)=>{scrollOptions=options;return {isWheelInput:()=>wheelInput,dispose(){}}}},
    setTimeout:timeout,clearTimeout:id=>timers.delete(id),requestAnimationFrame:fn=>timeout(fn,16),cancelAnimationFrame:id=>timers.delete(id),
    setInterval:()=>++next,clearInterval(){},addEventListener(){},removeEventListener(){},navigator:{onLine:true},location:{protocol:'http:',host:'fixture'}};
  const document={createElement:()=>new Element(),visibilityState:'visible',hidden:false,body:new Element(),addEventListener(){},removeEventListener(){},hasFocus:()=>false};
  vm.runInNewContext(source,{window,document,WebSocket:Socket,ResizeObserver:class{observe(){} disconnect(){}},Uint8Array,ArrayBuffer,TextEncoder,DataView,Map,Date,URLSearchParams});
  const mount=window.T1000TerminalSession.mount('fixture','td-test',host,status,overlay,{appPath:s=>s,isRecord:v=>v && typeof v==='object',nonNegativeInteger:v=>v,errorMessage:e=>e.message,initialActive:options.initialActive});
  const ws=sockets[0];ws.readyState=1;ws.emit('open',{});
  const control={schema:'termdeck.terminal-control.v1',mine:true,epoch:1,next_sequence:1};
  const event=value=>ws.emit('message',{data:typeof value==='string'?value:JSON.stringify(value)});
  const ready=()=>event({type:'resynced',geometry:{cols:80,rows:24},control});
  event({type:'ready',geometry:{cols:80,rows:24},control});
  return {ws,writes,callbacks,overlay,status,host,mount,advance,ready,event,
    type(value){input(new TextEncoder().encode(value))},
    wheel(reports){wheelInput=true;try{scrollOptions.onMouseWheelBatch(()=>{for(const value of reports)input(new TextEncoder().encode(value))})}finally{wheelInput=false}},
    bytes:n=>ws.emit('message',{data:new ArrayBuffer(n)}),resize(cols){geometry={cols,rows:24};layout()}};
}
const tick=()=>new Promise(resolve=>setImmediate(resolve));
test('a stalled renderer cannot hide an unbounded output backlog in promises',async()=>{
 const f=fixture();for(let i=0;i<40;i++){f.bytes(512*1024);await tick()}
 assert.equal(f.ws.closed?.code,4009);assert.match(f.overlay.textContent,/bounded browser queue/);f.mount.dispose();
});
test('continuous resize waits for a settled grid and keeps at most one request in flight',async()=>{
 const f=fixture();for(let i=0;i<40;i++){f.resize(90+i);f.advance(16)}
 f.advance(120);let resizes=f.ws.sent.filter(x=>x.type==='resize');
 assert.equal(resizes.length,1);assert.equal(resizes[0].cols,129);
 f.resize(150);f.advance(200);assert.equal(f.ws.sent.filter(x=>x.type==='resize').length,1);
 f.ready();f.advance(120);resizes=f.ws.sent.filter(x=>x.type==='resize');assert.equal(resizes.length,2);assert.equal(resizes[1].cols,150);
 f.mount.dispose();
});
test('output still reaches the renderer once and in order below the bound',async()=>{
 const f=fixture();f.bytes(10);f.bytes(20);await tick();assert.equal(f.writes.length,1);assert.equal(f.writes[0].length,10);
 f.callbacks.shift()();await tick();f.advance(20);await tick();assert.equal(f.writes.length,2);assert.equal(f.writes[1].length,20);f.callbacks.shift()();await tick();f.mount.dispose();
});

const wheelUp='\x1b[<64;2;3M',wheelDown='\x1b[<65;2;3M';
const frames=f=>f.ws.sent.filter(x=>x instanceof Uint8Array);
const payload=frame=>new TextDecoder().decode(frame.subarray(9));
const sequence=frame=>Number(new DataView(frame.buffer,frame.byteOffset,frame.byteLength).getBigUint64(1,false));
test('one gesture sends eight identical native reports immediately in one passive frame',async()=>{
 const f=fixture();await tick();f.wheel(Array(8).fill(wheelUp));
 assert.equal(frames(f).length,1);const frame=frames(f)[0];
 assert.equal(new Uint8Array(frame)[0],2);assert.equal(sequence(frame),1);assert.equal(payload(frame),wheelUp.repeat(8));
 // Typing must not wait for this wheel acknowledgement or lose ordering.
 f.type('A');f.advance(3);assert.equal(frames(f).length,2);
 assert.equal(sequence(frames(f)[1]),2);assert.equal(new Uint8Array(frames(f)[1])[0],1);assert.equal(payload(frames(f)[1]),'A');
 f.mount.dispose();
});
test('wheel batches preserve direction, coordinates, modifiers and the eight report bound',async()=>{
 const f=fixture();await tick();const other='\x1b[<64;3;3M',modified='\x1b[<68;2;3M';
 f.wheel([...Array(9).fill(wheelUp),wheelDown,other,modified]);
 assert.deepEqual(frames(f).map(payload),[wheelUp.repeat(8),wheelUp,wheelDown,other,modified]);
 assert.deepEqual(frames(f).map(sequence),[1,2,3,4,5]);f.mount.dispose();
});
test('pending keyboard bytes precede a wheel batch and passive backpressure stays bounded',async()=>{
 const f=fixture();await tick();f.type('first');f.type('second');f.wheel(Array(8).fill(wheelUp));
 assert.deepEqual(frames(f).map(payload),['first','second',wheelUp.repeat(8)]);
 for(let i=0;i<100;i++)f.wheel(Array(8).fill(wheelDown));
 assert.equal(frames(f).length,64);f.mount.dispose();
});
test('viewer, deactivated and unavailable streams cannot send a passive wheel batch',async()=>{
 const f=fixture();await tick();f.event({type:'control',control:{schema:'termdeck.terminal-control.v1',mine:false,epoch:2,next_sequence:1}});await tick();
 f.wheel(Array(8).fill(wheelUp));assert.equal(frames(f).length,0);
 f.event({type:'control',control:{schema:'termdeck.terminal-control.v1',mine:true,epoch:3,next_sequence:1}});await tick();
 f.mount.deactivate();f.wheel([wheelUp]);assert.equal(frames(f).length,0);
 f.mount.setPaneState({status:'stopped',hasTerminal:false});f.wheel([wheelUp]);assert.equal(frames(f).length,0);f.mount.dispose();
});


test('saved output replays after pane loss and never authorizes terminal input',async()=>{
 const pages=[{generation:'g',generations:['g'],next_offset:64,complete:true,truncated_tail:false,
 events:[{kind:0,cols:80,rows:24,data_hex:'7361766564206f7574707574'}]}];
 let requests=[];
 const f=fixture({fetch:async(path,options)=>{requests.push({path,options});return {ok:true,json:async()=>pages.shift()}}});
 f.mount.setPaneState({status:'missing',hasTerminal:false});
 for(let i=0;i<5;i++)await tick();
 assert.equal(f.writes.length,1);assert.equal(new TextDecoder().decode(f.writes[0]),'saved output');
 f.callbacks.shift()();await tick();
 f.type('must not send');f.advance(100);
 assert.equal(frames(f).length,0);assert.equal(f.ws.closed.code,1000);
 assert.match(requests[0].path,/panes\/td-test\/recording/);assert.equal(requests[0].options.credentials,'same-origin');
 assert.equal(f.overlay.hidden,true);f.mount.dispose();
});

test('missing recording preserves the existing display and keeps input disabled',async()=>{
 const f=fixture({fetch:async()=>({ok:false,status:404})});
 f.bytes(5);await tick();f.callbacks.shift()();await tick();
 f.mount.setPaneState({status:'missing',hasTerminal:false});
 await tick();await tick();
 assert.equal(f.writes.length,1);assert.match(f.overlay.textContent,/No saved output/);
 f.type('forbidden');f.advance(100);assert.equal(frames(f).length,0);f.mount.dispose();
});

test('background pre-warmed mount connects passively without touching status or claiming control',async()=>{
 let now=0,next=0,webglCalls=0,deactivateWebglCalls=0,focusCalls=0;
 const timers=new Map(),sockets=[];
 const timeout=(fn,ms=0)=>{timers.set(++next,{fn,at:now+ms});return next};
 function advance(ms){const end=now+ms;for(;;){const due=[...timers].filter(([,t])=>t.at<=end).sort((a,b)=>a[1].at-b[1].at)[0];if(!due)break;timers.delete(due[0]);now=due[1].at;due[1].fn()}now=end}
 class Socket{static OPEN=1;static CONNECTING=0;constructor(){this.readyState=0;this.bufferedAmount=0;this.events={};this.sent=[];sockets.push(this)}addEventListener(n,f){(this.events[n]||=[]).push(f)}emit(n,v){for(const f of this.events[n]||[])f(v)}send(v){this.sent.push(typeof v==='string'?JSON.parse(v):v)}close(){this.readyState=3}}
 class Element{constructor(){this.dataset={};this.hidden=true;this.textContent='';this.clientWidth=800;this.clientHeight=400}addEventListener(){}setAttribute(){}contains(){return false}append(){}before(){}remove(){}replaceChildren(){}}
 const host=new Element(),status=new Element(),overlay=new Element();
 status.textContent='Active tab live';status.dataset.state='live';
 const api={terminal:{rows:24,blur(){},resize(){},refresh(){}},fit:()=>({cols:80,rows:24}),dimensions:()=>({cols:80,rows:24}),fitGrid(){},reset(){},write(_b,done){done()},onData(){},focus(){focusCalls++},dispose(){},activateWebgl(){webglCalls++},deactivateWebgl(){deactivateWebglCalls++}};
 const window={fetch:async()=>({ok:false,status:404}),TermDeckTerminal:{createTerminal:()=>api},T1000UI:{preferences:()=>({})},
  T1000TerminalCopy:{install:()=>()=>{}},T1000TerminalScroll:{install:()=>({isWheelInput:()=>false,dispose(){}})},
  setTimeout:timeout,clearTimeout:id=>timers.delete(id),requestAnimationFrame:fn=>timeout(fn,16),cancelAnimationFrame:id=>timers.delete(id),
  setInterval:()=>++next,clearInterval(){},addEventListener(){},removeEventListener(){},navigator:{onLine:true},location:{protocol:'http:',host:'fixture'}};
 const document={createElement:()=>new Element(),visibilityState:'visible',hidden:false,body:new Element(),addEventListener(){},removeEventListener(){},hasFocus:()=>true};
 vm.runInNewContext(source,{window,document,WebSocket:Socket,ResizeObserver:class{observe(){}disconnect(){}},Uint8Array,ArrayBuffer,TextEncoder,DataView,Map,Date,URLSearchParams});
 const mount=window.T1000TerminalSession.mount('fixture','td-warm',host,status,overlay,{appPath:s=>s,isRecord:v=>v&&typeof v==='object',nonNegativeInteger:v=>v,errorMessage:e=>e.message,initialActive:false});
 assert.equal(sockets.length,1,'warm mount opens WS in background');
 const ws=sockets[0];ws.readyState=1;ws.emit('open',{});
 assert.equal(ws.sent[0].type,'hello');
 assert.equal(ws.sent[0].warm,true,'warm mount must advertise warm:true in hello');
 ws.emit('message',{data:JSON.stringify({type:'ready',geometry:{cols:80,rows:24},control:{schema:'termdeck.terminal-control.v1',mine:false,epoch:1,next_sequence:1}})});
 advance(200);
 assert.equal(status.textContent,'Active tab live','hidden warm mount must not overwrite active tab status');
 assert.equal(webglCalls,0,'hidden warm mount must not allocate WebGL before activation');
 assert.equal(focusCalls,0,'hidden warm mount must not steal focus');
 assert.equal(ws.sent.filter(x=>x.type==='focus').length,0,'hidden warm mount must not claim control');
 mount.activate();
 assert.equal(status.dataset.state,'viewer');
 advance(60);
 assert.equal(webglCalls,1,'activation schedules WebGL after 50ms');
 mount.deactivate();
 assert.equal(deactivateWebglCalls,1,'deactivation releases active WebGL context');
 mount.dispose();
});

test('saved output controls bar is never mounted above terminal tabs',async()=>{
 const pages=[{generation:'g',generations:['g'],next_offset:64,complete:true,truncated_tail:false,
  events:[{kind:0,cols:80,rows:24,data_hex:'6f6b'}]}];
 const f=fixture({fetch:async()=>({ok:true,json:async()=>pages.shift()})});
 assert.equal(f.host.beforeNodes.length,0,'no recording controls element mounted on live tab');
 f.mount.setPaneState({status:'missing',hasTerminal:false});
 for(let i=0;i<5;i++)await tick();
 assert.equal(f.host.beforeNodes.length,0,'no recording controls element mounted in archive mode');
 f.mount.setPaneState({status:'running',hasTerminal:true,terminalTarget:'%1'});
 assert.equal(f.host.beforeNodes.length,0,'no recording controls element mounted on return to live');
 f.mount.dispose();
});

test('deactivate and activate send pause and resume control events',async()=>{
 const f=fixture();await tick();
 f.mount.deactivate();
 assert.equal(f.ws.sent.filter(x=>x.type==='pause').length,1);
 f.mount.activate();
 assert.equal(f.ws.sent.filter(x=>x.type==='resume').length,1);
 f.mount.dispose();
});

test('SGR hover motion coalesces within 32ms and never reorders ahead of clicks or keystrokes',async()=>{
 const f=fixture();await tick();
 f.type('\x1b[<35;10;5M');
 f.type('\x1b[<35;11;5M');
 f.type('\x1b[<35;12;5M');
 assert.equal(frames(f).length,0,'hover burst coalesces until 32ms window');
 f.advance(32);
 assert.deepEqual(frames(f).map(payload),['\x1b[<35;12;5M']);
 // Duplicate consecutive hover cell is deduplicated (t3code trackLastCell).
 f.type('\x1b[<35;12;5M');
 f.advance(32);
 assert.equal(frames(f).length,1,'duplicate hover cell is suppressed');
 // Click flushes pending hover BEFORE the click (strict causal ordering).
 f.type('\x1b[<35;20;6M');
 f.type('\x1b[<35;21;6M');
 f.type('\x1b[<0;21;6M');
 assert.deepEqual(frames(f).map(payload),['\x1b[<35;12;5M','\x1b[<35;21;6M','\x1b[<0;21;6M']);
 // Stale hover before a keyboard keystroke is dropped so typing is never stalled.
 f.type('\x1b[<35;22;6M');
 f.type('x');
 assert.deepEqual(frames(f).map(payload),['\x1b[<35;12;5M','\x1b[<35;21;6M','\x1b[<0;21;6M','x']);
 f.mount.dispose();
});

test('hello advertises flow control and rendered output emits paint-paced flow credit acks',async()=>{
 const f=fixture();
 assert.equal(f.ws.sent[0].type,'hello');
 assert.equal(f.ws.sent[0].flow,true);
 // Flow credits wait for a paint frame + macrotask turn rather than firing on parse.
 f.bytes(4096);await tick();
 assert.equal(f.writes.length,1);
 f.callbacks.shift()();await tick();
 assert.equal(f.ws.sent.filter(x=>x.type==='flow').length,0,'flow ack waits for paint frame');
 // Mouse hover + click must NOT drop pending flow credit.
 f.type('\x1b[<35;10;5M');
 f.type('\x1b[<0;10;5M');
 f.advance(16);
 let flows=f.ws.sent.filter(x=>x.type==='flow');
 assert.equal(flows.length,1);
 assert.equal(flows[0].bytes,4096);
 // Large writes also wait for paint completion before emitting flow credit.
 f.bytes(8192);f.advance(16);await tick();
 f.callbacks.shift()();await tick();
 assert.equal(f.ws.sent.filter(x=>x.type==='flow').length,1,'large write waits for paint frame');
 f.advance(16);
 flows=f.ws.sent.filter(x=>x.type==='flow');
 assert.equal(flows.length,2);
 assert.equal(flows[1].bytes,8192);
 // Reset suppresses stale-generation write flow acks.
 f.bytes(8192);f.advance(16);await tick();
 f.event({type:'reset',geometry:{cols:80,rows:24}});
 f.callbacks.shift()();await tick();
 f.advance(32);
 assert.equal(f.ws.sent.filter(x=>x.type==='flow').length,2,'stale generation write must not emit flow ack');
 f.mount.dispose();
});

test('proposeDimensions schedules server resize without prematurely mutating xterm grid',async()=>{
 let now=0,next=0,proposed={cols:80,rows:24},layout,fitCalls=0,resizeCalls=0,fitGridCalls=[];
 const timers=new Map(),sockets=[];
 const timeout=(fn,ms=0)=>{timers.set(++next,{fn,at:now+ms});return next};
 function advance(ms){const end=now+ms;for(;;){const due=[...timers].filter(([,t])=>t.at<=end).sort((a,b)=>a[1].at-b[1].at)[0];if(!due)break;timers.delete(due[0]);now=due[1].at;due[1].fn()}now=end}
 class Socket{static OPEN=1;static CONNECTING=0;constructor(){this.readyState=0;this.bufferedAmount=0;this.events={};this.sent=[];sockets.push(this)}addEventListener(n,f){(this.events[n]||=[]).push(f)}emit(n,v){for(const f of this.events[n]||[])f(v)}send(v){this.sent.push(typeof v==='string'?JSON.parse(v):v)}close(){this.readyState=3}}
 class Element{constructor(){this.dataset={};this.hidden=false;this.textContent='';this.clientWidth=800;this.clientHeight=400}addEventListener(){}setAttribute(){}contains(){return false}append(){}before(){}remove(){}replaceChildren(){}}
 const host=new Element(),status=new Element(),overlay=new Element();
 const api={terminal:{cols:80,rows:24,blur(){},resize(c,r){resizeCalls++;this.cols=c;this.rows=r},refresh(){}},
  fit(){fitCalls++;return {...proposed}},proposeDimensions:()=>({...proposed}),dimensions:()=>({cols:api.terminal.cols,rows:api.terminal.rows}),
  fitGrid(c,r){fitGridCalls.push({cols:c,rows:r});api.terminal.cols=c;api.terminal.rows=r},reset(){},write(_b,done){done()},onData(){},focus(){},dispose(){},activateWebgl(){}};
 const window={fetch:async()=>({ok:false,status:404}),TermDeckTerminal:{createTerminal(_h,opts){layout=opts.onLayoutChange;return api}},T1000UI:{preferences:()=>({})},
  T1000TerminalCopy:{install:()=>()=>{}},T1000TerminalScroll:{install:()=>({isWheelInput:()=>false,dispose(){}})},
  setTimeout:timeout,clearTimeout:id=>timers.delete(id),requestAnimationFrame:fn=>timeout(fn,16),cancelAnimationFrame:id=>timers.delete(id),
  setInterval:()=>++next,clearInterval(){},addEventListener(){},removeEventListener(){},navigator:{onLine:true},location:{protocol:'http:',host:'fixture'}};
 const document={createElement:()=>new Element(),visibilityState:'visible',hidden:false,body:new Element(),addEventListener(){},removeEventListener(){},hasFocus:()=>false};
 vm.runInNewContext(source,{window,document,WebSocket:Socket,ResizeObserver:class{observe(){}disconnect(){}},Uint8Array,ArrayBuffer,TextEncoder,DataView,Map,Date,URLSearchParams});
 const mount=window.T1000TerminalSession.mount('fixture','td-propose',host,status,overlay,{appPath:s=>s,isRecord:v=>v&&typeof v==='object',nonNegativeInteger:v=>v,errorMessage:e=>e.message});
 const ws=sockets[0];ws.readyState=1;ws.emit('open',{});
 const control={schema:'termdeck.terminal-control.v1',mine:true,epoch:1,next_sequence:1};
 ws.emit('message',{data:JSON.stringify({type:'ready',geometry:{cols:80,rows:24},control})});
 const fitsAfterReady=fitCalls;
 proposed={cols:145,rows:46};
 layout();
 assert.equal(fitCalls,fitsAfterReady,'fitViewport must not call fit() when proposeDimensions is available');
 assert.equal(resizeCalls,0,'terminal.resize must not run before server reset');
 assert.equal(api.terminal.cols,80,'xterm stays pinned at canonical geometry until reset');
 advance(100);
 const resizes=ws.sent.filter(x=>x.type==='resize');
 assert.equal(resizes.length,1);
 assert.deepEqual(resizes[0],{type:'resize',cols:145,rows:46});
 mount.dispose();
});

test('external shrink still allows re-requesting viewport width while clamped replies do not loop',async()=>{
 let now=0,next=0,proposed={cols:145,rows:46},layout;
 const timers=new Map(),sockets=[];
 const timeout=(fn,ms=0)=>{timers.set(++next,{fn,at:now+ms});return next};
 function advance(ms){const end=now+ms;for(;;){const due=[...timers].filter(([,t])=>t.at<=end).sort((a,b)=>a[1].at-b[1].at)[0];if(!due)break;timers.delete(due[0]);now=due[1].at;due[1].fn()}now=end}
 class Socket{static OPEN=1;static CONNECTING=0;constructor(){this.readyState=0;this.bufferedAmount=0;this.events={};this.sent=[];sockets.push(this)}addEventListener(n,f){(this.events[n]||=[]).push(f)}emit(n,v){for(const f of this.events[n]||[])f(v)}send(v){this.sent.push(typeof v==='string'?JSON.parse(v):v)}close(){this.readyState=3}}
 class Element{constructor(){this.dataset={};this.hidden=false;this.textContent='';this.clientWidth=1200;this.clientHeight=700}addEventListener(){}setAttribute(){}contains(){return false}append(){}before(){}remove(){}replaceChildren(){}}
 const host=new Element(),status=new Element(),overlay=new Element();
 const api={terminal:{cols:145,rows:46,blur(){},resize(){},refresh(){}},
  fit:()=>({...proposed}),proposeDimensions:()=>({...proposed}),dimensions:()=>({cols:145,rows:46}),
  fitGrid(){},reset(){},write(_b,done){done()},onData(){},focus(){},dispose(){},activateWebgl(){}};
 const window={fetch:async()=>({ok:false,status:404}),TermDeckTerminal:{createTerminal(_h,opts){layout=opts.onLayoutChange;return api}},T1000UI:{preferences:()=>({})},
  T1000TerminalCopy:{install:()=>()=>{}},T1000TerminalScroll:{install:()=>({isWheelInput:()=>false,dispose(){}})},
  setTimeout:timeout,clearTimeout:id=>timers.delete(id),requestAnimationFrame:fn=>timeout(fn,16),cancelAnimationFrame:id=>timers.delete(id),
  setInterval:()=>++next,clearInterval(){},addEventListener(){},removeEventListener(){},navigator:{onLine:true},location:{protocol:'http:',host:'fixture'}};
 const document={createElement:()=>new Element(),visibilityState:'visible',hidden:false,body:new Element(),addEventListener(){},removeEventListener(){},hasFocus:()=>false};
 vm.runInNewContext(source,{window,document,WebSocket:Socket,ResizeObserver:class{observe(){}disconnect(){}},Uint8Array,ArrayBuffer,TextEncoder,DataView,Map,Date,URLSearchParams});
 const mount=window.T1000TerminalSession.mount('fixture','td-clamp',host,status,overlay,{appPath:s=>s,isRecord:v=>v&&typeof v==='object',nonNegativeInteger:v=>v,errorMessage:e=>e.message});
 const ws=sockets[0];ws.readyState=1;ws.emit('open',{});
 const control={schema:'termdeck.terminal-control.v1',mine:true,epoch:1,next_sequence:1};
 ws.emit('message',{data:JSON.stringify({type:'ready',geometry:{cols:145,rows:46},control})});
 // External client shrinks tmux pane while resizeInFlight is false.
 ws.emit('message',{data:JSON.stringify({type:'reset',geometry:{cols:100,rows:46}})});
 ws.emit('message',{data:JSON.stringify({type:'resynced',geometry:{cols:100,rows:46},control})});
 await tick();
 // Even though lastViewportGeometry was 145x46, layout change must request 145x46 again.
 layout();
 advance(100);
 let resizes=ws.sent.filter(x=>x.type==='resize');
 assert.equal(resizes.length,1);
 assert.deepEqual(resizes[0],{type:'resize',cols:145,rows:46});
 // Server clamps the in-flight resize to 120x46 (another client constrains tmux).
 ws.emit('message',{data:JSON.stringify({type:'resynced',geometry:{cols:120,rows:46},control})});
 await tick();
 // Stray layout notification with same 145x46 viewport must not trigger an endless resize loop.
 layout();
 advance(200);
 assert.equal(ws.sent.filter(x=>x.type==='resize').length,1);
 mount.dispose();
});

test('resynced serializes fitCanonical on outputChain instead of racing ahead of pending reset',async()=>{
 let now=0,next=0;
 const timers=new Map(),sockets=[],events=[],callbacks=[];
 const timeout=(fn,ms=0)=>{timers.set(++next,{fn,at:now+ms});return next};
 function advance(ms){const end=now+ms;for(;;){const due=[...timers].filter(([,t])=>t.at<=end).sort((a,b)=>a[1].at-b[1].at)[0];if(!due)break;timers.delete(due[0]);now=due[1].at;due[1].fn()}now=end}
 class Socket{static OPEN=1;static CONNECTING=0;constructor(){this.readyState=0;this.bufferedAmount=0;this.events={};this.sent=[];sockets.push(this)}addEventListener(n,f){(this.events[n]||=[]).push(f)}emit(n,v){for(const f of this.events[n]||[])f(v)}send(v){this.sent.push(typeof v==='string'?JSON.parse(v):v)}close(){this.readyState=3}}
 class Element{constructor(){this.dataset={};this.hidden=false;this.textContent='';this.clientWidth=800;this.clientHeight=400}addEventListener(){}setAttribute(){}contains(){return false}append(){}before(){}remove(){}replaceChildren(){}}
 const host=new Element(),status=new Element(),overlay=new Element();
 const api={terminal:{cols:80,rows:24,blur(){},resize(){},refresh(){}},
  fit:()=>({cols:80,rows:24}),proposeDimensions:()=>({cols:80,rows:24}),dimensions:()=>({cols:80,rows:24}),
  fitGrid(c,r){events.push(`fitGrid:${c}x${r}`)},reset(){events.push('reset')},
  write(bytes,done){events.push(`write:${bytes.length}`);callbacks.push(done)},onData(){},focus(){},dispose(){},activateWebgl(){}};
 const window={fetch:async()=>({ok:false,status:404}),TermDeckTerminal:{createTerminal:()=>api},T1000UI:{preferences:()=>({})},
  T1000TerminalCopy:{install:()=>()=>{}},T1000TerminalScroll:{install:()=>({isWheelInput:()=>false,dispose(){}})},
  setTimeout:timeout,clearTimeout:id=>timers.delete(id),requestAnimationFrame:fn=>timeout(fn,16),cancelAnimationFrame:id=>timers.delete(id),
  setInterval:()=>++next,clearInterval(){},addEventListener(){},removeEventListener(){},navigator:{onLine:true},location:{protocol:'http:',host:'fixture'}};
 const document={createElement:()=>new Element(),visibilityState:'visible',hidden:false,body:new Element(),addEventListener(){},removeEventListener(){},hasFocus:()=>false};
 vm.runInNewContext(source,{window,document,WebSocket:Socket,ResizeObserver:class{observe(){}disconnect(){}},Uint8Array,ArrayBuffer,TextEncoder,DataView,Map,Date,URLSearchParams});
 const mount=window.T1000TerminalSession.mount('fixture','td-order',host,status,overlay,{appPath:s=>s,isRecord:v=>v&&typeof v==='object',nonNegativeInteger:v=>v,errorMessage:e=>e.message});
 const ws=sockets[0];ws.readyState=1;ws.emit('open',{});
 const control={schema:'termdeck.terminal-control.v1',mine:true,epoch:1,next_sequence:1};
 ws.emit('message',{data:JSON.stringify({type:'ready',geometry:{cols:80,rows:24},control})});
 events.length=0;
 // Start an in-flight write on outputChain before reset + replay + resynced arrive.
 ws.emit('message',{data:new ArrayBuffer(12)});
 await tick();
 assert.deepEqual(events,['write:12']);
 ws.emit('message',{data:JSON.stringify({type:'reset',geometry:{cols:120,rows:40}})});
 ws.emit('message',{data:new ArrayBuffer(64)});
 ws.emit('message',{data:JSON.stringify({type:'resynced',geometry:{cols:120,rows:40},control})});
 // fitGrid for 120x40 must NOT have fired synchronously while write:12 is still parsing.
 assert.deepEqual(events,['write:12']);
 callbacks.shift()();
 await tick();
 await tick();
 assert.equal(events[0],'write:12');
 assert.equal(events[1],'fitGrid:120x40');
 assert.equal(events[2],'reset');
 assert.ok(events.includes('write:64'));
 assert.ok(events.indexOf('reset')<events.indexOf('write:64'));
 callbacks.shift()?.();
 await tick();
 mount.dispose();
});

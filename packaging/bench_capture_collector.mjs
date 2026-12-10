// Synthetic repeat scans of already-saved visible rows, plus a cold/edit control.
// Select a frozen collector with CF_COLLECTOR_SOURCE; run via CodSpeed walltime.
import assert from "node:assert/strict";
import {createHash} from "node:crypto";
import {readFileSync} from "node:fs";
import vm from "node:vm";
const id="10000000-0000-4000-a000-000000000001";
const cold=process.argv.includes("--cold");
const wide=process.argv.includes("--wide");
const medium=process.argv.includes("--medium");
const count=wide?512:medium?64:80;
const rows=Array.from({length:count},(_,i)=>({
  id:`20000000-0000-4000-a000-${String(i).padStart(12,"0")}`,role:"user",text:`Visible synthetic source note ${i}`+(medium?"中🔧a".repeat(240):"")
}));
const members=new Set(rows);
const root={contains:node=>node===root||members.has(node)};
const timers=[];
let receive,now=0,hashes=0,rootChecks=0,committed=0,reads=0,validations=0;
const context=vm.createContext({URL,TextEncoder,TextDecoder,btoa,atob,
  location:{href:`https://chatgpt.com/c/${id}`},performance:{now:()=>now},
  crypto:{subtle:{digest:async(_,data)=>{hashes++;return createHash("sha256").update(data).digest();}}},
  NodeFilter:{SHOW_ELEMENT:1},MutationObserver:class{observe(){}disconnect(){}},
  setInterval:()=>1,clearInterval(){},
  setTimeout(fn,delay){const timer={fn,delay};timers.push(timer);return timer;},
  clearTimeout(timer){if(timer)timer.cancelled=true;},
  document:{body:{},visibilityState:"visible",querySelector(selector){
    if(selector==="main"){rootChecks++;return root;}return null;
  },createTreeWalker(){let i=0;return {currentNode:root,nextNode(){const next=rows[i++];if(next)this.currentNode=next;return next??null;}};}},
  chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},
    sendMessage:async event=>{if(event.type==="capture")committed+=event.messages.length;return true;}}}
});
const extension=new URL("chatgpt_capture/extension/",import.meta.url);
vm.runInContext(readFileSync(new URL("protocol.js",extension),"utf8"),context);
const protocol=context.codexFreeCaptureProtocol;
context.codexFreeCaptureProtocol={...protocol,
  validText:text=>{validations++;return protocol.validText(text);},
  visibleMessage:node=>{reads++;assert.ok(members.has(node));return {...node,element:node};}};
vm.runInContext(readFileSync(process.env.CF_COLLECTOR_SOURCE??new URL("collector.js",extension),"utf8"),context);
receive({type:"startRemembered",conversation:id},{id:"extension-id"},ack=>assert.equal(ack,true));
async function drain(){
  for(let i=0;timers.length&&i<512;i++){
    const timer=timers.shift();if(timer.cancelled)continue;now+=timer.delay;timer.fn();
    await new Promise(resolve=>setImmediate(resolve));
  }
  assert.equal(timers.length,0);
}
await drain();assert.equal(committed,count);assert.equal(hashes,count);
const before=hashes;
const rounds=cold||wide?64:256;
for(let i=0;i<rounds;i++){
  if(cold)for(const row of rows)row.text=`Edited synthetic note ${row.id} ${i}`;
  assert.equal(context.codexFreeHistoryAccess.rescan(id),true);
  await drain();
}
assert.equal(committed,cold?count*(rounds+1):count);
if(!wide||process.argv.includes("--require-full-cache"))assert.equal(hashes,cold?before+count*rounds:before);
else if(process.argv.includes("--require-cache-hits"))assert.ok(hashes<=before+(count-128)*rounds);
assert.ok(reads>=count*rounds);
if(process.argv.includes("--require-validation-cache"))assert.equal(validations,hashes);
console.log(JSON.stringify({rounds,hashes,rootChecks,committed,reads,validations}));

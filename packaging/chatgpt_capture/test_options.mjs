import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import test from "node:test";
import vm from "node:vm";
const source=readFileSync(new URL("extension/options.js",import.meta.url),"utf8");
const settled=()=>new Promise(r=>setImmediate(r));
function fixture(allow=true, {platform="mac", archiveResult={error:"Native helper unavailable."}, revealResult={ok:true}, approvals={}, stateReply, readReplies={}} = {}){
  const calls=[];
  let permissionRequests=0,created=0;
  const make=()=>{created++;return {children:[],disabled:false,hidden:false,textContent:"",
    append(...nodes){this.children.push(...nodes);},
    replaceChildren(){this.children=[];this.textContent="";},
    removeChild(node){const i=this.children.indexOf(node);assert.ok(i>=0);this.children.splice(i,1);},
    insertBefore(node,anchor){if(node===anchor)return;const old=this.children.indexOf(node);if(old>=0)this.children.splice(old,1);const i=anchor===null?this.children.length:this.children.indexOf(anchor);assert.ok(i>=0);this.children.splice(i,0,node);},
    addEventListener(_,fn){this.click=fn;}};};
  const ids=["version","notice","permission","global-mode","queue","bytes","busy","enable","disable-opened","stop","retry","refresh","revoke","remembered","excluded","remembered-count","excluded-count",
    "archive-directory","archive-status","archive-reveal","archive-refresh","capture-profile","capture-background","reset-preferences","recovery-status",
    "loaded-refresh","loaded-status","loaded-rows","loaded-recheck","loaded-resume","loaded-next","health-refresh","health-status","health-records","health-chats","health-policy","health-capacity","health-utilization","health-ids","health-multiple","health-unrecognized","coverage-refresh","coverage-next","coverage-clear","coverage-recheck","coverage-status","coverage-rows"];
  const elements=Object.fromEntries(ids.map(id=>[id,make()]));
  let redundant=0;
  for(const [id,element] of Object.entries(elements)){
    if(id==="notice")continue;
    for(const prop of ["textContent","disabled","hidden","checked","value"]){
      let value=element[prop];
      Object.defineProperty(element,prop,{enumerable:true,get:()=>value,set(next){if(next===value)redundant++;value=next;}});
    }
  }
  let state={ok:true,permitted:false,opened:false,queued:0,capacity:8,bytes:0,busy:false,remembered:[],excluded:[],...approvals};
  vm.runInNewContext(source,{confirm:()=>allow,setTimeout:(fn,ms)=>setTimeout(fn,Math.min(ms,20)),clearTimeout,document:{getElementById:id=>elements[id],createElement:make},
    chrome:{runtime:{getManifest:()=>({version:"0.8.0"}),getPlatformInfo:async()=>({os:platform}),sendMessage:async request=>{
      calls.push(request);
      if(readReplies[request.type])return readReplies[request.type](request);
      if(request.type==="capture-settings-state"&&stateReply)return stateReply(state);
      if(request.type==="capture-settings-coverage")return {ok:true,observed:2,gaps:1,capacity:512,archiveAvailable:true,rows:[{conversation:"fixture",gap:true,savedMessages:0,retired:false}],nextOffset:null};
      if(request.type==="capture-settings-clear-coverage")return {ok:true};
      if(request.type==="capture-settings-recheck-gaps")return {ok:true,permitted:true,requested:1,attempted:1};
      if(request.type==="capture-settings-archive")return typeof archiveResult==="function"?archiveResult():archiveResult;
      if(request.type==="capture-settings-reveal")return revealResult;
      if(request.type==="capture-settings-loaded")return request.afterTabId===10?
        {ok:true,permitted:true,rows:[{conversation:"second",state:"off",approved:true}],remaining:0,nextAfterTabId:null}:
        {ok:true,permitted:true,rows:[{conversation:"fixture",state:"watching",approved:true,completedSweeps:2,limitedSweeps:1,committed:3}],remaining:1,nextAfterTabId:10};
      if(request.type==="capture-settings-recheck-loaded")return {ok:true,permitted:true,rows:[],remaining:0,requested:1,attempted:1};
      if(request.type==="capture-settings-resume-loaded")return {ok:true,permitted:true,rows:[{conversation:"second",state:"watching",approved:true}],remaining:0,nextAfterTabId:null,requested:1,attempted:1};
      if(request.type==="capture-settings-health")return {ok:true,transcripts_enabled:true,persistent_memory_enabled:true,recall_allowed:true,transcript_records:6,conversations:2,browser_records:5,browser_conversations:2,browser_message_ids:3,browser_edited_ids:1,browser_unrecognized_records:1,archive_quota_bytes:67108864,database_bytes:1048576,reusable_page_bytes:4096,over_quota:false};
      if(request.type==="capture-settings-preferences")state={...state,preferences:request.preferences};
      if(request.action==="opened-capture")state={...state,permitted:true,opened:true,queued:1,bytes:2048};
      if(request.action==="disable-opened")state={...state,opened:false,queued:0,bytes:0};
      if(request.type==="capture-settings-retry")state={...state,queued:0,bytes:0};
      return state;
    }},permissions:{request:async()=>{permissionRequests++;return true;},remove:async()=>{state={...state,permitted:false,opened:false};return true;}}}});
  return {elements,calls,permissionRequests:()=>permissionRequests,created:()=>created,redundant:()=>redundant,
    changeApprovals:update=>{state={...state,...update};}};
}
test("settings UI enables modes only after consent, displays queue, retries and revokes",async()=>{
  const ui=fixture();
  await settled();
  assert.equal(ui.elements.version.textContent,"v0.8.0");
  assert.equal(ui.elements.enable.disabled,false);
  assert.equal(ui.elements.retry.disabled,true);
  await ui.elements.enable.click();
  assert.equal(ui.permissionRequests(),1);
  assert.equal(ui.elements["global-mode"].textContent,"All opened chats: enabled");
  assert.equal(ui.elements.queue.textContent,"1 / 8");
  assert.equal(ui.elements.bytes.textContent,"2.0 KiB");
  await ui.elements.retry.click();
  assert.equal(ui.elements.queue.textContent,"0 / 8");
  await ui.elements["disable-opened"].click();
  assert.equal(ui.elements["global-mode"].textContent,"All opened chats: disabled");
  await ui.elements.revoke.click();
  assert.match(ui.elements.permission.textContent,/No persistent/);
});
test("unchanged settings refresh performs no redundant status or control writes",async()=>{
  const ui=fixture();await settled();
  const before=ui.redundant();
  for(let i=0;i<20;i++)await ui.elements.refresh.click();
  assert.equal(ui.redundant()-before,0);
});
test("local recovery refresh has visible in-place pending, success and stale-error feedback",async()=>{
  let respond,mode="normal";
  const ui=fixture(true,{stateReply:state=>mode==="pending"?new Promise(resolve=>respond=()=>resolve(state)):mode==="stalled"?new Promise(()=>{}):mode==="error"?{error:"Storage unavailable."}:state});
  await settled();
  const status=ui.elements["recovery-status"];
  assert.match(status.textContent,/checked/i);
  mode="pending";
  const pending=ui.elements.refresh.click();
  assert.match(status.textContent,/checking/i);
  assert.equal(ui.elements.refresh.disabled,true);
  respond();await pending;
  assert.match(status.textContent,/checked/i);
  assert.equal(ui.elements.queue.textContent,"0 / 8");
  ui.changeApprovals({queued:2,bytes:4096});
  mode="normal";await ui.elements.refresh.click();
  assert.equal(ui.elements.queue.textContent,"2 / 8");
  assert.equal(ui.elements.bytes.textContent,"4.0 KiB");
  mode="error";await ui.elements.refresh.click();
  assert.match(status.textContent,/stale.*Storage unavailable/i);
  assert.equal(ui.elements.queue.textContent,"2 / 8");
  mode="stalled";await ui.elements.refresh.click();
  assert.match(status.textContent,/stale.*timed out/i);
  assert.equal(ui.elements.refresh.disabled,false);
  mode="normal";ui.changeApprovals({queued:0,bytes:0});await ui.elements.refresh.click();
  assert.equal(ui.elements.queue.textContent,"0 / 8");
  assert.match(status.textContent,/checked/i);
  assert.equal(ui.calls.filter(r=>r.type==="capture-settings-archive").length,1);
  assert.equal(ui.permissionRequests(),0);
});
test("settings UI does not request permission or change mode after cancelled confirmation",async()=>{
  const ui=fixture(false);
  await settled();
  await ui.elements.enable.click();
  assert.equal(ui.permissionRequests(),0);
  assert.deepEqual(ui.calls.map(({type})=>type),["capture-settings-state","capture-settings-archive"]);
});

test("performance preferences save and reset without asking for site permission",async()=>{
  const ui=fixture();
  await settled();
  const profile=ui.elements["capture-profile"],background=ui.elements["capture-background"];
  const reset=ui.elements["reset-preferences"];
  assert.equal(profile.value,"balanced");
  assert.equal(background.checked,true);
  assert.equal(reset.disabled,true);
  profile.value="low-impact";
  await profile.click();
  background.checked=false;
  await background.click();
  assert.equal(ui.permissionRequests(),0);
  assert.equal(reset.disabled,false);
  assert.equal(ui.elements.notice.textContent,"Capture preferences saved.");
  assert.equal(JSON.stringify(ui.calls.at(-1)),JSON.stringify({type:"capture-settings-preferences",preferences:{profile:"low-impact",background:false}}));
  await reset.click();
  assert.equal(profile.value,"balanced");
  assert.equal(background.checked,true);
  assert.equal(reset.disabled,true);
});
test("unchanged approval lists reuse DOM rows during pending and completed settings refreshes",async()=>{
  const remembered=Array.from({length:256},(_,i)=>({id:"remembered-"+i,durable:i%2===0}));
  const excluded=Array.from({length:256},(_,i)=>"excluded-"+i);
  const ui=fixture(true,{approvals:{remembered,excluded}});
  await settled();
  const first=ui.elements.remembered.children[0];
  const unaffected=ui.elements.remembered.children[1];
  const second=ui.elements.excluded.children[0];
  const buttons=first.children[1].children;
  const before=ui.created();
  const pending=ui.elements.refresh.click();
  assert.equal(ui.elements.remembered.children[0],first);
  assert.ok(buttons.every(b=>b.disabled));
  await pending;
  assert.equal(ui.created()-before,0);
  assert.equal(ui.elements.excluded.children[0],second);
  assert.ok(buttons.every(b=>!b.disabled));
  ui.changeApprovals({remembered:remembered.map((x,i)=>i===0?{...x,durable:false}:x)});
  const beforeEdit=ui.created();
  await ui.elements.refresh.click();
  assert.notEqual(ui.elements.remembered.children[0],first);
  assert.equal(ui.elements.remembered.children[1],unaffected);
  assert.equal(ui.created()-beforeEdit,7);
  assert.equal(ui.elements.remembered.children[0].children[0].children[1].textContent,"Memory-only retry");
  assert.equal(ui.elements.excluded.children[0],second);
  const changed=ui.elements.remembered.children[0];
  ui.changeApprovals({remembered:[remembered[1],{...remembered[0],durable:false}]});
  const beforeReorder=ui.created();
  await ui.elements.refresh.click();
  assert.deepEqual(ui.elements.remembered.children,[unaffected,changed]);
  assert.equal(ui.created()-beforeReorder,0);
  ui.changeApprovals({opened:true});
  await ui.elements.refresh.click();
  assert.equal(ui.elements.excluded.children[0].children[1].children[0].textContent,"Include in all-opened mode");
});
test("loaded conversation inspection is explicit and renders metadata only",async()=>{
  const ui=fixture();
  await settled();
  assert.equal(ui.calls.filter(r=>r.type==="capture-settings-loaded").length,0);
  ui.elements["loaded-refresh"].disabled=false;
  await ui.elements["loaded-refresh"].click();
  assert.match(ui.elements["loaded-status"].textContent,/1 tabs inspected; 1 beyond/);
  assert.equal(ui.elements["loaded-rows"].children.length,1);
  assert.equal(ui.elements["loaded-next"].disabled,false);
  await ui.elements["loaded-next"].click();
  assert.equal(ui.calls.at(-1).afterTabId,10);
  assert.equal(ui.elements["loaded-next"].disabled,true);
  await ui.elements["loaded-resume"].click();
  assert.equal(ui.calls.at(-1).type,"capture-settings-resume-loaded");
  assert.equal(ui.calls.at(-1).afterTabId,10);
  assert.match(ui.elements["loaded-status"].textContent,/Active after resume: 1 of 1/);
  await ui.elements["loaded-recheck"].click();
  assert.match(ui.elements["loaded-status"].textContent,/Recheck accepted by 1 of 1/);
  assert.match(ui.elements["loaded-status"].textContent,/delivery not verified/);
  assert.equal(ui.permissionRequests(),0);
});
test("archive health is requested only on demand",async()=>{
  const ui=fixture();
  await settled();
  assert.equal(ui.calls.filter(r=>r.type==="capture-settings-health").length,0);
  ui.elements["health-refresh"].disabled=false;
  await ui.elements["health-refresh"].click();
  assert.equal(ui.elements["health-records"].textContent,"5");
  assert.equal(ui.elements["health-chats"].textContent,"2");
  assert.equal(ui.elements["health-policy"].textContent,"Allowed");
  assert.equal(ui.elements["health-ids"].textContent,"3");
  assert.equal(ui.elements["health-multiple"].textContent,"1");
  assert.equal(ui.elements["health-unrecognized"].textContent,"1");
  assert.match(ui.elements["health-capacity"].textContent,/64.00 MiB.*1.00 MiB/);
  assert.equal(ui.elements["health-utilization"].value,1048576);
  assert.equal(ui.permissionRequests(),0);
});
test("stalled read-only archive inspections release controls and allow explicit retry",async()=>{
  const replies={};
  const ui=fixture(true,{readReplies:replies});
  await settled();
  for(const [kind,button,status] of [
    ["archive","archive-refresh","archive-status"],
    ["health","health-refresh","health-status"],
    ["loaded","loaded-refresh","loaded-status"],
    ["coverage","coverage-refresh","coverage-status"]
  ]){
    replies["capture-settings-"+kind]=()=>new Promise(()=>{});
    const pending=ui.elements[button].click();
    assert.equal(ui.elements[button].disabled,true);
    await pending;
    assert.equal(ui.elements[button].disabled,false);
    assert.match(ui.elements[status].textContent,/timed out/i);
    delete replies["capture-settings-"+kind];
    await ui.elements[button].click();
    assert.equal(ui.elements[button].disabled,false);
    assert.doesNotMatch(ui.elements[status].textContent,/timed out/i);
  }
  assert.equal(ui.permissionRequests(),0);
  assert.equal(ui.calls.filter(r=>r.type==="capture-settings-health").length,2);
});
test("archive health distinguishes unavailable policy from disabled policy",async()=>{
  const ui=fixture(true,{readReplies:{"capture-settings-health":()=>({ok:true})}});
  await settled();
  await ui.elements["health-refresh"].click();
  assert.equal(ui.elements["health-policy"].textContent,"Unknown");
  assert.match(ui.elements["health-status"].textContent,/policy unavailable/i);
});
test("archive-only health displays capacity but never transcript counts",async()=>{
  let reply={ok:true,recall_allowed:false,archive_recall_allowed:true,
    browser_records:8,browser_conversations:2,browser_message_ids:7,
    archive_quota_bytes:67108864,database_bytes:61440,reusable_page_bytes:4096};
  const ui=fixture(true,{readReplies:{"capture-settings-health":()=>reply}});
  await settled();
  await ui.elements["health-refresh"].click();
  assert.equal(ui.elements["health-policy"].textContent,"Disabled");
  assert.equal(ui.elements["health-records"].textContent,"—");
  assert.equal(ui.elements["health-ids"].textContent,"—");
  assert.match(ui.elements["health-capacity"].textContent,/Archive access: Allowed/);
  assert.equal(ui.elements["health-utilization"].value,61440);
  reply={...reply,archive_recall_allowed:false};
  await ui.elements["health-refresh"].click();
  assert.match(ui.elements["health-capacity"].textContent,/Archive access: Disabled/);
  assert.equal(ui.elements["health-utilization"].hidden,true);
  assert.doesNotMatch(ui.elements["health-capacity"].textContent,/Main database/);
  assert.equal(ui.permissionRequests(),0);
});
test("coverage inspection is on demand and clearing is explicit",async()=>{
  const ui=fixture();await settled();
  assert.ok(!ui.calls.some(r=>r.type==="capture-settings-coverage"));
  await ui.elements["coverage-refresh"].click();
  assert.match(ui.elements["coverage-status"].textContent,/2 \/ 512 observed conversations; 1 with known gaps/);
  assert.equal(ui.elements["coverage-rows"].children.length,1);
  assert.match(JSON.stringify(ui.elements["coverage-rows"].children),/0 committed message IDs; no committed IDs found/);
  await ui.elements["coverage-recheck"].click();
  assert.match(ui.elements["coverage-status"].textContent,/Gap recheck accepted by 1 of 1/);
  await ui.elements["coverage-clear"].click();
  assert.equal(ui.calls.at(-2).type,"capture-settings-clear-coverage");
  assert.equal(ui.permissionRequests(),0);
});

test("settings shows the local archive and reveals it only on request",async()=>{
  const directory="/Users/fixture/Local Archive/<archive>";
  const ui=fixture(true,{archiveResult:{ok:true,directory,exists:true,revealSupported:true}});
  await settled();
  assert.equal(ui.elements["archive-directory"].textContent,directory);
  assert.equal(ui.elements["archive-directory"].hidden,false);
  assert.equal(ui.elements["archive-reveal"].textContent,"Reveal in Finder");
  assert.equal(ui.elements["archive-reveal"].disabled,false);
  assert.deepEqual(ui.calls.map(({type})=>type),["capture-settings-state","capture-settings-archive"]);
  await ui.elements.refresh.click();
  assert.equal(ui.calls.filter(({type})=>type==="capture-settings-archive").length,1);
  await ui.elements["archive-reveal"].click();
  assert.deepEqual({...ui.calls.at(-1)},{type:"capture-settings-reveal"});
  assert.match(ui.elements["archive-status"].textContent,/opened/i);
});

test("settings explains a missing folder and supports explicit refresh and portable reveal",async()=>{
  let archive={ok:true,directory:"/home/fixture/archive",exists:false,revealSupported:true};
  const ui=fixture(true,{platform:"linux",archiveResult:()=>archive,revealResult:{error:"Could not open this folder."}});
  await settled();
  assert.equal(ui.elements["archive-reveal"].textContent,"Show archive folder");
  assert.equal(ui.elements["archive-reveal"].disabled,true);
  assert.match(ui.elements["archive-status"].textContent,/has not been created/i);
  archive={...archive,exists:true};
  await ui.elements["archive-refresh"].click();
  assert.equal(ui.elements["archive-reveal"].disabled,false);
  await ui.elements["archive-reveal"].click();
  assert.equal(ui.elements["archive-status"].textContent,"Could not open this folder.");
  archive={...archive,revealSupported:false};
  await ui.elements["archive-refresh"].click();
  assert.equal(ui.elements["archive-reveal"].hidden,true);
  archive={error:"Native helper unavailable."};
  await ui.elements["archive-refresh"].click();
  assert.equal(ui.elements["archive-directory"].textContent,"");
  assert.equal(ui.elements["archive-directory"].hidden,true);
  assert.equal(ui.elements["archive-status"].textContent,"Native helper unavailable.");
});

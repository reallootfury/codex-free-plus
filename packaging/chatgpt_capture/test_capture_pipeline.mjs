// Browser API/DOM fixture, real collector, worker, native framing and bridge.
// Never use a personal browser session or an existing conversation archive.
import assert from "node:assert/strict";
import {execFile} from "node:child_process";
import {webcrypto} from "node:crypto";
import {mkdtempSync,readFileSync,writeFileSync,rmSync} from "node:fs";
import {tmpdir} from "node:os";
import {join,resolve} from "node:path";
import {fileURLToPath} from "node:url";
import {promisify} from "node:util";
import test from "node:test";
import vm from "node:vm";

const binary=process.env.CODEX_FREE_CAPTURE_TEST_BINARY;
const exec=promisify(execFile);
const source=file=>readFileSync(new URL("extension/"+file,import.meta.url),"utf8");
const id="01234567-89ab-cdef-0123-456789abcdef";
const extension="a".repeat(32);
const origin="chrome-extension://"+extension+"/";
const url="https://chatgpt.com/c/"+id;

for (const fixture of ["legacy","timeline","transcript","large-transcript","extended-transcript"]) {
const layout=fixture.endsWith("-transcript")?"transcript":fixture;
test("real capture pipeline: "+fixture+" rendered fixture becomes archived messages",
     {skip:!binary,timeout:30000},async t=>{
  const root=mkdtempSync(join(tmpdir(),"cf-capture-pipeline-"));
  t.after(()=>rmSync(root,{recursive:true,force:true}));
  const config=join(root,"settings.json");
  writeFileSync(config,JSON.stringify({memory:{dir:join(root,"archive"),transcriptsEnabled:true}}));
  const host=fileURLToPath(new URL("native_host.py",import.meta.url));
  let workerReceive,now=0;
  const collectorListeners=[];
  const timers=[];
  const wallTimers=new Set();
  t.after(()=>{for(const timer of wallTimers)clearTimeout(timer);});
  const tab={id:1,url};
  const durable=fixture.endsWith("-transcript");
  const storage=durable?{rememberedConversations:[id],durableCaptureConversations:[id]}:{};
  let alarm,nativeImports=0,committedImports=0,pendingBodyReads=0,lastImportBytes=0;
  async function native(_name,request){
    const body=Buffer.from(JSON.stringify(request));
    if(!request.type){nativeImports++;lastImportBytes=body.length;}
    const header=Buffer.alloc(4);header.writeUInt32LE(body.length);
    const child=exec(process.env.CODEX_FREE_CAPTURE_TEST_PYTHON??"python3",
      ["-I",host,"--executable",resolve(binary),"--project",root,"--config",config,
       "--extension-id",extension,"--",origin],{encoding:"buffer",maxBuffer:65536});
    child.child.stdin.end(Buffer.concat([header,body]));
    const {stdout,stderr}=await child;
    assert.equal(stderr.length,0);
    assert.equal(stdout.readUInt32LE(0),stdout.length-4);
    const receipt=JSON.parse(stdout.subarray(4));
    if(!request.type&&receipt.ok===true)committedImports++;
    return receipt;
  }
  function dispatch(listener,message,sender){
    return new Promise(resolve=>{
      const asyncResponse=[listener].flat().map(handler=>handler(message,sender,resolve)).includes(true);
      if(!asyncResponse)resolve(undefined);
    });
  }
  const worker=vm.createContext({URL,TextEncoder,TextDecoder,btoa,atob,crypto:webcrypto,importScripts(){},setTimeout,clearTimeout,
    chrome:{runtime:{id:extension,getURL:name=>origin+name,
      onMessage:{addListener:fn=>workerReceive=fn},sendNativeMessage:native,
      connectNative:name=>{
        let onMessage,onDisconnect,closed=false;
        return {onMessage:{addListener:fn=>onMessage=fn},onDisconnect:{addListener:fn=>onDisconnect=fn},
          postMessage:request=>{void native(name,request).then(receipt=>{if(!closed)onMessage(receipt);},()=>{if(!closed)onDisconnect();});},
          disconnect:()=>{closed=true;}};
      }},
      permissions:{contains:async()=>durable},action:{setBadgeText:async()=>{},setBadgeBackgroundColor:async()=>{},setTitle:async()=>{}},
      alarms:{get:async()=>alarm,create:async()=>{alarm=true;},clear:async()=>{alarm=undefined;},onAlarm:{addListener(){}}},
      storage:{local:{get:async keys=>Object.fromEntries([keys].flat().map(key=>{
        if(key.startsWith("durableCapturePending"))pendingBodyReads++;
        return [key,storage[key]];
      })),getKeys:async()=>Object.keys(storage),set:async value=>Object.assign(storage,value),
        remove:async key=>{delete storage[key];},setAccessLevel:async()=>{}}},
      tabs:{onUpdated:{addListener(){}},get:async()=>tab,query:async()=>[tab],
        sendMessage:async(_,message)=>dispatch(collectorListeners,message,{id:extension})},
      scripting:{executeScript:async({files})=>{
        for(const file of files)vm.runInContext(source(file),collector);
      }}}});
  vm.runInContext(source("protocol.js"),worker);
  vm.runInContext(source("service-worker.js"),worker);
  const text=durable?"Synthetic pipeline capture fixture 🚀 "+String.fromCharCode(92,34,10).repeat(fixture==="extended-transcript"?699000:300000)+" Final large-message receipt QZ-116":"Synthetic pipeline capture fixture";
  const style={display:"block",visibility:"visible",opacity:"1",contentVisibility:"visible"};
  const message={matches:selector=>selector==="[data-message-author-role]",closest:()=>null,checkVisibility:()=>false,
    style:{...style,display:"contents"},dataset:{messageAuthorRole:"user",messageId:id}};
  const prose={closest:()=>null,checkVisibility:()=>true,innerText:text,
    ownerDocument:{createTreeWalker(){let done=false;return {nextNode:()=>done?null:(done=true,{length:text.length})};}}};
  message.querySelector=()=>prose;
  if(layout==="legacy"){
    prose.closest=selector=>selector.includes("[data-message-author-role]")?message:null;
    const extraText="Second legacy prompt section QZ-098";
    const extra={...prose,innerText:extraText,
      ownerDocument:{createTreeWalker(){let done=false;return {nextNode:()=>done?null:(done=true,{length:extraText.length})};}}};
    message.querySelectorAll=selector=>selector===".whitespace-pre-wrap"?[{...prose,checkVisibility:()=>false},prose,extra]:[];
  }
  if(layout!=="legacy"){
    const attrs=layout==="timeline"?{
      "data-chatgpt-search-unit-key":"fallback-turn-1:0:user",
      "data-chatgpt-search-message-ids":id+" "+id
    }:{"data-message-role":"user"};
    message.dataset={};
    message.id=id;
    message.getAttribute=name=>attrs[name]??null;
    message.matches=selector=>layout==="timeline"?selector.startsWith("[data-chatgpt-search-unit-key]"):selector==="li[data-message-role][id]";
    message.closest=selector=>layout==="transcript"&&selector==="ol[data-conversation-transcript]"?{}:null;
    const extraPrompt="Second rendered prompt section QZ-099";
    const extraProse={...prose,innerText:extraPrompt,
      ownerDocument:{createTreeWalker(){let done=false;return {nextNode:()=>done?null:(done=true,{length:extraPrompt.length})};}}};
    const bubble={querySelector:()=>null,
      querySelectorAll:()=>layout==="timeline"?[{...prose,checkVisibility:()=>false},prose,extraProse]:[prose],closest:()=>null};
    message.querySelector=selector=>selector==="[data-user-message-bubble]"?bubble:null;
    message.querySelectorAll=selector=>selector==="[data-user-message-bubble]"?[bubble]:[];
  }
  const messages=[message];
  if(layout==="timeline"){
    const assistantId="11111111-2222-4333-8444-555555555555";
    const answerText="Synthetic assistant response fixture";
    const answerBody={...prose,innerText:answerText};
    const secondBody={...prose,innerText:"Second rendered response section QZ-094"};
    messages.push({
      matches:selector=>selector.startsWith("[data-chatgpt-search-unit-key]"),
      getAttribute:name=>({"data-chatgpt-search-unit-key":"fallback-turn-1:1:assistant",
        "data-chatgpt-search-message-ids":assistantId+" "+assistantId}[name]??null),
      closest:()=>null,checkVisibility:()=>true,
      querySelector:selector=>selector==="[data-response-body]"?answerBody:null,
      querySelectorAll:selector=>selector==="[data-response-body]"?[answerBody,secondBody]:[]
    });
  }
  const expected=messages.length;
  const oldId="22222222-3333-4444-8555-666666666666";
  const oldText="Older history message after a scroll, verification receipt ZR-841";
  const main={contains:node=>node===main||messages.includes(node),clientHeight:200,scrollHeight:350,scrollTop:150,
    style:{...style,overflowY:"auto"},scrollTo({top}){
      this.scrollTop=top;
      assert.equal(top,0);
      messages.unshift({...messages[1],getAttribute:name=>({"data-chatgpt-search-unit-key":"fallback-turn-0:1:assistant",
        "data-chatgpt-search-message-ids":oldId}[name]??null),
        querySelector:selector=>selector==="[data-response-body]"?{...prose,innerText:oldText}:null,
        querySelectorAll:selector=>selector==="[data-response-body]"?[{...prose,innerText:oldText}]:[]});
    }};
  const collector=vm.createContext({URL,TextEncoder,TextDecoder,btoa,atob,crypto:webcrypto,location:{href:url},performance:{now:()=>now},
    getComputedStyle:node=>node.style??style,NodeFilter:{SHOW_TEXT:4,SHOW_ELEMENT:1},
    MutationObserver:class{observe(){}disconnect(){}},setInterval:()=>1,clearInterval(){},
    clearTimeout(timer){if(timer?.wall){clearTimeout(timer.wall);wallTimers.delete(timer.wall);}else if(timer)timer.cancelled=true;},
    setTimeout(fn,delay){
      // Native subprocesses use wall time, not the accelerated DOM
      // stabilization clock. Never fast-forward a delivery deadline
      // while the real helper is still running.
      if(delay>=60000){const wall=setTimeout(()=>{wallTimers.delete(wall);fn();},delay);wallTimers.add(wall);return {wall};}
      const timer={fn,at:now+delay};timers.push(timer);return timer;
    },
    document:{body:{},visibilityState:"visible",addEventListener(){},removeEventListener(){},querySelector:selector=>selector===(layout==="timeline"?'[data-app-action-timeline-scroll][role="region"]':layout==="transcript"?"ol[data-conversation-transcript]":'[role="main"]')?main:null,
      createTreeWalker(){let i=0;return {currentNode:main,nextNode(){return (this.currentNode=messages[i++])??null;}};}},
    chrome:{runtime:{id:extension,onMessage:{addListener:fn=>collectorListeners.push(fn)},
      sendMessage:payload=>dispatch(workerReceive,payload,
        {id:extension,url,frameId:0,documentLifecycle:"active",tab:{id:1}})}}});
  vm.runInContext(source("protocol.js"),collector);
  vm.runInContext(source("collector.js"),collector);
  const popup=(type,extra={})=>dispatch(workerReceive,{type,tabId:1,...extra},{id:extension,url:origin+"popup.html"});
  function stepTimer(){
    timers.sort((a,b)=>a.at-b.at);
    while(timers[0]?.cancelled)timers.shift();
    const timer=timers.shift();
    if(timer){now=timer.at;timer.fn();}
  }
  assert.equal((await popup("capture-popup-check")).savedMessages,0);
  assert.match((await popup("capture-popup-history",{action:"start",conversation:id})).error,/Start capture/);
  assert.equal((await popup("capture-popup-toggle")).active,true);
  // Collector's scheduled scans are asynchronous. Wait for an actual
  // acknowledgement, not a fixed elapsed delay or an ON badge.
  for(let i=0;i<100;i++){
    stepTimer();
    await new Promise(r=>setTimeout(r,20));
    const state=await popup("capture-popup-state");
    if(durable?committedImports===1:state.diagnostics.committed===expected)break;
  }
  const status=await popup("capture-popup-state");
  assert.equal(status.diagnostics[durable?"buffered":"committed"],expected,JSON.stringify(status.diagnostics));
  assert.equal((await popup("capture-popup-check")).savedMessages,expected);
  assert.equal(nativeImports,1);
  if(durable){
    assert.equal(status.diagnostics.packedWireAcknowledgements,1);
    assert.equal(pendingBodyReads,0,"the freshly persisted extended frame must reach the real importer without a storage readback");
    assert.equal(Object.hasOwn(storage,"durableCapturePending"),false);
    t.diagnostic(`Delivered the ${lastImportBytes}-byte durable frame without a storage readback`);
    const child=exec(resolve(binary),["context-history","chat-preview","--work-dir",root,"--config",config,"--conversation","large-cross-chat-preview","--context-bytes","8192","--include-project-memory"],{encoding:"utf8",maxBuffer:65536});
    child.child.stdin.end("Find QZ-116");
    const preview=JSON.parse((await child).stdout.trim().split("\n").at(-1));
    assert.ok(JSON.stringify(preview.input).includes("Final large-message receipt QZ-116"));
  }
  if(layout==="legacy"){
    const child=exec(resolve(binary),["context-history","chat-preview","--work-dir",root,
      "--config",config,"--conversation","legacy-cross-chat-preview","--context-bytes","8192",
      "--include-project-memory"],{encoding:"utf8",maxBuffer:65536});
    child.child.stdin.end("Find QZ-098");
    const preview=JSON.parse((await child).stdout.trim().split("\n").at(-1));
    assert.ok(JSON.stringify(preview.input).includes("Second legacy prompt section QZ-098"));
  }
  if(layout==="timeline"){
    assert.equal(status.diagnostics.timelineUnits,2);
    assert.equal(status.diagnostics.timelineIds,2);
    assert.equal(status.diagnostics.roleElements,0,"fixture must reproduce the live zero legacy-marker symptom");
    assert.equal(await dispatch(workerReceive,{type:"capture-popup-history",tabId:1,action:"start",conversation:id},
      {id:extension,url,frameId:0,tab}),undefined,"a content script cannot request scrolling via the worker");
    const stale=await popup("capture-popup-history",{action:"start",conversation:"aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"});
    assert.match(stale.error,/conversation changed/);
    assert.equal(main.scrollTop,150);
    assert.equal((await popup("capture-popup-history",{action:"start",conversation:id})).history.phase,"running");
    for(let i=0;i<100;i++){
      stepTimer();
      await new Promise(r=>setTimeout(r,10));
      if((await popup("capture-popup-state")).history.phase!=="running")break;
    }
    assert.equal((await popup("capture-popup-state")).history.phase,"top");
    assert.equal((await popup("capture-popup-check")).savedMessages,expected+1);
    assert.equal(nativeImports,2,"newly rendered older row should commit once");
    // Another authorized top-frame submission joins the same project
    // archive without merging conversation identities. Verify actual
    // cross-chat retrieval through the local-only owned-host preview.
    const other="aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const otherText="Synthetic pipeline capture fixture: quartz adapter";
    const revision=await worker.codexFreeCaptureProtocol.revision(other,"user",otherText);
    assert.equal(await dispatch(workerReceive,{type:"capture",conversation:other,
      messages:[{message_id:revision,role:"user",text:otherText}]},
      {id:extension,url:"https://chatgpt.com/c/"+other,frameId:0,documentLifecycle:"active",tab:{id:2}}),true);
    assert.equal((await native("",{type:"status",conversation:other})).savedMessages,1);
    assert.equal((await popup("capture-popup-check")).savedMessages,expected+1);
    async function preview(goal){
      const child=exec(resolve(binary),["context-history","chat-preview","--work-dir",root,
        "--config",config,"--conversation","isolated-cross-chat-preview","--context-bytes","8192",
        "--include-project-memory"],{encoding:"utf8",maxBuffer:65536});
      child.child.stdin.end(goal);
      return JSON.parse((await child).stdout.trim().split("\n").at(-1));
    }
    const result=await preview("pipeline capture fixture");
    assert.equal(result.local_only,true);
    assert.equal(result.project_memory_in_preview,true);
    assert.equal(result.project_memory_sent,false);
    const packed=JSON.stringify(result.input);
    assert.ok(packed.includes("web-visible:"+id));
    assert.ok(packed.includes("web-visible:"+other));
    assert.ok(packed.includes(otherText));
    const recovered=JSON.stringify((await preview("Find receipt ZR-841")).input);
    assert.ok(recovered.includes("web-visible:"+id));
    assert.ok(recovered.includes(oldText),"an older mounted row must be retrievable from a new conversation");
    const multipart=JSON.stringify((await preview("Find QZ-094")).input);
    assert.ok(multipart.includes("Second rendered response section QZ-094"),
      "all rendered response sections must survive the native import and cross-chat retrieval");
    const promptParts=JSON.stringify((await preview("Find QZ-099")).input);
    assert.ok(promptParts.includes("Second rendered prompt section QZ-099"),
      "all rendered prompt sections must survive the native import and cross-chat retrieval");
  }
  const health=await native("",{type:"archive-health"});
  assert.equal(health.archive_recall_allowed,true);
  assert.equal(health.recall_allowed,true);
  assert.ok(health.browser_records>0&&health.database_bytes>0);
  writeFileSync(config,JSON.stringify({memory:{dir:join(root,"archive"),transcriptsEnabled:false}}));
  const archiveOnly=await native("",{type:"archive-health"});
  assert.equal(archiveOnly.archive_recall_allowed,true);
  assert.equal(archiveOnly.recall_allowed,false);
  assert.equal(archiveOnly.browser_records,null);
  assert.equal(archiveOnly.browser_message_ids,null);
  assert.equal(archiveOnly.database_bytes,health.database_bytes);
  assert.ok(!Object.hasOwn(archiveOnly,"working"));
});
}

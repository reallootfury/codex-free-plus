import assert from "node:assert/strict";
import {createHash} from "node:crypto";
import {readFileSync} from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = (file) => readFileSync(new URL(`extension/${file}`, import.meta.url), "utf8");
const id = "bfc86df5-6520-41a4-9e52-29023abae247";
const url = `https://chatgpt.com/c/${id}`;
const storedKeys=(state,key)=>Object.fromEntries((Array.isArray(key)?key:[key]).map(k=>[k,state[k]]));

function runtime(extra = {}) {
  const context = vm.createContext({URL, TextEncoder, TextDecoder, btoa, atob, crypto, setTimeout, clearTimeout, ...extra});
  vm.runInContext(source("protocol.js"), context);
  return context;
}

test("capture only recognizes ChatGPT conversation routes and allowed records", async () => {
  const protocol = runtime().codexFreeCaptureProtocol;
  assert.equal(protocol.conversationId(url), id);
  assert.equal(protocol.conversationId(`https://chatgpt.com/g/g-p-project/c/${id}?x=y`), id);
  for (const candidate of [
    `https://notchatgpt.com/c/${id}`,
    `https://attacker@chatgpt.com/c/${id}`,
    `http://chatgpt.com/c/${id}`,
    `https://chatgpt.com/share/${id}`,
    `https://chatgpt.com/c/${id}/more`,
  ]) assert.equal(protocol.conversationId(candidate), null);

  const text = "Unicode 🎮 and line breaks\n";
  const message_id = await protocol.revision(id, "assistant", text);
  assert.equal(await protocol.revision(id.toUpperCase(), "assistant", text), message_id);
  assert.notEqual(await protocol.revision(id, "user", text), message_id);
  assert.notEqual(await protocol.revision(id, "assistant", text.trim()), message_id);
  assert.ok(protocol.validMessage({message_id, role: "assistant", text}));
  assert.equal(protocol.validMessage({message_id, role: "reasoning", text}), false);
  assert.equal(protocol.validText("😀".repeat(524_289)), false);
  assert.equal(protocol.validText("\ud800"), false);
});

test("canonical conversation IDs match the former round-trip without accepting URL aliases", () => {
  const protocol = runtime().codexFreeCaptureProtocol;
  const variants = [
    id, "00000000-0000-0000-0000-000000000000", id.toUpperCase(), id + "/",
    id + "\n", id + "?x=1", id + "#frag", " " + id, id + " ",
    id.replace("b", "%62"), id.replace("-", "_"), "other/../" + id,
  ];
  for (let position = 0; position < id.length; position++) {
    for (const character of ["0", "f", "-", "G", "\t", "/", "界"]) {
      variants.push(id.slice(0, position) + character + id.slice(position + 1));
    }
  }
  for (const value of variants) {
    const old = protocol.conversationId(`https://chatgpt.com/c/${value}`) === value;
    assert.equal(protocol.isCanonicalConversationId(value), old, JSON.stringify(value));
  }
  assert.equal(protocol.isCanonicalConversationId(new String(id)), false);
  assert.equal(protocol.isCanonicalConversationId({toString: () => id}), false);
  assert.equal(protocol.isCanonicalConversationId(null), false);
  assert.equal(protocol.conversationId(`https://chatgpt.com/c/${id.toUpperCase()}`), id);
});

test("settings status falls back to eight concurrent size-only reads if key enumeration fails",async()=>{
  let receive,active=0,peak=0,reads=0,fail=false,releasePermission;
  const slots={durableCapturePending:1024,durableCapturePending7:2048};
  const chrome={
    runtime:{id:"extension-id",getURL:name=>"chrome-extension://extension-id/"+name,onMessage:{addListener:fn=>receive=fn}},
    permissions:{contains:()=>new Promise(resolve=>releasePermission=()=>resolve(false))},
    storage:{local:{get:async key=>{
      assert.ok(!String(key).includes("durableCapturePending"),"status must not read pending bodies");
      return {};
    },getKeys:async()=>{throw Error("not supported");},getBytesInUse:async key=>{
      if(Array.isArray(key))return Object.values(slots).reduce((a,b)=>a+b,0);
      reads++;peak=Math.max(peak,++active);
      await new Promise(resolve=>setImmediate(resolve));active--;
      if(fail)throw Error("storage unavailable");
      return slots[key]??0;
    }}},
    tabs:{onUpdated:{addListener(){}}},action:{onClicked:{addListener(){}}}
  };
  vm.runInContext(source("service-worker.js"),runtime({chrome,importScripts(){}}));
  const sender={id:chrome.runtime.id,url:chrome.runtime.getURL("options.html")};
  const call=(fields={})=>new Promise(resolve=>assert.equal(receive({type:"capture-settings-state",...fields},sender,resolve),true));
  const pending=call();
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(reads,8,"queue metadata must start independently of pending permission lookup");
  releasePermission();
  const result=await pending;
  assert.equal(result.ok,true);assert.equal(result.queued,2);assert.equal(result.bytes,3072);
  assert.equal(reads,8);assert.equal(peak,8);
  assert.ok((await call({extra:true})).error);
  fail=true;const failed=call();releasePermission();assert.ok((await failed).error,"failure must not be reported as empty");
});

test("empty legacy settings queue uses one aggregate size lookup, with failure fallback",async()=>{
  let reads=0, fail=false, occupied=false;
  const chrome={runtime:{id:"extension-id",onMessage:{addListener(){}}},
    storage:{local:{getKeys:async()=>{throw Error("unsupported");},getBytesInUse:async keys=>{
      reads++;
      if(Array.isArray(keys)){
        if(fail)throw Error("aggregate unavailable");
        assert.equal(keys.length,8);
        return occupied?512:0;
      }
      return occupied&&keys==="durableCapturePending"?512:0;
    }}},tabs:{onUpdated:{addListener(){}}},action:{onClicked:{addListener(){}}}};
  const context=runtime({chrome,importScripts(){}});
  vm.runInContext(source("service-worker.js"),context);
  const usage=()=>vm.runInContext("queueUsage()",context);
  assert.deepEqual({...await usage()},{queued:0,bytes:0});
  assert.equal(reads,1);
  reads=0;occupied=true;
  assert.deepEqual({...await usage()},{queued:1,bytes:512});
  assert.equal(reads,9);
  reads=0;fail=true;
  assert.deepEqual({...await usage()},{queued:1,bytes:512});
  assert.equal(reads,9);
});

test("empty legacy recovery queue avoids eight body reads and preserves nonempty fallback",async()=>{
  let bodyReads=0,sizeReads=0,failSize=false;
  const pending={};
  const chrome={runtime:{id:"extension-id",onMessage:{addListener(){}}},
    storage:{local:{
      getKeys:async()=>{throw Error("unavailable");},
      getBytesInUse:async keys=>{
        sizeReads++;
        assert.equal(keys.length,8);
        if(failSize)throw Error("unavailable");
        return Object.keys(pending).length?512:0;
      },
      get:async key=>{if(typeof key==="string"&&key.startsWith("durableCapturePending"))bodyReads++;return storedKeys(pending,key);}
    }},tabs:{onUpdated:{addListener(){}}},action:{onClicked:{addListener(){}}}};
  const context=runtime({chrome,importScripts(){}});
  vm.runInContext(source("service-worker.js"),context);
  const queue=()=>vm.runInContext("queueState()",context);
  const empty=await queue();
  assert.equal(empty.free,"durableCapturePending");
  assert.equal(empty.ordered.length,0);
  assert.equal(sizeReads,1);
  assert.equal(bodyReads,0);
  const text="pending recovery";
  const message_id=await context.codexFreeCaptureProtocol.revision(id,"user",text);
  pending.durableCapturePending={conversation:id,sequence:1,messages:[{role:"user",text,message_id}]};
  const occupied=await queue();
  assert.equal(occupied.free,"durableCapturePending1");
  assert.equal(occupied.ordered.length,1);
  assert.equal(bodyReads,8);
  delete pending.durableCapturePending;
  vm.runInContext("pendingMetadata.clear()",context);
  failSize=true;
  const fallback=await queue();
  assert.equal(fallback.ordered.length,0);
  assert.equal(bodyReads,16);
});

test("approval, coverage and wire UUID checks allocate no URLs on bounded worker fixtures", async (t) => {
  let urlObjects = 0;
  class CountingURL extends URL {
    constructor(value) { super(value); urlObjects++; }
  }
  const uuid = (i) => `10000000-0000-4000-a000-${String(i).padStart(12, "0")}`;
  const remembered = Array.from({length: 258}, (_, i) => uuid(i));
  const durable = Array.from({length: 258}, (_, i) => uuid(258 + i));
  const excluded = Array.from({length: 258}, (_, i) => uuid(516 + i));
  const coverage = Array.from({length: 514}, (_, i) => ({conversation: uuid(i), gap: i % 2 === 0}));
  const state = {rememberedConversations: remembered, durableCaptureConversations: durable,
    excludedCaptureConversations: excluded, captureOpenedConversations: true};
  const context = runtime({
    URL: CountingURL, importScripts() {}, coverage,
    chrome: {
      runtime: {onMessage: {addListener() {}}},
      tabs: {onUpdated: {addListener() {}}},
      storage: {local: {get: async (keys) => storedKeys(state, keys)}}
    }
  });
  vm.runInContext(source("service-worker.js"), context);
  const snapshot = await vm.runInContext("approvalSnapshot()", context);
  assert.deepEqual([...snapshot.remembered], remembered.slice(0, 256));
  assert.deepEqual([...snapshot.durable], durable.slice(0, 256));
  assert.deepEqual([...snapshot.excluded], excluded.slice(0, 256));
  const approvalUrls = urlObjects;
  assert.equal(vm.runInContext("coverageRecords(coverage).length", context), 512);
  const coverageUrls = urlObjects - approvalUrls;
  const text = "Visible fixture";
  context.request = {conversation: id, messages: [{
    message_id: await context.codexFreeCaptureProtocol.revision(id, "user", text),
    role: "user", text
  }]};
  assert.equal(vm.runInContext("validRequest(request)", context), true);
  const wireUrls = urlObjects - approvalUrls - coverageUrls;
  assert.equal(context.codexFreeCaptureProtocol.conversationId(url), id);
  const routeUrls = urlObjects - approvalUrls - coverageUrls - wireUrls;
  t.diagnostic(`URL allocations for approvals / coverage / wire request / actual route: ${[approvalUrls, coverageUrls, wireUrls, routeUrls].join(" / ")}`);
  assert.deepEqual([approvalUrls, coverageUrls, wireUrls, routeUrls], [0, 0, 0, 1]);
});

test("visible history inventory is bounded, local and ignores hidden or message-body links",()=>{
  const other="01234567-89ab-cdef-0123-456789abcdef";
  const make=(href,{hidden=false,nav=true,main=false}={})=>({matches:s=>s==="a[href]",href,checkVisibility:()=>!hidden,
    closest:s=>s==="nav,aside,[role=navigation]"?(nav?{}:null):s.startsWith("main,")?(main?{}:null):hidden?{}:null});
  const nodes=[make(url),make(url),make(`https://chatgpt.com/g/g-p-test/c/${other}`),make(`https://chatgpt.com/c/11111111-2222-3333-4444-555555555555`,{hidden:true}),make(`https://chatgpt.com/c/22222222-2222-3333-4444-555555555555`,{main:true}),make(`https://example.org/c/${other}`),make(`https://chatgpt.com/c/33333333-2222-3333-4444-555555555555`,{nav:false})];
  const doc={body:{},createTreeWalker(){let i=0;return {nextNode:()=>nodes[i++]??null};}};
  const protocol=runtime({NodeFilter:{SHOW_ELEMENT:1}}).codexFreeCaptureProtocol;
  assert.deepEqual(JSON.parse(JSON.stringify(protocol.visibleHistoryInventory(doc))),{ids:[id,other],limited:false});
  nodes.push(...Array.from({length:40},(_,i)=>make(`https://chatgpt.com/c/00000000-0000-4000-a000-${String(i).padStart(12,"0")}`)));
  const page=protocol.visibleHistoryInventory(doc);assert.equal(page.ids.length,32);assert.equal(page.limited,true);
});

test("visible history inventory skips excluded subtrees before later navigation links", (t) => {
  const element = (markers, children = []) => {
    const node = {
      children,
      matches: selector => selector.split(",").some(term => markers.includes(term)),
      closest(selector) {
        for (let ancestor = node; ancestor; ancestor = ancestor.parentElement) {
          if (ancestor.matches(selector)) return ancestor;
        }
        return null;
      },
      checkVisibility: () => true
    };
    children.forEach((child, index) => {
      child.parentElement = node;
      child.nextElementSibling = children[index + 1];
    });
    return node;
  };
  const excludedLink = () => Object.defineProperty(element(["a[href]"]), "href", {
    get() { assert.fail("excluded message link must never be read"); }
  });
  const longTranscript = element(["main"], [element(["nav"], [excludedLink()]),
    ...Array.from({length:4500}, () => element([]))]);
  const messageWithLink = element(["[data-message-author-role]"], [excludedLink()]);
  const visibleLink = Object.assign(element(["a[href]"]), {href:url});
  const body = element([], [element([], [longTranscript]), element(["aside"], [messageWithLink, visibleLink])]);
  let visits = 0;
  const doc = {body, createTreeWalker(root) {
    function move(next) {
      if (!next) return null;
      walker.currentNode = next;
      visits++;
      return next;
    }
    const walker = {root, currentNode:root,
      nextNode() {
        if (this.currentNode.children.length) return move(this.currentNode.children[0]);
        for (let node = this.currentNode; node !== root; node = node.parentElement) {
          if (node.nextElementSibling) return move(node.nextElementSibling);
        }
        return null;
      },
      nextSibling() { return move(this.currentNode.nextElementSibling); },
      parentNode() { return this.currentNode.parentElement ? (this.currentNode = this.currentNode.parentElement) : null; }
    };
    return walker;
  }};
  const inventory = runtime({NodeFilter:{SHOW_ELEMENT:1}}).codexFreeCaptureProtocol.visibleHistoryInventory(doc);
  t.diagnostic(`inspected ${visits} elements ahead of the mounted sidebar link`);
  assert.deepEqual({ids:[...inventory.ids],limited:inventory.limited}, {ids:[id],limited:false});
  assert.equal(visits, 5);
});

test("ordinary valid text avoids UTF-8 allocation and large Unicode boundaries remain exact",()=>{
  let encodes=0;
  class CountingEncoder extends TextEncoder{
    encode(s){encodes++;return super.encode(s);}
  }
  const p=runtime({TextEncoder:CountingEncoder}).codexFreeCaptureProtocol;
  assert.equal(p.validText("ordinary text"),true);
  assert.equal(p.validText("界".repeat(87381)),true);
  assert.equal(p.validText("😀".repeat(40000)),true);
  assert.equal(p.validText("\ud800"),false);
  assert.equal(encodes,0);
  assert.equal(p.validText("界".repeat(349526),1048576),false);
  assert.equal(p.validText("界".repeat(699051)),false);
  assert.equal(p.validText("a".repeat(524288)),true);
  assert.equal(p.validText("😀".repeat(131072)),true);
  assert.equal(p.validText("😀".repeat(131073)),true);
  assert.equal(p.validText("😀".repeat(262144)),true);
  assert.equal(p.validText("😀".repeat(262145),1048576),false);
  assert.equal(p.validText("😀".repeat(524288)),true);
  assert.equal(p.validText("😀".repeat(524289)),false);
  assert.equal(p.validText("a"+"界".repeat(174762)),true);
  assert.equal(p.validText("ab界".repeat(209716),1048576),false);
  assert.equal(p.validText("ab界".repeat(419431)),false);
  assert.equal(p.validText("a".repeat(2097151)+"é"),false);
  assert.equal(p.validText(" \u00a0\ufeff\n"),false);
  const padding = "a".repeat(270_000);
  for (const text of [padding+"é"+padding+"界🚀", "é".repeat(127)+"🚀界"+padding,
    "界".repeat(128)+"🚀"+padding, "界".repeat(128)+"é"+padding+"🚀"]) {
    const bytes = Buffer.byteLength(text);
    assert.equal(p.validText(text,bytes),true);
    assert.equal(p.validText(text,bytes-1),false);
  }
  assert.equal(encodes,0);
});

test("validated text classification and packed validation agree with UTF-8 reference",()=>{
  const p=runtime().codexFreeCaptureProtocol;
  const base={message_id:id+"-"+"a".repeat(64),role:"assistant"};
  for(const text of ["a","\ufeffa","\ufeff"," \u00a0\n","a\0b","界".repeat(174762),
    "界".repeat(174763),"🚀".repeat(131072),"🚀".repeat(131073),
    "a".repeat(524284)+"🚀","a".repeat(524285)+"🚀",
    "界".repeat(349525),"界".repeat(349526),
    "a".repeat(1048576),"a".repeat(1048577),"a".repeat(2097152),"a".repeat(2097153),
    "界".repeat(699050),"界".repeat(699051),"🚀".repeat(524288),"🚀".repeat(524289)]){
    const bytes=Buffer.byteLength(text);
    const valid=bytes<=2097152&&/\S/.test(text)&&!text.includes("\0");
    const plain={...base,text};
    const packed={...base,text_b64:Buffer.from(text).toString("base64")};
    assert.equal(p.validMessage(plain),valid);
    assert.equal(p.validMessage(packed),valid);
    if(valid){
      const tier=bytes>1048576?"extended":bytes>524288?"large":"ordinary";
      assert.equal(p.messageTier(plain,p.messageWireSize(plain)),tier);
      assert.equal(p.messageTier(packed,p.messageWireSize(packed)),tier);
      assert.equal(p.largeMessage(plain),bytes>524288);
      assert.equal(p.largeMessage(packed),bytes>524288);
      assert.equal(p.extendedMessage(plain),bytes>1048576);
      assert.equal(p.extendedMessage(packed),bytes>1048576);
    }
  }
});

test("small validated wire frames need no per-message size classification",()=>{
  const p=runtime().codexFreeCaptureProtocol;
  const base={message_id:id+"-"+"a".repeat(64),role:"assistant"};
  for(const text of ["short", "界🚀".repeat(10000), "\\\"\n".repeat(10000)]){
    for(const message of [{...base,text},{...base,text_b64:Buffer.from(text).toString("base64")}]){
      const messages=Array(1).fill(message);
      const bytes=p.requestWireSize({conversation:id,messages});
      let reads=0;
      const request={conversation:id,get messages(){reads++;return messages;}};
      assert.equal(p.largeRequest(request,bytes),false);
      assert.equal(p.extendedRequest(request,bytes),false);
      assert.equal(reads,0,"an exact smaller wire size already bounds every decoded message");
    }
  }
  for(const text of ["a".repeat(524288), "a".repeat(524289), "界".repeat(349526), "🚀".repeat(262145)]){
    for(const message of [{...base,text},{...base,text_b64:Buffer.from(text).toString("base64")}]){
      const request={conversation:id,messages:[message]};
      const bytes=p.requestWireSize(request), textBytes=Buffer.byteLength(text);
      assert.equal(p.largeRequest(request,bytes),bytes>p.maxFrameBytes||textBytes>524288);
      assert.equal(p.extendedRequest(request,bytes),bytes>p.legacyLargeFrameBytes||textBytes>1048576);
    }
  }
});

test("large visible messages have a bounded lossless singleton envelope",async()=>{
  const p=runtime().codexFreeCaptureProtocol;
  const text="🚀"+"\\\"\n".repeat(300000)+" final receipt";
  assert.ok(p.validText(text),"visible messages above 512 KiB must be supported");
  const message={message_id:await p.revision(id,"assistant",text),role:"assistant",text};
  const packed=p.fitMessage(id,message);
  assert.ok(packed?.text_b64);
  assert.equal(Buffer.from(packed.text_b64,"base64").toString("utf8"),text);
  assert.equal(packed.message_id,message.message_id);
  assert.ok(p.requestWireSize({conversation:id,messages:[packed]})<=1536*1024);
  assert.equal(p.validText("😀".repeat(524289)),false);
});

test("two MiB rendered text uses a lossless singleton without widening legacy frames",async()=>{
  const p=runtime().codexFreeCaptureProtocol;
  const text="🚀"+"\\\"\n".repeat(699047)+" final";
  assert.ok(Buffer.byteLength(text)>1048576&&Buffer.byteLength(text)<=2097152);
  assert.equal(p.validText(text),true);
  const message={message_id:await p.revision(id,"assistant",text),role:"assistant",text};
  const packed=p.fitMessage(id,message);
  assert.ok(packed?.text_b64);
  assert.equal(Buffer.from(packed.text_b64,"base64").toString("utf8"),text);
  assert.equal(packed.message_id,message.message_id);
  assert.ok(p.requestWireSize({conversation:id,messages:[packed]})<=3*1024*1024);
});

test("allocation-free capture size accounting agrees with JSON UTF-8 encoding",()=>{
  let encodes=0;
  class CountingEncoder extends TextEncoder{
    encode(s){encodes++;return super.encode(s);}
  }
  const p=runtime({TextEncoder:CountingEncoder}).codexFreeCaptureProtocol;
  const samples=["ASCII logs", "ASCII\n", "\t\n\r\b\f",'"\\', "\u0001\u001f", "É界🚀\u2028\u2029",
    "\ud800", "\udc00", "\ud800A\udfff", "😀".repeat(65536), "\u0001".repeat(262144)];
  // Sparse special characters and the dense fallback boundary, including
  // a pair spanning the last sparse match and the first scalar position.
  samples.push("a".repeat(8192)+"\n"+"b".repeat(8192)+"🚀"+"\ud800",
    ("a".repeat(4095)+"\n").repeat(128)+"😀\ud800\u0000",
    "\n".repeat(127)+"😀"+"\udc00"+"界".repeat(4096),
    "\n".repeat(128)+"😀"+"z".repeat(4096),
    "a".repeat(4095)+"\n","a".repeat(4096)+"\n");
  // Deterministic varied UTF-16 input covers all code-unit classes,
  // including pairs and lone surrogates (the latter rejected by validText).
  let seed=42;
  for(let n=0;n<32;n++){
    let s="";
    for(let j=0;j<128;j++){
      seed=(Math.imul(seed,1664525)+1013904223)>>>0;
      s+=String.fromCharCode(seed>>>16);
    }
    samples.push(s);
  }
  for(const body of samples){
    const message={message_id:id+"-"+"a".repeat(64),role:"assistant",text:body};
    const request={conversation:id,messages:[message,{...message,role:"user"}]};
    assert.equal(p.messageWireSize(message),Buffer.byteLength(JSON.stringify(message)));
    assert.equal(p.requestWireSize(request),Buffer.byteLength(JSON.stringify(request)));
  }
  assert.equal(p.emptyRequestWireSize(id),Buffer.byteLength(JSON.stringify({conversation:id,messages:[]})));
  assert.equal(encodes,0);
});

test("escape-heavy visible text fits the same frame without losing Unicode or identity",async()=>{
  const p=runtime().codexFreeCaptureProtocol;
  const text="\ufeff🚀"+"\\\"\n".repeat(160000);
  const message={message_id:await p.revision(id,"assistant",text),role:"assistant",text};
  assert.ok(p.validText(text));
  assert.ok(p.requestWireSize({conversation:id,messages:[message]})>p.maxFrameBytes);
  const packed=p.fitMessage(id,message);
  assert.equal(packed.message_id,message.message_id);assert.equal(packed.role,message.role);
  assert.equal(Buffer.from(packed.text_b64,"base64").toString("utf8"),text);
  const wire={conversation:id,messages:[packed]};
  assert.equal(p.requestWireSize(wire),Buffer.byteLength(JSON.stringify(wire)));
  assert.ok(p.requestWireSize(wire)<=p.maxFrameBytes);assert.ok(p.validMessage(packed));
  for(const bad of ["/w==","AA==","YQ=","YR==","YQ==\n", "IA=="]){assert.equal(p.validMessage({...packed,text_b64:bad}),false,bad);}
  const ordinary={...message,text:"ordinary"};assert.equal(p.fitMessage(id,ordinary),ordinary);
});

test("packed-text codec keeps the exact legacy wire and uses native operations when available", async (t) => {
  let atobCalls = 0, btoaCalls = 0;
  const nativeContext = runtime({
    atob(value) { atobCalls++; return atob(value); },
    btoa(value) { btoaCalls++; return btoa(value); }
  });
  const native = nativeContext.codexFreeCaptureProtocol;
  const nativeDecode = vm.runInContext('typeof Uint8Array.fromBase64 === "function"', nativeContext);
  const nativeEncode = typeof Uint8Array.prototype.toBase64 === "function";
  class LegacyBytes extends Uint8Array {
    static fromBase64 = undefined;
    toBase64 = undefined;
  }
  class LegacyEncoder extends TextEncoder {
    encode(value) { return new LegacyBytes(super.encode(value)); }
  }
  const legacy = runtime({Uint8Array: LegacyBytes, TextEncoder: LegacyEncoder}).codexFreeCaptureProtocol;
  const text = "\ufeffescaped \\\"\n".concat("\\\"\n".repeat(150000), " Unicode 🎮");
  const message_id = await native.revision(id, "user", text);
  const original = {message_id, role: "user", text};
  const encoded = native.fitMessage(id, original);
  assert.equal(encoded.text_b64, legacy.fitMessage(id, original).text_b64);
  assert.equal(Buffer.from(encoded.text_b64, "base64").toString("utf8"), text);
  assert.equal(native.validMessage(encoded), true);
  t.diagnostic(`packed round trip used atob / btoa ${atobCalls} / ${btoaCalls} times`);
  assert.deepEqual([atobCalls, btoaCalls], [Number(!nativeDecode), Number(!nativeEncode)]);
  for (const body of [encoded.text_b64, "YQ==", "YWI=", "YWJj", "8J+OrQ==", "YR==", "YWJ=", "YQ=", "YQ=== ", "/w==",
    "AA==", "IA==", "YQ==\n", "YQ==YWJj", "====", "YW-J", ""]) {
    const frame = {...encoded, text_b64: body};
    assert.equal(native.validMessage(frame), legacy.validMessage(frame), body.slice(0, 64));
  }
  // Length stays divisible by four, so whitespace rejection must not
  // depend on the length guard. Exercise every byte outside the alphabet.
  for (let code = 0; code < 256; code++) {
    const ch = String.fromCharCode(code);
    if (/[A-Za-z0-9+/=]/.test(ch)) continue;
    for (const body of [`Y${ch}Jj`, `YWJj${ch.repeat(4)}`]) {
      const frame = {...encoded, text_b64: body};
      assert.equal(native.validMessage(frame), false, `native rejects ${code}`);
      assert.equal(legacy.validMessage(frame), false, `legacy rejects ${code}`);
    }
  }
  // Independently derive canonical endings using the platform encoder.
  // These fixtures decode to printable ASCII even with nonzero pad bits.
  for (const ch of "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/") {
    for (const body of [`Y${ch}==`, `YW${ch}=`]) {
      const expected = Buffer.from(body, "base64").toString("base64") === body;
      const frame = {...encoded, text_b64: body};
      assert.equal(legacy.validMessage(frame), expected, body);
      assert.equal(native.validMessage(frame), expected, body);
    }
  }
  for (const body of ["=WJj", "Y=Jj", "YW=j", "Y===", "====", "YQ==YWJj", "YWJj====", "YWJjY==="]) {
    assert.equal(legacy.validMessage({...encoded, text_b64: body}), false, body);
  }
});

test("worker rejects wrong origin, nested frame and oversized wire payloads", async () => {
  let receive;
  let legacyHelper=false;
  const sent = [];
  const chrome = {
    runtime: {
      id: "extension-id",
      onMessage: {addListener: (fn) => { receive = fn; }},
      sendNativeMessage: async (name, request) => {
        sent.push({name, request});
        if(request.type==="capture-capabilities")return legacyHelper?{ok:false,error:"Expected a status request with one conversation ID."}:{ok:true,packedText:true};
        return {ok: true};
      },
    },
    action: {onClicked: {addListener() {}}},
    tabs: {onUpdated: {addListener() {}}},
  };
  const context = runtime({chrome, importScripts() {}});
  vm.runInContext(source("service-worker.js"), context);
  const text = "rendered reply";
  const sender = {id: chrome.runtime.id, frameId: 0, url, tab: {id: 1, url}};
  const message_id = await context.codexFreeCaptureProtocol.revision(id, "assistant", text);
  const message = {message_id, role: "assistant", text};
  const frame = {type: "capture", conversation: id, messages: [message]};

  assert.equal(receive(frame, {...sender, frameId: 1}, () => {}), undefined);
  assert.equal(receive(frame, {...sender, url: "https://invalid.test/"}, () => {}), undefined);
  assert.equal(receive(frame, {...sender, tab: {id: 1, url: "https://chatgpt.com/"}}, () => {}), undefined);
  const escaped = "\t".repeat(256 * 1024);
  assert.equal(receive({...frame, messages: Array(2).fill({...message, text: escaped})}, sender, () => {}), undefined);
  assert.equal(sent.length, 0);
  const receipt = await new Promise((resolve) => assert.equal(receive(frame, sender, resolve), true));
  assert.equal(receipt, true);
  assert.equal(sent[0].name, "org.codexfreeplus.chatgpt_capture");
  assert.equal(sent[0].request.messages[0].text, text);
  // Chrome's Tab.url is permission-dependent; sender.url is the actual
  // sending frame URL. A missing optional field is not a mismatched URL.
  const noTabUrl = {...sender, tab:{id:1}};
  assert.equal(await new Promise(resolve=>{if(receive(frame,noTabUrl,resolve)!==true)resolve(false);}),true);
  assert.equal(receive(frame,{...noTabUrl,documentLifecycle:"cached"},()=>{}),undefined);
  assert.equal(sent.length,2);
  const packedText="x"+"\\\"\n".repeat(160000);
  const p=context.codexFreeCaptureProtocol;
  const packed=p.fitMessage(id,{message_id:await p.revision(id,"assistant",packedText),role:"assistant",text:packedText});
  legacyHelper=true;
  assert.equal(await new Promise(resolve=>assert.equal(receive({...frame,messages:[packed]},sender,resolve),true)),"encoding-unavailable");
  assert.equal(sent.at(-1).request.type,"capture-capabilities");
  legacyHelper=false;
  assert.equal(await new Promise(resolve=>assert.equal(receive({...frame,messages:[packed]},sender,resolve),true)),true);
  assert.equal(sent.at(-1).request.messages[0].text_b64,packed.text_b64);
});

test("worker sizes multi-message batches from each record's exact wire size", async (t) => {
  let receive, validated = 0;
  const sent = [];
  const text = "a界".repeat(90_000);
  const context = runtime({payloadUnits:text.length,bodyCharReads:0,importScripts(){},chrome:{
    runtime:{id:"extension-id",onMessage:{addListener:fn=>{receive=fn;}},sendNativeMessage:async (_,request)=>{
      sent.push(request);
      return {ok:true};
    }},
    action:{onClicked:{addListener(){}}},tabs:{onUpdated:{addListener(){}}}
  }});
  vm.runInContext(`{
    const charCodeAt = String.prototype.charCodeAt;
    String.prototype.charCodeAt = function(index) {
      if (this.length === payloadUnits) bodyCharReads++;
      return charCodeAt.call(this,index);
    };
  }`,context);
  const protocol = context.codexFreeCaptureProtocol;
  context.codexFreeCaptureProtocol = {...protocol,validMessage(message){
    validated++;
    return protocol.validMessage(message);
  }};
  vm.runInContext(source("service-worker.js"),context);
  const sender = {id:"extension-id",frameId:0,url,tab:{id:1,url}};
  const record = (suffix, body) => ({message_id:id+"-"+suffix.repeat(64),role:"user",text:body});
  const frame = messages => ({type:"capture",conversation:id,messages});
  const messages = [record("a",text),record("b",text)];
  const fixturesBytes = Buffer.byteLength(JSON.stringify({conversation:id,messages}));
  assert.ok(fixturesBytes>512*1024&&fixturesBytes<=protocol.maxFrameBytes);
  const submit = messages => new Promise(resolve=>assert.equal(receive(frame(messages),sender,resolve),true));
  assert.equal(await submit(messages),true);
  assert.deepEqual(sent[0].messages,messages);
  t.diagnostic(`${context.bodyCharReads} scalar reads to admit the ${fixturesBytes}-byte batch`);
  assert.ok(context.bodyCharReads<=2*text.length,"each record only needs its wire-size scan");

  validated = 0;
  assert.equal(receive(frame([...messages,record("c",text),record("d","unneeded tail")]),sender,()=>{}),undefined);
  assert.equal(validated,3,"reject an overflowing prefix before validating later records");
  assert.equal(receive(frame([record("a","a".repeat(512*1024+1)),record("b","small")]),sender,()=>{}),undefined);
  assert.equal(sent.length,1);

  const escaped = [record("a","\t".repeat(270_000)+"valid"),record("b","small")];
  assert.equal(await submit(escaped),true,"escaping alone does not make a record large");
  assert.deepEqual(sent[1].messages,escaped);
});

test("toolbar actions are confined to the selected tab and archive checks send only its identifier", async () => {
  let receive;
  let active = false;
  let saved = 0;
  let missing = true;
  const sent = [];
  const tab = {id: 1, url};
  let rescans=0;
  let injections=0;
  let stalledStatus=false,stalledRescan=false,stalledNative=false;
  let stalledAction=null;
  let badInventory=false;
  const popup = "chrome-extension://extension-id/popup.html";
  const chrome = {
    runtime: {
      id: "extension-id",
      getURL: (name) => `chrome-extension://extension-id/${name}`,
      onMessage: {addListener: (fn) => { receive = fn; }},
      sendNativeMessage: async (name, request) => {
        sent.push({name, request});
        if(stalledNative)return new Promise(()=>{});
        if (missing) throw new Error("Specified native messaging host not found.");
        if(request.type==="status-batch")return {ok:true,rows:request.conversations.map((conversation,i)=>({conversation,savedMessages:i?0:14,retired:false,body:"not forwarded"}))};
        return {ok: true, savedMessages: saved, retired: false, ignored: "not forwarded"};
      },
    },
    permissions: {contains: async () => false},
    storage: {local: {get: async () => ({})}},
    scripting: {executeScript: async () => { injections++; }},
    tabs: {
      onUpdated: {addListener() {}},
      get: async () => tab, query: async () => [tab],
      sendMessage: async (_, message) => {
        if(message.type===stalledAction)return new Promise(()=>{});
        if(message.type==="captureState"&&stalledStatus)return new Promise(()=>{});
        if(message.type==="rescanCapture"&&stalledRescan)return new Promise(()=>{});
        if(message.type==="visibleHistoryInventory")return active?{ids:badInventory?["../bad"]:[id,"01234567-89ab-cdef-0123-456789abcdef"],limited:false}:null;
        if (message.type === "rescanCapture") { rescans++; return active; }
        if (message.type === "startCapture") {
          if (!injections) throw new Error("No collector in this tab");
          assert.equal(message.preferences.profile, "balanced");
          active = true;
        }
        if (message.type === "pauseCapture") active = false;
        return message.type === "captureState" ? {active, state: active ? "watching" : "off"} : true;
      }
    }
  };
  const context = runtime({chrome, importScripts() {},setTimeout:(fn,ms)=>setTimeout(fn,Math.min(ms,20)),clearTimeout});
  vm.runInContext(source("service-worker.js"), context);
  const trusted = {id: chrome.runtime.id, url: popup};
  const call = (type, tabId = 1) => new Promise((resolve) =>
    assert.equal(receive({type, tabId}, trusted, resolve), true));

  assert.equal(receive({type: "capture-popup-toggle", tabId: 1},
    {id: chrome.runtime.id, url, frameId: 0, tab}, () => assert.fail()), undefined);
  assert.equal(typeof (await call("capture-popup-toggle", 2)).error, "string");
  assert.equal((await call("capture-popup-state")).state, "off");
  stalledStatus=true;
  const stalled=await Promise.race([call("capture-popup-toggle"),new Promise(resolve=>setTimeout(()=>resolve(null),150))]);
  assert.match(stalled?.error??"",/unknown/i);
  assert.equal(injections,0,"a status timeout must not start capture");
  stalledStatus=false;
  assert.equal((await call("capture-popup-toggle")).active, true);
  assert.equal((await call("capture-popup-toggle")).active, false);
  assert.equal((await call("capture-popup-toggle")).active, true);
  assert.equal((await call("capture-popup-toggle")).active, false);
  assert.equal(injections, 1, "a previously loaded collector must not be reinjected");
  assert.equal(sent.length, 0);

  assert.equal((await call("capture-popup-check")).archive, "missing_helper");
  missing = false;
  stalledNative=true;
  const nativeTimeout=await Promise.race([call("capture-popup-check"),new Promise(resolve=>setTimeout(()=>resolve(null),150))]);
  assert.equal(nativeTimeout?.archive,"unavailable");
  stalledNative=false;
  assert.equal((await call("capture-popup-check")).savedMessages,0);
  assert.equal(rescans,1);
  assert.equal(active,false,"archive check cannot enable capture");
  stalledRescan=true;
  const uncertain=await Promise.race([call("capture-popup-check"),new Promise(resolve=>setTimeout(()=>resolve(null),150))]);
  assert.equal(uncertain?.archive,"ready");assert.equal(uncertain?.rescanUnacknowledged,true);
  stalledRescan=false;
  saved = 14;
  const result = await call("capture-popup-check");
  assert.deepEqual({...result}, {archive: "ready", savedMessages: 14, retired: false});
  assert.deepEqual({...sent.at(-1).request}, {type: "status", conversation: id});
  const inspect=()=>new Promise(resolve=>assert.equal(receive({type:"capture-popup-inventory",tabId:1,conversation:id},trusted,resolve),true));
  assert.ok((await inspect()).error);
  assert.equal((await call("capture-popup-toggle")).active,true);
  const inventory=await inspect();assert.deepEqual({...inventory},{ok:true,discovered:2,limited:false,committed:1,empty:1,retired:0});
  const quick=async promise=>Promise.race([promise,new Promise(resolve=>setTimeout(()=>resolve(null),150))]);
  for(const [action,type] of [["capture-popup-rescan","recheckCapture"],["capture-popup-toggle","pauseCapture"]]){
    stalledAction=type;
    assert.match((await quick(call(action)))?.error??"",/unacknowledged|unknown/i);
    assert.equal(active,true,"timeout must not be reported as stopped");
  }
  const history=action=>new Promise(resolve=>assert.equal(receive({type:"capture-popup-history",tabId:1,conversation:id,action},trusted,resolve),true));
  for(const [action,type] of [["start","captureState"],["start","startCaptureHistory"],["stop","stopCaptureHistory"]]){
    stalledAction=type;
    assert.match((await quick(history(action)))?.error??"",/unacknowledged|unknown/i);
  }
  stalledAction=null;
  assert.equal((await call("capture-popup-state")).active,true);
  assert.equal(sent.at(-1).request.type,"status-batch");assert.equal(sent.at(-1).request.conversations.length,2);
  const sentCount=sent.length;badInventory=true;assert.ok((await inspect()).error);assert.equal(sent.length,sentCount);badInventory=false;
  missing=true;assert.equal((await inspect()).archiveUnavailable,true);
  assert.equal(receive({type:"capture-popup-inventory",tabId:1,conversation:id},{id:chrome.runtime.id,url,frameId:0,tab},()=>assert.fail()),undefined);
});

test("individual extraction skips streaming assistants and rejects oversized source before innerText", () => {
  const protocol = runtime({NodeFilter: {SHOW_TEXT: 4}}).codexFreeCaptureProtocol;
  let reads = 0;
  const visible = {matches: () => true, closest: () => null, checkVisibility: () => true};
  const element = (role, length = 9) => ({...visible, dataset: {messageAuthorRole: role, messageId: id},
    querySelector: () => null,
    querySelectorAll: () => [],
    ownerDocument: {createTreeWalker() {
      const children = [{length}];
      return {nextNode: () => children.pop() ?? null};
    }},
    get innerText() { reads++; return `message ${reads}`; }});
  assert.equal(protocol.visibleMessage(element("assistant"), true), null);
  assert.equal(protocol.visibleMessage(element("user", 2 * 1024 * 1024 + 1)).limited, true);
  assert.equal(reads, 0, "large source text must be rejected before extraction");
  assert.equal(protocol.visibleMessage(element("user"), true).text, "message 1");
  assert.equal(reads, 1);
  const large="a".repeat(300*1024);
  const big=element("user",large.length);
  Object.defineProperty(big,"innerText",{value:large});
  assert.equal(protocol.visibleMessage(big).text,large);
  assert.ok(protocol.validText(large));
});

test("simple rendered prose preflights without text walkers and preserves exact extraction", (t) => {
  const protocol = runtime({NodeFilter:{SHOW_TEXT:4}}).codexFreeCaptureProtocol;
  let walkers = 0, renderedReads = 0;
  const leaf = length => ({nodeType:3,length,nextSibling:null,
    get data(){assert.fail("raw text must never replace rendered extraction");}});
  const wrapper = child => ({nodeType:1,firstChild:child,nextSibling:null});
  const row = (text,sourceLength,depth=0,mixed=false) => {
    const firstLeaf = leaf(sourceLength);
    const leaves = [firstLeaf];
    if (mixed) {
      const secondLeaf = leaf(1);
      leaves.push(secondLeaf);
      firstLeaf.nextSibling = secondLeaf;
    }
    let firstChild = firstLeaf;
    for(let i=0;i<depth;i++)firstChild = wrapper(firstChild);
    return {firstChild,matches:()=>true,closest:()=>null,checkVisibility:()=>true,
      dataset:{messageAuthorRole:"user",messageId:id},querySelectorAll:()=>[],querySelector:()=>null,
      ownerDocument:{createTreeWalker(_scope,filter){
        assert.equal(filter,4);walkers++;
        let index=0;return {nextNode:()=>leaves[index++]??null};
      }},
      get innerText(){renderedReads++;return text;}
    };
  };
  const text="Rendered\nmessage 🎮";
  const cases=[row(text,text.length),row(text,text.length,2),row(text,text.length,0,true),row(text,text.length,4)];
  for(let rowId=0;rowId<128;rowId++){
    for(const element of cases)assert.equal(protocol.visibleMessage(element).text,text);
  }
  t.diagnostic(`512 rendered reads, ${walkers} text-walker allocations`);
  assert.equal(walkers,256,"only branched or deeper prose needs a walker");
  assert.equal(renderedReads,512);
  const tooLarge=row(text,2*1024*1024+1,2);
  assert.equal(protocol.visibleMessage(tooLarge).limited,true);
  assert.equal(renderedReads,512,"oversized source must fail before innerText");
  assert.equal(walkers,256);
});

test("visible wrapper fallback checks visibility once per synchronous extraction or anchor", () => {
  const protocol=runtime({NodeFilter:{SHOW_TEXT:4}}).codexFreeCaptureProtocol;
  let checks=0,reads=0;
  const wrapper={matches:()=>true,closest:()=>null,checkVisibility(){checks++;return true;},
    dataset:{messageAuthorRole:"user",messageId:id},querySelectorAll:()=>[],querySelector:()=>null,
    firstChild:{nodeType:3,length:7,nextSibling:null},get innerText(){reads++;return "visible";}};
  assert.equal(protocol.hasVisibleMessageAnchor(wrapper),true);
  assert.equal(checks,1);
  assert.equal(reads,0);
  assert.equal(protocol.visibleMessage(wrapper).text,"visible");
  assert.equal(checks,2);
  assert.equal(reads,1);
  wrapper.closest=()=>({});
  assert.equal(protocol.hasVisibleMessageAnchor(wrapper),false);
  assert.equal(protocol.visibleMessage(wrapper),null);
  assert.equal(checks,2);
  assert.equal(reads,1);
});

test("anchor checks skip hidden prose and stop before reading later sections", () => {
  const protocol=runtime({NodeFilter:{SHOW_TEXT:4}}).codexFreeCaptureProtocol;
  const checked=[];
  const wrapper={matches:()=>true,closest:()=>null,checkVisibility:()=>true,
    dataset:{messageAuthorRole:"user",messageId:id},querySelector:()=>null};
  const section=(name,visible)=>({closest:s=>s===protocol.messageSelector?wrapper:null,
    checkVisibility(){checked.push(name);return visible;},
    get innerText(){assert.fail("anchor inspection must never read prose");}});
  wrapper.querySelectorAll=()=>[section("hidden",false),section("first",true),section("later",true)];
  assert.equal(protocol.hasVisibleMessageAnchor(wrapper),true);
  assert.deepEqual(checked,["hidden","first"]);
});

test("boxless message wrappers expose only visibly rendered prose", () => {
  const visibleStyle={display:"block",visibility:"visible",opacity:"1",contentVisibility:"visible"};
  const protocol=runtime({NodeFilter:{SHOW_TEXT:4},getComputedStyle:node=>node.style??visibleStyle}).codexFreeCaptureProtocol;
  const wrapper={matches:()=>true,closest:()=>null,checkVisibility:()=>false,
    style:{...visibleStyle,display:"contents"},dataset:{messageAuthorRole:"user",messageId:id}};
  const prose={closest:()=>null,checkVisibility:()=>true,innerText:"Visible fixture",
    ownerDocument:{createTreeWalker:()=>{let done=false;return {nextNode:()=>done?null:(done=true,{length:15})};}}};
  wrapper.querySelector=()=>prose;
  wrapper.querySelectorAll=()=>[prose];
  prose.closest=selector=>selector===protocol.messageSelector?wrapper:null;
  assert.equal(protocol.visibleMessage(wrapper).text,"Visible fixture");
  wrapper.parentElement={style:{...visibleStyle,display:"none"}};
  assert.equal(protocol.visibleMessage(wrapper),null);
  wrapper.parentElement=null;
  wrapper.querySelector=()=>null;
  wrapper.querySelectorAll=()=>[];
  assert.equal(protocol.visibleMessage(wrapper).limited,true);
  wrapper.querySelector=()=>prose;
  wrapper.querySelectorAll=()=>[prose];
  wrapper.closest=()=>({});
  assert.equal(protocol.visibleMessage(wrapper),null);
});

test("legacy multipart prompts preserve visible owned sections without foreign or nested prose",()=>{
  const protocol=runtime({NodeFilter:{SHOW_TEXT:4}}).codexFreeCaptureProtocol;
  const wrapper={matches:s=>s==="[data-message-author-role]",dataset:{messageAuthorRole:"user",messageId:id},
    closest:()=>null,checkVisibility:()=>true};
  const prose=(text,visible=true,owner=wrapper,parent=null)=>({
    closest:s=>s===protocol.messageSelector?owner:null,checkVisibility:()=>visible,
    parentElement:parent,innerText:text,ownerDocument:{createTreeWalker(){let done=false;return {nextNode:()=>done?null:(done=true,{length:text.length})};}}});
  const hidden=prose("hidden copy",false), first=prose("first section"), second=prose("second section");
  const nested=prose("nested duplicate",true,wrapper,{closest:()=>first});
  const foreign=prose("different message",true,{});
  wrapper.querySelector=()=>hidden;
  wrapper.querySelectorAll=()=>[hidden,first,nested,foreign,second];
  assert.equal(protocol.visibleMessage(wrapper).text,"first section\n\nsecond section");
  for (const [copy, expected] of [[first,"first section"],[hidden,null],[nested,null],[foreign,null]]) {
    wrapper.querySelectorAll=()=>[copy];
    const captured=protocol.visibleMessage(wrapper);
    assert.equal(captured?.text??null,expected);
    assert.equal(protocol.hasVisibleMessageAnchor(wrapper),expected!==null);
    if(expected===null)assert.equal(captured.limited,true);
  }
  wrapper.querySelectorAll=()=>[];
  wrapper.querySelector=s=>s===protocol.messageSelector?foreign:null;
  assert.equal(protocol.visibleMessage(wrapper).limited,true,"whole-wrapper fallback must not include another message");
});

test("new signed-in timeline captures user and assistant units with real source IDs", async () => {
  const protocol=runtime({NodeFilter:{SHOW_TEXT:4}}).codexFreeCaptureProtocol;
  const assistantId="aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
  const prose=text=>({closest:()=>null,checkVisibility:()=>true,innerText:text,
    ownerDocument:{createTreeWalker(){let done=false;return {nextNode:()=>done?null:(done=true,{length:text.length})};}}});
  function unit(role,raw,content){
    const bubble={querySelector:()=>null,querySelectorAll:()=>content?[content]:[],closest:()=>null};
    return {dataset:{},getAttribute(name){return {
      "data-chatgpt-search-unit-key":"fallback-turn-7:0:"+role,
      "data-chatgpt-search-message-ids":raw}[name]??null;},
      matches:selector=>selector.startsWith("[data-chatgpt-search-unit-key]"),
      closest:()=>null,checkVisibility:()=>true,
      get innerText(){throw Error("whole unit must not be read");},
      querySelector:selector=>role==="user"&&selector==="[data-user-message-bubble]"?bubble:
        role==="assistant"&&selector==="[data-response-body]"?content:null,
      querySelectorAll:selector=>role==="user"&&selector==="[data-user-message-bubble]"?[bubble]:
        role==="assistant"&&selector==="[data-response-body]"&&content?[content]:[]};
  }
  const user=unit("user",id,prose("prompt"));
  const answer=unit("assistant",assistantId+" "+assistantId,prose("answer"));
  assert.equal(protocol.visibleMessage(user).text,"prompt");
  const multiUser=unit("user",id,null);
  const promptFirst=prose("first prompt section"),promptSecond=prose("second prompt section");
  const hiddenPrompt={...prose("hidden prompt section"),checkVisibility:()=>false};
  const otherUser=unit("user",assistantId,prose("other prompt"));
  const foreignPrompt={...prose("foreign prompt"),closest:selector=>selector===protocol.messageSelector?otherUser:null};
  const bubble={querySelector:()=>hiddenPrompt,querySelectorAll:()=>[hiddenPrompt,promptFirst,promptSecond,foreignPrompt],closest:()=>null};
  multiUser.querySelector=()=>bubble;
  multiUser.querySelectorAll=selector=>selector==="[data-user-message-bubble]"?[bubble]:[];
  assert.equal(protocol.visibleMessage(multiUser).text,"first prompt section\n\nsecond prompt section");
  const captured=protocol.visibleMessage(answer);
  assert.equal(captured.role,"assistant");
  assert.equal(captured.id,assistantId);
  assert.equal(captured.text,"answer");
  assert.equal(protocol.visibleMessage(answer,true),null);
  const multipart=unit("assistant",assistantId,prose("first body"));
  const first=prose("first body"), second=prose("second body");
  const hiddenBody={...prose("hidden body"),checkVisibility:()=>false};
  const nestedBody={...prose("nested body"),parentElement:{closest:()=>first}};
  const foreignUnit=unit("assistant",id,prose("foreign body"));
  const foreignBody={...prose("foreign body"),closest:selector=>selector===protocol.messageSelector?foreignUnit:null};
  multipart.querySelector=selector=>selector==="[data-response-body]"?first:null;
  multipart.querySelectorAll=selector=>selector==="[data-response-body]"?[first,hiddenBody,nestedBody,foreignBody,second]:[];
  assert.equal(protocol.visibleMessage(multipart).text,"first body\n\nsecond body");
  // An unrendered response-body placeholder can coexist with the
  // older visible markdown layout during a host layout transition.
  const fallback=unit("assistant",assistantId,null);
  fallback.querySelectorAll=selector=>selector==="[data-response-body]"?[hiddenBody]:
    selector==='[data-markdown-text-style="assistant-message"],.markdown'?[second]:[];
  assert.equal(protocol.visibleMessage(fallback).text,"second body");
  const nested=unit("assistant",assistantId,prose("answer"));
  nested.parentElement={closest:()=>answer};
  assert.equal(protocol.visibleMessage(nested),null,"nested duplicate unit must not create a second revision");
  const nestedOnly={...prose("nested wrapper owns the answer"),closest:selector=>selector===protocol.messageSelector?nested:null};
  answer.querySelectorAll=selector=>selector==="[data-response-body]"?[nestedOnly]:[];
  assert.equal(protocol.visibleMessage(answer).text,"nested wrapper owns the answer","duplicate wrapper content must not disappear");
  const alternate=unit("assistant",assistantId,prose("answer"));
  alternate.getAttribute=name=>({"data-content-search-unit-key":"fallback-turn-2:1:assistant","data-chatgpt-search-message-ids":assistantId}[name]??null);
  assert.equal(protocol.visibleMessage(alternate).id,assistantId);
  assert.equal(protocol.visibleMessage(unit("assistant",id+" "+assistantId,prose("ambiguous"))).limited,true);
  assert.equal(protocol.visibleMessage(unit("user","fallback-turn-7",prose("unknown"))).limited,true);
  assert.equal(protocol.visibleMessage(unit("assistant",assistantId,null)).limited,true);
  const hidden=unit("user",id,prose("hidden"));hidden.closest=()=>({});
  assert.equal(protocol.visibleMessage(hidden),null);
  const shared={matches:()=>false};
  assert.equal(protocol.visibleMessage(shared),null);
  const rev=await protocol.revision(captured.id,captured.role,captured.text);
  assert.ok(protocol.validMessage({message_id:rev,role:captured.role,text:captured.text}));
});

test("alternate transcript list requires explicit role, ID and scoped prose", () => {
  const protocol=runtime({NodeFilter:{SHOW_TEXT:4}}).codexFreeCaptureProtocol;
  const body={closest:()=>null,checkVisibility:()=>true,innerText:"answer from list",
    ownerDocument:{createTreeWalker(){let done=false;return {nextNode:()=>done?null:(done=true,{length:16})};}}};
  const item={id,matches:selector=>selector==="li[data-message-role][id]",
    getAttribute:name=>name==="data-message-role"?"assistant":null,
    closest:selector=>selector==="ol[data-conversation-transcript]"?{}:null,
    checkVisibility:()=>true,querySelectorAll:selector=>selector==="[data-assistant-markdown]"?[body]:[]};
  assert.equal(protocol.visibleMessage(item).text,"answer from list");
  item.closest=()=>null;
  assert.equal(protocol.visibleMessage(item),null);
});

test("timeline IDs recognize the same normalized UUID through bounded duplicate formats", () => {
  const protocol = runtime().codexFreeCaptureProtocol;
  const markerId = raw => protocol.messageMarker({
    matches: selector => selector.includes("data-chatgpt-search-unit-key"),
    getAttribute: name => name === "data-chatgpt-search-unit-key" ? "turn:assistant" : raw
  }).id;
  for (const raw of [id, ` \t${id.toUpperCase()} `, id + " ".repeat(37),
    `${id} ${id}`, `\n${id.toUpperCase()}\u00a0${id}\t`, `${id}\r\n${id}`,
    Array(32).fill(id).join(" ")]) assert.equal(markerId(raw), id);
  for (const raw of [null, "", id+id+"!", `${id} 01234567-89ab-cdef-0123-456789abcdef`,
    Array(33).fill(id).join(" "), id+" ".repeat(2013)]) assert.equal(markerId(raw), null);
});

test("collector finds real protocol candidates under a role-main fallback and reports delivery", async () => {
  const style={display:"block",visibility:"visible",opacity:"1",contentVisibility:"visible"};
  let receive, now=0;
  const timers=[],captures=[];
  const wrapper={matches:selector=>selector==="[data-message-author-role]",closest:()=>null,checkVisibility:()=>false,
    style:{...style,display:"contents"},dataset:{messageAuthorRole:"user",messageId:id}};
  const prose={closest:()=>null,checkVisibility:()=>true,innerText:"Synthetic visible test",
    ownerDocument:{createTreeWalker:()=>{let done=false;return {nextNode:()=>done?null:(done=true,{length:22})};}}};
  wrapper.querySelector=()=>prose;
  wrapper.querySelectorAll=()=>[prose];
  prose.closest=selector=>selector===context.codexFreeCaptureProtocol.messageSelector?wrapper:null;
  const root={contains:node=>node===root||node===wrapper};
  const context=runtime({
    location:{href:url},getComputedStyle:node=>node.style??style,
    performance:{now:()=>now},
    crypto:{subtle:{digest:async(_,bytes)=>createHash("sha256").update(bytes).digest()}},
    NodeFilter:{SHOW_ELEMENT:1,SHOW_TEXT:4},
    MutationObserver:class{observe(){}disconnect(){}},
    setInterval:()=>1,clearInterval(){},clearTimeout(){},
    setTimeout(fn,delay){timers.push({fn,delay});return 1;},
    document:{body:{},querySelector:selector=>selector==='[role="main"]'?root:null,
      createTreeWalker(node){assert.equal(node,root);let done=false;return {currentNode:root,nextNode(){if(done)return null;done=true;return this.currentNode=wrapper;}};}},
    chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},
      sendMessage:async payload=>{if(payload.type==="capture")captures.push(payload);return true;}}}
  });
  vm.runInContext(source("collector.js"),context);
  const sender={id:"extension-id"};
  receive({type:"startCapture",conversation:id},sender,ack=>assert.equal(ack,true));
  for(let i=0;timers.length&&i<8;i++){
    const timer=timers.shift();
    now+=timer.delay;
    timer.fn();
    await new Promise(resolve=>setImmediate(resolve));
  }
  assert.equal(captures.length,1);
  assert.equal(captures[0].messages[0].text,"Synthetic visible test");
  assert.ok(context.codexFreeCaptureProtocol.validMessage(captures[0].messages[0]));
  receive({type:"captureState",conversation:id},sender,result=>{
    assert.equal(result.diagnostics.candidates,1);
    assert.equal(result.diagnostics.submitted,1);
    assert.equal(result.diagnostics.committed,1);
  });
});

test("collector prunes explicitly masked subtrees and observes rows when unmasked", async (t) => {
  let receive, mutate, now = 0, visits = 0;
  const timers = [], captures = [], reports = [];
  const validSender = {id:"extension-id"};
  const visible = {id, role:"user", text:"Current visible conversation text"};
  const branches = ["[hidden]", '[aria-hidden="true"]', "[inert]"].map((mask, index) => ({
    mask,
    children:Array.from({length:2048}, (_, i) => i === 2047 ? {
      id:`20000000-0000-4000-a000-${String(index).padStart(12,"0")}`,
      role:"user", text:`Parked conversation text ${index}`
    } : {})
  }));
  const root = {children:[{children:branches}, visible]};
  function mapTree(node, parentElement) {
    Object.assign(node, {
      parentElement, nodeType:1,
      matches(selector) {return selector.split(",").some(term =>
        term === this.mask || (term === "[data-message-author-role]" && !!this.role));},
      closest(selector) {
        for (let item=this; item; item=item.parentElement) if(item.matches(selector)) return item;
        return null;
      },
      contains(target) {
        for (let item=target; item; item=item.parentElement) if(item===this) return true;
        return false;
      }
    });
    for (const child of node.children ?? []) mapTree(child, node);
  }
  mapTree(root);
  const context = runtime({
    location:{href:url}, performance:{now:()=>now}, NodeFilter:{SHOW_ELEMENT:1},
    crypto:{subtle:{digest:async (_, data)=>createHash("sha256").update(data).digest()}},
    MutationObserver:class {constructor(callback){mutate=callback;} observe(){} disconnect(){}},
    setInterval:()=>1, clearInterval(){},
    setTimeout(fn,delay){const timer={fn,delay};timers.push(timer);return timer;},
    clearTimeout(timer){if(timer)timer.cancelled=true;},
    document:{
      body:{}, visibilityState:"visible", querySelector:selector=>selector==="main"?root:null,
      createTreeWalker(scope){
        return {
          root:scope, currentNode:scope,
          nextNode(){
            const node=this.currentNode.children?.[0];
            if (node) {visits++;return this.currentNode=node;}
            while (this.currentNode!==scope) {
              const sibling=this.nextSibling();
              if (sibling) return sibling;
              this.parentNode();
            }
            return null;
          },
          nextSibling(){
            if (this.currentNode===scope) return null;
            const siblings=this.currentNode.parentElement.children;
            const node=siblings[siblings.indexOf(this.currentNode)+1];
            if (node) {visits++;return this.currentNode=node;}
            return null;
          },
          parentNode(){return this.currentNode===scope?null:(this.currentNode=this.currentNode.parentElement);}
        };
      }
    },
    chrome:{runtime:{id:validSender.id,onMessage:{addListener:fn=>receive=fn},sendMessage:async event=>{
      if (event.type==="capture") captures.push(...event.messages);
      if (event.type==="captureCoverage") reports.push(event.gap);
      return true;
    }}}
  });
  const protocol=context.codexFreeCaptureProtocol;
  context.codexFreeCaptureProtocol={...protocol,
    messageMarker:()=>null,
    visibleMessage:node=>node.role&&!protocol.hasVisibilityMask(node)?{...node,element:node}:null
  };
  vm.runInContext(source("collector.js"),context);
  async function drain(){
    for (let i=0;timers.length&&i<100;i++) {
      const timer=timers.shift();
      if (timer.cancelled) continue;
      now+=timer.delay;
      timer.fn();
      await new Promise(resolve=>setImmediate(resolve));
    }
    assert.equal(timers.length,0);
  }
  receive({type:"startRemembered",conversation:id},validSender,ack=>assert.equal(ack,true));
  await drain();
  assert.deepEqual(captures.map(message=>message.text),[visible.text]);
  assert.deepEqual(reports,[false]);
  t.diagnostic(`initial sweep visited ${visits} nodes across ${branches.length*2048} masked descendants`);
  assert.equal(visits,5,"the full sweep must skip parked descendants and reach the following visible sibling");

  delete branches[1].mask;
  mutate([{type:"attributes",attributeName:"aria-hidden",target:branches[1]}]);
  await drain();
  assert.deepEqual(captures.map(message=>message.text),[visible.text,"Parked conversation text 1"]);
  assert.deepEqual(reports,[false],"unmasking is a normal additional observation");
});

for (const {mask,alternate} of [{mask:"[hidden]",alternate:true},
  {mask:'[aria-hidden="true"]',alternate:false},{mask:"[inert]",alternate:true}]) {
  test(`collector recovers from a masked first transcript root (${mask})`, async (t) => {
    const timeline='[data-app-action-timeline-scroll][role="region"]';
    const hiddenAncestor={};
    const rootWalks=[],timers=[],captures=[];
    let receive,now=0,reads=0;
    const text="Rendered fixture behind a masked transcript root";
    const row=(masked)=>({
      matches:selector=>selector==="[data-message-author-role]",
      closest:selector=>masked&&selector.includes(mask)?hiddenAncestor:null,
      checkVisibility:()=>!masked,dataset:{messageAuthorRole:"user",messageId:id},
      querySelectorAll:()=>[],querySelector:()=>null,
      get innerText(){assert.equal(masked,false,"masked copies must never supply text");reads++;return text;},
      ownerDocument:{createTreeWalker(){let done=false;return {nextNode:()=>done?null:(done=true,{length:text.length})};}}
    });
    const hidden=row(true),visible=row(false);
    const maskedRoot={contains:node=>node===maskedRoot||node===hidden,
      closest:selector=>selector.includes(mask)?hiddenAncestor:null};
    const activeRoot={contains:node=>node===activeRoot||node===visible,closest:()=>null};
    const context=runtime({location:{href:url},performance:{now:()=>now},NodeFilter:{SHOW_ELEMENT:1,SHOW_TEXT:4},
      getComputedStyle:()=>({display:"block",visibility:"visible",opacity:"1",contentVisibility:"visible"}),
      crypto:{subtle:{digest:async(_,bytes)=>createHash("sha256").update(bytes).digest()}},
      MutationObserver:class{observe(){}disconnect(){}},
      setInterval:()=>1,clearInterval(){},clearTimeout(){},
      setTimeout(fn,delay){timers.push({fn,delay});return timers.length;},
      document:{body:{},querySelector(selector){
        if(selector===timeline)return maskedRoot;
        if(selector.startsWith(`${timeline}:not(`)&&selector.includes(mask)&&selector.includes(") *"))return alternate?activeRoot:null;
        return selector==="main"&&!alternate?activeRoot:null;
      },createTreeWalker(scope){
        rootWalks.push(scope);
        let done=false;
        return {currentNode:scope,nextNode(){if(done)return null;done=true;return this.currentNode=scope===activeRoot?visible:hidden;}};
      }},
      chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},
        sendMessage:async event=>{if(event.type==="capture")captures.push(...event.messages);return true;}}}
    });
    vm.runInContext(source("collector.js"),context);
    receive({type:"startRemembered",conversation:id},{id:"extension-id"},ack=>assert.equal(ack,true));
    for(let i=0;timers.length&&i<12;i++){
      const timer=timers.shift();now+=timer.delay;timer.fn();
      await new Promise(resolve=>setImmediate(resolve));
    }
    t.diagnostic(`archived revisions ${captures.length}, transcript walks ${rootWalks.length}, rendered reads ${reads}`);
    assert.deepEqual(captures.map(message=>message.text),[text]);
    assert.deepEqual(rootWalks,[activeRoot],"the masked transcript must not consume a sweep");
    assert.equal(reads,2);
  });
}

test("remembered capture resumes only approved routes, revokes, and bounds import concurrency", async () => {
  let receive, update, menu, revoked, finish;
  let granted = false;
  const state = {}, sent = [], injections = [], imports = [];
  const tab = {id: 1, url};
  const otherUrl = "https://chatgpt.com/c/01234567-89ab-cdef-0123-456789abcdef";
  const chrome = {
    runtime: {id: "extension-id", onMessage: {addListener: (fn) => {receive=fn;}},
      sendNativeMessage: (name, request) => { imports.push(request); return new Promise(resolve => {finish=resolve;}); }},
    contextMenus: {onClicked: {addListener: fn => {menu=fn;}}},
    storage: {local: {get: async key => storedKeys(state,key), set: async value => Object.assign(state,value), remove: async key => {delete state[key];},setAccessLevel:async value=>assert.equal(value.accessLevel,"TRUSTED_CONTEXTS")}},
    permissions: {contains: async () => granted, request: async () => granted, onRemoved: {addListener: fn => {revoked=fn;}}},
    scripting: {executeScript: async request => {injections.push(request);}},
    action: {onClicked: {addListener(){}}, setBadgeText:async()=>{},setBadgeBackgroundColor:async()=>{},setTitle:async()=>{}},
    tabs: {onUpdated: {addListener: fn=>{update=fn;}}, query:async()=>[tab,{id:2,url:otherUrl}], sendMessage:async(id,msg)=>{sent.push({id,msg});return msg.type!=="startRemembered"||injections.some(x=>x.target.tabId===id);}}
  };
  const context=runtime({chrome,importScripts(){}});
  vm.runInContext(source("service-worker.js"),context);
  const flush=()=>new Promise(resolve=>setTimeout(resolve,5));
  await menu({menuItemId:"remember-capture"},tab);
  assert.equal(injections.length,0);
  granted=true;
  await menu({menuItemId:"remember-capture"},tab);
  assert.deepEqual([...state.rememberedConversations],[id]);
  assert.equal(sent.at(-1).msg.type,"startRemembered");
  update(2,{status:"complete"},{id:2,url:otherUrl});
  await flush();
  assert.equal(injections.length,1);
  update(1,{status:"complete"},tab);
  await flush();
  assert.equal(injections.length,1,"already installed collector must not be reinjected");
  const text="approved rendered reply";
  const message_id=await context.codexFreeCaptureProtocol.revision(id,"assistant",text);
  const payload={type:"capture",conversation:id,remembered:true,messages:[{message_id,role:"assistant",text}]};
  const sender={id:chrome.runtime.id,frameId:0,url,tab};
  const receipt=new Promise(resolve=>assert.equal(receive(payload,sender,resolve),true));
  await flush();
  assert.equal(imports.length,1);
  assert.equal(await new Promise(resolve=>receive(payload,sender,resolve)),false);
  finish({ok:true});assert.equal(await receipt,true);
  await menu({menuItemId:"forget-capture"},tab);
  assert.equal(state.rememberedConversations.length,0);
  assert.equal(await new Promise(resolve=>receive(payload,sender,resolve)),false);
  assert.equal(imports.length,1);
  await menu({menuItemId:"remember-capture"},tab);
  granted=false;revoked();await flush();
  assert.equal(state.rememberedConversations,undefined);
  assert.ok(sent.some(x=>x.msg.type==="revokeRemembered"));
});

test("opened-chat capture is explicitly opted in, respects exclusions and stops globally", async () => {
  const other="01234567-89ab-cdef-0123-456789abcdef";
  const first={id:1,url},second={id:2,url:`https://chatgpt.com/c/${other}`};
  const state={},injected=[],sent=[],imports=[],alarms=new Set();
  let granted=false,menu,update,activated,receive,revoked,installed;
  let holdInjection=false, finishInjection, injectionAttempts=0;
  const chrome={
    runtime:{id:"extension-id",getURL:name=>"chrome-extension://extension-id/"+name,
      onMessage:{addListener:fn=>receive=fn},onInstalled:{addListener:fn=>installed=fn},
      sendNativeMessage:async(name,request)=>{imports.push(request);return {ok:false};}},
    contextMenus:{onClicked:{addListener:fn=>menu=fn},create(){}},
    storage:{local:{get:async key=>storedKeys(state,key),set:async data=>Object.assign(state,data),
      remove:async key=>{delete state[key];},setAccessLevel:async value=>assert.equal(value.accessLevel,"TRUSTED_CONTEXTS"),
      getKeys:async()=>Object.keys(state),getBytesInUse:async keys=>JSON.stringify(storedKeys(state,keys)).length}},
    permissions:{contains:async()=>granted,request:async()=>granted,onRemoved:{addListener:fn=>revoked=fn}},
    alarms:{get:async name=>alarms.has(name)?{name}:undefined,create:async name=>alarms.add(name),
      clear:async name=>alarms.delete(name),onAlarm:{addListener(){}}},
    scripting:{executeScript:async request=>{
      injectionAttempts++;
      if(holdInjection)await new Promise(resolve=>{finishInjection=resolve;});
      injected.push(request.target.tabId);
    }},
    action:{onClicked:{addListener(){}},setBadgeText:async()=>{},setBadgeBackgroundColor:async()=>{},setTitle:async()=>{}},
    tabs:{onUpdated:{addListener:fn=>update=fn},onActivated:{addListener:fn=>activated=fn},
      get:async id=>id===1?first:second,query:async()=>[first,second,
        {id:3,url:second.url,discarded:true},{id:4,url:second.url,frozen:true},
        {id:5,url:second.url,status:"loading"},{id:6,url:"https://example.org/c/"+other}],
      sendMessage:async(id,msg)=>{sent.push({id,msg});return msg.type!=="startRemembered"||injected.includes(id);}}
  };
  const context=runtime({chrome,importScripts(){}});
  vm.runInContext(source("service-worker.js"),context);
  const flush=()=>new Promise(resolve=>setTimeout(resolve,10));
  await flush();
  await menu({menuItemId:"opened-capture"},first);
  assert.equal(state.captureOpenedConversations,undefined);
  granted=true;
  update(2,{status:"complete"},second);await flush();
  installed({reason:"update"});await flush();
  assert.equal(injected.length,0,"host permission alone is not capture consent");
  await menu({menuItemId:"opened-capture"},first);
  assert.equal(state.captureOpenedConversations,true);
  assert.deepEqual(injected,[1,2],"explicit broad approval resumes existing eligible loaded tabs only");
  const restoreSender={id:"extension-id",frameId:0,url:second.url,tab:second,documentLifecycle:"active"};
  const restoreRequest={type:"restoreCapture",conversation:other};
  let restores=sent.filter(({id,msg})=>id===2&&msg.type==="startRemembered").length;
  assert.equal(receive(restoreRequest,{...restoreSender,documentLifecycle:"cached"},()=>assert.fail("cached sender")),undefined);
  assert.equal(receive(restoreRequest,{...restoreSender,frameId:1},()=>assert.fail("nested sender")),undefined);
  assert.equal(await new Promise(resolve=>assert.equal(receive(restoreRequest,restoreSender,resolve),true)),true);
  assert.equal(sent.filter(({id,msg})=>id===2&&msg.type==="startRemembered").length,restores+1);
  activated({tabId:2});await flush();
  assert.deepEqual(injected,[1,2]);
  injected.length=0;
  installed({reason:"update"});await flush();
  assert.deepEqual(injected,[1,2],"extension updates resume eligible approvals without a tab navigation");
  // Settings may finish while a newly approved collector is still being installed.
  holdInjection=true;
  injected.pop();
  activated({tabId:2});await flush();
  assert.equal(typeof finishInjection,"function");
  const attempts=injectionAttempts;
  // Activation and the completion event can arrive together while the
  // first injection is still pending. Only one installation is needed.
  update(2,{status:"complete"},second);
  activated({tabId:2});await flush();
  assert.equal(injectionAttempts,attempts,"concurrent resume events must share the in-flight installation");
  const preferences={profile:"low-impact",background:false};
  const trusted={id:chrome.runtime.id,url:chrome.runtime.getURL("options.html")};
  const saved=await new Promise(resolve=>receive({type:"capture-settings-preferences",preferences},trusted,resolve));
  assert.equal(saved.ok,true);
  holdInjection=false;
  finishInjection();await flush();
  const latestStart=sent.filter(({id,msg})=>id===2&&msg.type==="startRemembered").at(-1);
  assert.equal(JSON.stringify(latestStart.msg.preferences),JSON.stringify(preferences));
  const body="another opened conversation";
  const message_id=await context.codexFreeCaptureProtocol.revision(other,"user",body);
  const frame={type:"capture",conversation:other,remembered:true,messages:[{message_id,role:"user",text:body}]};
  const sender={id:"extension-id",frameId:0,url:second.url,tab:second};
  const deliver=()=>new Promise(resolve=>receive(frame,sender,resolve));
  assert.equal(await deliver(),"buffered");await flush();
  assert.equal(imports.length,1);
  await menu({menuItemId:"forget-capture"},second);
  assert.deepEqual([...state.excludedCaptureConversations],[other]);
  restores=sent.filter(({id,msg})=>id===2&&msg.type==="startRemembered").length;
  await new Promise(resolve=>receive(restoreRequest,restoreSender,resolve));
  assert.equal(sent.filter(({id,msg})=>id===2&&msg.type==="startRemembered").length,restores,"restoring a cached page cannot bypass an exclusion");
  assert.equal(state.durableCapturePending,undefined);
  assert.equal(await deliver(),false);
  activated({tabId:2});await flush();assert.equal(injected.length,2);
  await menu({menuItemId:"remember-capture"},second);
  assert.equal(state.excludedCaptureConversations.length,0);
  assert.equal(await deliver(),"buffered");await flush();
  await menu({menuItemId:"stop-all-capture"},first);
  assert.equal(state.captureOpenedConversations,false);
  assert.equal(state.rememberedConversations.length,0);
  assert.equal(state.durableCapturePending,undefined);
  assert.equal(alarms.size,0);
  assert.equal(await deliver(),false);
  await menu({menuItemId:"opened-capture"},first);
  holdInjection=true;
  finishInjection=undefined;
  injected.pop();
  activated({tabId:2});await flush();
  assert.equal(typeof finishInjection,"function");
  const starts=sent.filter(({id,msg})=>id===2&&msg.type==="startRemembered").length;
  granted=false;revoked();await flush();
  holdInjection=false;
  finishInjection();await flush();
  assert.equal(sent.filter(({id,msg})=>id===2&&msg.type==="startRemembered").length,starts,
    "an injection that finished after revocation must not activate capture");
  assert.equal(state.captureOpenedConversations,undefined);
  assert.equal(await deliver(),false);
});

test("startup recovery reaches more than eight approved loaded chats without waking frozen tabs",async()=>{
  const tabs=Array.from({length:14},(_,i)=>({id:i+1,url:`https://chatgpt.com/c/10000000-0000-4000-a000-${String(i).padStart(12,"0")}`,status:"complete"}));
  tabs[1].frozen=true;tabs[3].discarded=true;
  const started=[],injections=[];
  let startup;
  const state={captureOpenedConversations:true};
  const chrome={runtime:{id:"extension-id",onMessage:{addListener(){}},onStartup:{addListener:fn=>startup=fn}},
    permissions:{contains:async()=>true},storage:{local:{get:async key=>storedKeys(state,key)}},
    tabs:{onUpdated:{addListener(){}},query:async()=>tabs,sendMessage:async(tabId,msg)=>{
      if(msg.type==="startRemembered"){started.push(tabId);return true;}return false;
    }},scripting:{executeScript:async req=>injections.push(req)},action:{onClicked:{addListener(){}}}};
  const context=runtime({chrome,importScripts(){},setTimeout,clearTimeout});
  vm.runInContext(source("service-worker.js"),context);
  startup();
  await new Promise(resolve=>setTimeout(resolve,20));
  assert.deepEqual(started.sort((a,b)=>a-b),tabs.filter(tab=>!tab.frozen&&!tab.discarded).map(tab=>tab.id));
  assert.equal(injections.length,0);
});

test("a stalled automatic resume releases the startup lane and never injects after timeout",async()=>{
  const tabs=Array.from({length:5},(_,i)=>({id:i+1,url:`https://chatgpt.com/c/10000000-0000-4000-a000-${String(i).padStart(12,"0")}`,status:"complete"}));
  const state={captureOpenedConversations:true},started=[],injections=[];
  let startup,finishStalled;
  const chrome={runtime:{id:"extension-id",onMessage:{addListener(){}},onStartup:{addListener:fn=>startup=fn}},
    permissions:{contains:async()=>true},storage:{local:{get:async key=>storedKeys(state,key)}},
    tabs:{onUpdated:{addListener(){}},query:async()=>tabs,sendMessage:async(tabId,msg)=>{
      if(msg.type!=="startRemembered")return false;
      started.push(tabId);
      if(tabId===1)return new Promise(resolve=>{finishStalled=resolve;});
      return true;
    }},scripting:{executeScript:async req=>injections.push(req)},action:{onClicked:{addListener(){}}}};
  const context=runtime({chrome,importScripts(){},setTimeout:(fn,ms)=>setTimeout(fn,ms===5000?10:ms),clearTimeout});
  vm.runInContext(source("service-worker.js"),context);
  startup();
  await new Promise(resolve=>setTimeout(resolve,30));
  assert.equal(typeof finishStalled,"function");
  assert.deepEqual(started.sort((a,b)=>a-b),[1,2,3,4,5]);
  finishStalled(false);
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(injections.length,0,"late failed probe must not trigger injection after expiry");
});

test("overlapping startup recovery shares one pass, caps fanout and limits concurrency",async()=>{
  const tabs=Array.from({length:70},(_,i)=>({id:i+1,url:`https://chatgpt.com/c/10000000-0000-4000-a000-${String(i).padStart(12,"0")}`,status:"complete"}));
  const state={captureOpenedConversations:true},started=[];
  let startup,queries=0,active=0,peak=0;
  let parses=0;
  class CountingURL extends URL {constructor(value){super(value);parses++;}}
  const chrome={runtime:{id:"extension-id",onMessage:{addListener(){}},onStartup:{addListener:fn=>startup=fn}},
    alarms:{get:async()=>null,create:async()=>{},clear:async()=>{},onAlarm:{addListener(){}}},
    permissions:{contains:async()=>true},storage:{local:{get:async key=>storedKeys(state,key)}},
    tabs:{onUpdated:{addListener(){}},query:async()=>{queries++;return tabs;},get:async tabId=>tabs[tabId-1],sendMessage:async(tabId,msg)=>{
      if(msg.type!=="startRemembered")return false;
      started.push(tabId);peak=Math.max(peak,++active);
      await new Promise(resolve=>setImmediate(resolve));active--;return true;
    }},action:{onClicked:{addListener(){}}}};
  const context=runtime({chrome,URL:CountingURL,importScripts(){}});
  vm.runInContext(source("service-worker.js"),context);
  startup();startup();
  for(let i=0;i<100&&started.length<64;i++)await new Promise(resolve=>setImmediate(resolve));
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(queries,1);assert.equal(peak,2);
  assert.deepEqual(started.sort((a,b)=>a-b),tabs.slice(0,64).map(tab=>tab.id));
  assert.equal(parses,128,"one initial and one fresh route parse per eligible tab");
});

test("trusted settings manage modes, exclusions and recovery without returning pending text", async () => {
  const other="01234567-89ab-cdef-0123-456789abcdef";
  const state={},messages=[];
  const archiveRequests=[];
  const tab={id:1,url};
  let receive,granted=false,bodyReads=0,imports=0,activeCollector=false;
  let inspectionTabs=[tab];
  let simulateResume=false;
  let stalledTab;
  let stalledRecheckTab;
  let stalledRevokeTab;
  let stalledPreferenceTab;
  let badBatchStatus=false;
  let stalledArchive=false;
  let archiveOnly=false;
  let archiveDirectory="/configured archive";
  let coverageWrites=0,coverageReads=0;
  let inspectDelay=false,inspecting=0,peakInspect=0;
  let routeParses=0;
  class CountingURL extends URL {
    constructor(value){super(value);routeParses++;}
  }
  const collectorStates=new Map();
  const chrome={
    runtime:{id:"extension-id",getURL:name=>"chrome-extension://extension-id/"+name,
      onMessage:{addListener:fn=>receive=fn},sendNativeMessage:async(_,request)=>{
        if(stalledArchive&&["status-batch","archive-health"].includes(request.type))return new Promise(()=>{});
        if(request.type==="status-batch"){
          archiveRequests.push(request);
          return {ok:true,rows:request.conversations.map((conversation,i)=>({conversation:badBatchStatus?"wrong":conversation,savedMessages:i===0?7:0,retired:false,body:"private fixture"}))};
        }
        if(request.type==="archive-health"){
          archiveRequests.push(request);
          if(archiveOnly)return {ok:true,transcripts_enabled:false,persistent_memory_enabled:true,recall_allowed:false,
            archive_recall_allowed:true,transcript_records:5,conversations:2,browser_records:4,browser_conversations:2,
            browser_message_ids:3,database_bytes:61440,archive_quota_bytes:67108864,working:{note:"private fixture"}};
          return {ok:true,transcripts_enabled:true,persistent_memory_enabled:true,recall_allowed:true,
            transcript_records:5,conversations:2,browser_records:4,browser_conversations:2,body:"private fixture"};
        }
        if(request.type==="archive-location"||request.type==="reveal-archive"){
          archiveRequests.push(request);
          return {ok:true,directory:archiveDirectory,exists:true,revealSupported:true,body:"private fixture"};
        }
        imports++;return {ok:false};
      }},
    storage:{local:{
      get:async key=>{if(typeof key==="string"&&key.startsWith("durableCapturePending"))bodyReads++;if(key==="captureCoverageV1")coverageReads++;return storedKeys(state,key);},
      set:async data=>{if(Object.hasOwn(data,"captureCoverageV1"))coverageWrites++;Object.assign(state,data);},remove:async key=>delete state[key],
      setAccessLevel:async opts=>assert.equal(opts.accessLevel,"TRUSTED_CONTEXTS"),
      getKeys:async()=>Object.keys(state),
      getBytesInUse:async key=>(Array.isArray(key)?key:[key]).reduce((n,k)=>n+(state[k]===undefined?0:JSON.stringify(state[k]).length),0)
    }},
    permissions:{contains:async()=>granted},
    alarms:{get:async()=>({}),create:async()=>{},clear:async()=>{},onAlarm:{addListener(){}}},
    tabs:{onUpdated:{addListener(){}},query:async()=>inspectionTabs,get:async tabId=>inspectionTabs.find(t=>t.id===tabId)??tab,
      sendMessage:async(tabId,msg)=>{
        messages.push(msg);
        if(msg.type==="captureState"){
          if(tabId===stalledTab)return new Promise(()=>{});
          if(inspectDelay){inspecting++;peakInspect=Math.max(peakInspect,inspecting);await new Promise(resolve=>setTimeout(resolve,2));inspecting--;}
          return collectorStates.get(tabId)??{active:activeCollector,state:activeCollector?"watching":"off"};
        }
        if(msg.type==="recheckCapture"&&tabId===stalledRecheckTab)return new Promise(()=>{});
        if(msg.type==="revokeRemembered"&&tabId===stalledRevokeTab)return new Promise(()=>{});
        if(msg.type==="capturePreferences"&&tabId===stalledPreferenceTab)return new Promise(()=>{});
        if(simulateResume&&msg.type==="startRemembered"){
          assert.notEqual(msg.reenable,true,"bulk recovery must not override a manual pause");
          collectorStates.set(tabId,{active:true,state:"watching"});
        }
        return true;
      }},
    scripting:{executeScript:async()=>{}},
    action:{setBadgeText:async()=>{},setBadgeBackgroundColor:async()=>{},setTitle:async()=>{}}
  };
  const context=runtime({chrome,URL:CountingURL,importScripts(){},setTimeout:(fn,delay)=>setTimeout(fn,Math.min(delay,20)),clearTimeout});
  vm.runInContext(source("service-worker.js"),context);
  await new Promise(r=>setTimeout(r,10));
  const trusted={id:chrome.runtime.id,url:chrome.runtime.getURL("options.html")};
  const call=(type,fields={})=>new Promise(resolve=>assert.equal(receive({type,...fields},trusted,resolve),true));
  const select=(action,conversation)=>call("capture-settings-mode",{action,conversation});
  assert.equal(receive({type:"capture-settings-health"},{id:chrome.runtime.id,url,frameId:0,tab},()=>assert.fail()),undefined);
  assert.ok((await call("capture-settings-health",{config:"/tmp/untrusted"})).error);
  assert.equal(receive({type:"capture-settings-state"},{id:chrome.runtime.id,url,frameId:0,tab},()=>assert.fail()),undefined);
  assert.equal(receive({type:"capture-settings-loaded"},{id:chrome.runtime.id,url,frameId:0,tab},()=>assert.fail()),undefined);
  assert.equal((await call("capture-settings-loaded")).permitted,false);
  assert.equal((await call("capture-settings-resume-loaded")).permitted,false);
  assert.equal(receive({type:"capture-settings-mode",action:"opened-capture"},{...trusted,url:chrome.runtime.getURL("popup.html")},()=>assert.fail()),undefined);
  for(const type of ["capture-settings-archive","capture-settings-reveal"]){
    assert.equal(receive({type},{...trusted,url,frameId:0,tab},()=>assert.fail()),undefined);
    assert.ok((await call(type,{directory:"/irrelevant"})).error);
  }
  assert.equal(archiveRequests.length,0);
  const folder=await call("capture-settings-archive");
  assert.equal(JSON.stringify(folder),JSON.stringify({ok:true,directory:"/configured archive",exists:true,revealSupported:true}));
  assert.equal(JSON.stringify(await call("capture-settings-reveal")),JSON.stringify({ok:true}));
  assert.equal(JSON.stringify(archiveRequests),JSON.stringify([{type:"archive-location"},{type:"reveal-archive"}]));
  for(const path of ["C:\\Users\\fixture\\archive","D:/local archive","\\\\server\\share\\archive"]){
    archiveDirectory=path;
    assert.equal((await call("capture-settings-archive")).directory,path);
  }
  for(const path of ["C:relative","relative/path","\\relative","C:\\bad\0path"]){
    archiveDirectory=path;
    assert.ok((await call("capture-settings-archive")).error);
  }
  archiveDirectory="/configured archive";
  const health=await call("capture-settings-health");
  assert.equal(health.browser_records,4);
  assert.equal(health.browser_conversations,2);
  assert.ok(!JSON.stringify(health).includes("private fixture"));
  assert.equal(archiveRequests.at(-1).type,"archive-health");
  assert.equal(health.archive_recall_allowed,null);
  archiveOnly=true;
  const archiveHealth=await call("capture-settings-health");
  assert.equal(archiveHealth.archive_recall_allowed,true);
  assert.equal(archiveHealth.database_bytes,61440);
  assert.equal(archiveHealth.browser_records,null);
  assert.equal(archiveHealth.browser_message_ids,null);
  assert.ok(!Object.hasOwn(archiveHealth,"working"));
  archiveOnly=false;
  stalledArchive=true;
  const stuckHealth=await Promise.race([call("capture-settings-health"),new Promise(resolve=>setTimeout(()=>resolve(null),150))]);
  assert.match(stuckHealth?.error??"",/timeout|timed out/i);
  stalledArchive=false;
  assert.equal((await call("capture-settings-health")).browser_records,4);
  assert.ok((await select("opened-capture")).error);
  granted=true;
  assert.equal((await select("opened-capture")).opened,true);
  const captureSender={id:chrome.runtime.id,url,frameId:0,tab,documentLifecycle:"active"};
  const reportGap=gap=>new Promise(resolve=>assert.equal(receive({type:"captureCoverage",conversation:id,gap},captureSender,resolve),true));
  const otherSender={...captureSender,url:`https://chatgpt.com/c/${other}`,tab:{id:2,url:`https://chatgpt.com/c/${other}`}};
  const beforeWrites=coverageWrites,beforeReads=coverageReads;
  const concurrent=await Promise.all([reportGap(false),new Promise(resolve=>assert.equal(receive({type:"captureCoverage",conversation:other,gap:false},otherSender,resolve),true)),reportGap(true)]);
  assert.deepEqual(concurrent,[true,true,true]);
  assert.equal(coverageWrites-beforeWrites,1,"concurrent coverage observations share one durable write");
  assert.equal(coverageReads-beforeReads,1,"concurrent coverage observations share one ledger read");
  assert.equal(await reportGap(false),true);
  let coverage=await call("capture-settings-coverage");
  assert.equal(coverage.observed,2);assert.equal(coverage.gaps,1);
  assert.equal(coverage.rows[0].conversation,id);assert.equal(coverage.rows[0].gap,true);
  assert.equal(coverage.archiveAvailable,true);assert.equal(coverage.rows[0].savedMessages,7);assert.equal(coverage.rows[1].savedMessages,0);
  assert.deepEqual(JSON.parse(JSON.stringify(archiveRequests.at(-1))),{type:"status-batch",conversations:[id,other]});
  assert.ok(!JSON.stringify(coverage).includes("private fixture"));
  badBatchStatus=true;const unavailable=await call("capture-settings-coverage");badBatchStatus=false;
  assert.equal(unavailable.archiveAvailable,false);assert.equal(unavailable.rows[0].savedMessages,undefined);
  stalledArchive=true;
  const stuckCoverage=await Promise.race([call("capture-settings-coverage"),new Promise(resolve=>setTimeout(()=>resolve(null),150))]);
  assert.equal(stuckCoverage?.archiveAvailable,false);assert.equal(stuckCoverage.rows.length,2);
  stalledArchive=false;
  assert.equal((await call("capture-settings-coverage")).archiveAvailable,true);
  inspectionTabs=[tab,otherSender.tab];activeCollector=true;
  const gapStart=messages.length;
  const gapRecheck=await call("capture-settings-recheck-gaps");
  assert.equal(gapRecheck.requested,1);assert.equal(gapRecheck.rows.length,1);
  assert.equal(messages.slice(gapStart).filter(m=>m.type==="recheckCapture").length,1);
  inspectionTabs=[tab];activeCollector=false;
  assert.equal(receive({type:"captureCoverage",conversation:id,gap:true,text:"private fixture"},captureSender,()=>assert.fail()),undefined);
  assert.equal(receive({type:"captureCoverage",conversation:id,gap:true},{...captureSender,documentLifecycle:"cached"},()=>assert.fail()),undefined);
  assert.equal(receive({type:"capture-settings-coverage"},captureSender,()=>assert.fail()),undefined);
  state.excludedCaptureConversations=[id];
  assert.equal(await reportGap(true),false,"excluded conversation cannot record new coverage");
  delete state.excludedCaptureConversations;
  const persisted=JSON.parse(JSON.stringify(state.captureCoverageV1));
  assert.deepEqual(persisted,[{conversation:id,gap:true},{conversation:other,gap:false}]);
  state.captureCoverageV1=Array.from({length:512},(_,i)=>({conversation:`00000000-0000-4000-a000-${String(i).padStart(12,"0")}`,gap:i===0}));
  assert.equal(await reportGap(true),false,"full ledger must not silently evict historical gaps");
  coverage=await call("capture-settings-coverage");assert.equal(coverage.atCapacity,true);assert.equal(coverage.rows.length,32);assert.equal(coverage.nextOffset,32);
  assert.equal((await call("capture-settings-coverage",{offset:480})).nextOffset,null);
  assert.equal((await call("capture-settings-clear-coverage")).ok,true);
  assert.equal((await call("capture-settings-coverage")).observed,0);
  const loaded=await call("capture-settings-loaded");
  assert.equal(loaded.rows.length,1);
  assert.equal(loaded.rows[0].conversation,id);
  assert.equal(loaded.rows[0].approved,true);
  assert.equal(loaded.rows[0].state,"off");
  assert.equal(receive({type:"capture-settings-recheck-loaded"},{id:chrome.runtime.id,url,frameId:0,tab},()=>assert.fail()),undefined);
  assert.equal((await call("capture-settings-recheck-loaded")).requested,0);
  activeCollector=true;
  const recheck=await call("capture-settings-recheck-loaded");
  assert.equal(recheck.requested,1);
  assert.equal(recheck.attempted,1);
  assert.equal(messages.at(-1).type,"recheckCapture");
  inspectionTabs=[tab,{id:2,url:`https://chatgpt.com/c/${other}`}];
  stalledRecheckTab=1;
  const timed=await Promise.race([call("capture-settings-recheck-loaded"),new Promise(resolve=>setTimeout(()=>resolve(null),150))]);
  assert.ok(timed,"a stalled recheck must not block settings");
  assert.equal(timed.attempted,2);assert.equal(timed.requested,1);
  assert.equal(timed.rows[0].recheckTimedOut,true);
  assert.equal(timed.rows[1].recheckRequested,true);
  stalledRecheckTab=undefined;
  inspectionTabs=[{...tab,id:100,discarded:true},{...tab,id:101,frozen:true},
    {...tab,id:102,status:"loading"},...Array.from({length:15},(_,i)=>({
      id:200+i,url:"https://chatgpt.com/c/01234567-89ab-cdef-0123-"+String(i).padStart(12,"0")
    }))];
  const beforeRecheck=messages.length;
  const bounded=await call("capture-settings-recheck-loaded");
  assert.equal(bounded.rows.length,16);
  assert.equal(bounded.remaining,2);
  assert.equal(bounded.requested,8);
  assert.equal(bounded.attempted,8);
  assert.deepEqual(Array.from(bounded.rows.slice(0,3),r=>r.state),["discarded","frozen","loading"]);
  assert.equal(messages.slice(beforeRecheck).filter(m=>m.type==="captureState").length,13);
  assert.equal(messages.slice(beforeRecheck).filter(m=>m.type==="recheckCapture").length,8);
  assert.equal(bounded.nextAfterTabId,212);
  const next=await call("capture-settings-loaded",{afterTabId:bounded.nextAfterTabId});
  assert.equal(next.rows.length,2);
  assert.equal(next.remaining,0);
  assert.equal(next.nextAfterTabId,null);
  assert.equal(next.rows[0].conversation,protocolId(inspectionTabs[16].url));
  inspectDelay=true;
  const beforeParses=routeParses;
  const parallel=await call("capture-settings-loaded");
  inspectDelay=false;
  assert.equal(routeParses-beforeParses,inspectionTabs.length,"parse each immutable query-result route only once");
  assert.equal(peakInspect,4,"read-only inspection should use four bounded concurrent probes");
  assert.deepEqual(Array.from(parallel.rows,r=>r.conversation),Array.from(bounded.rows,r=>r.conversation));
  stalledTab=213;
  const beforeStall=messages.length;
  const stalled=await call("capture-settings-resume-loaded",{afterTabId:bounded.nextAfterTabId});
  assert.equal(stalled.rows[0].state,"unresponsive");
  assert.equal(stalled.rows[1].state,"watching");
  assert.equal(stalled.attempted,0);
  assert.ok(!messages.slice(beforeStall).some(m=>m.type==="startRemembered"));
  stalledTab=undefined;
  assert.equal((await call("capture-settings-loaded",{afterTabId:bounded.nextAfterTabId})).rows[0].state,"watching");
  function protocolId(value){return context.codexFreeCaptureProtocol.conversationId(value);}
  assert.ok((await call("capture-settings-loaded",{afterTabId:-1})).error);
  assert.equal(receive({type:"capture-settings-resume-loaded"},{id:chrome.runtime.id,url,frameId:0,tab},()=>assert.fail()),undefined);
  activeCollector=false;
  simulateResume=true;
  collectorStates.set(200,{active:false,state:"off",paused:true});
  collectorStates.set(201,{active:false,state:"retired"});
  collectorStates.set(203,{active:true,state:"watching"});
  state.excludedCaptureConversations=[protocolId(inspectionTabs[5].url)];
  const resumeStart=messages.length;
  const resumed=await call("capture-settings-resume-loaded");
  assert.equal(resumed.requested,8);
  assert.equal(resumed.attempted,8);
  assert.equal(resumed.rows[3].paused,true);
  assert.equal(resumed.rows[4].state,"retired");
  assert.equal(resumed.rows[5].approved,false);
  const starts=messages.slice(resumeStart).filter(m=>m.type==="startRemembered");
  assert.equal(starts.length,8);
  assert.ok(starts.every(m=>!inspectionTabs.slice(0,7).some(t=>protocolId(t.url)===m.conversation)));
  const resumedNext=await call("capture-settings-resume-loaded",{afterTabId:resumed.nextAfterTabId});
  assert.equal(resumedNext.requested,2);
  assert.equal(resumedNext.attempted,2);
  simulateResume=false;
  collectorStates.clear();
  activeCollector=true;
  delete state.excludedCaptureConversations;
  inspectionTabs=[tab];
  assert.equal((await select("durable-capture",id)).remembered[0].id,id);
  const digest=await context.codexFreeCaptureProtocol.revision(id,"user","private fixture");
  const batch={conversation:id,messages:[{message_id:digest,role:"user",text:"private fixture"}],sequence:1};
  state.durableCapturePending=batch;
  const otherDigest=await context.codexFreeCaptureProtocol.revision(other,"user","other fixture");
  state.durableCapturePending1={conversation:other,messages:[{message_id:otherDigest,role:"user",text:"other fixture"}],sequence:2};
  const reads=bodyReads;
  // Old or externally edited local metadata may contain duplicate IDs.
  // The settings UI is keyed by canonical conversation identity.
  state.rememberedConversations=[id,id];
  state.durableCaptureConversations=[id,id];
  state.excludedCaptureConversations=[other,other];
  const status=await call("capture-settings-state");
  assert.deepEqual(JSON.parse(JSON.stringify(status.remembered)),[{id,durable:true}]);
  assert.deepEqual([...status.excluded],[other]);
  state.rememberedConversations=[id];
  state.durableCaptureConversations=[id];
  delete state.excludedCaptureConversations;
  assert.equal(status.queued,2);
  assert.equal(bodyReads,reads,"settings must not fetch pending bodies");
  assert.ok(!JSON.stringify(status).includes("private fixture"));
  assert.equal(JSON.stringify(status.preferences),JSON.stringify({profile:"balanced",background:true}));
  assert.equal(receive({type:"capture-settings-preferences",preferences:{profile:"low-impact",background:false}},
    {...trusted,url,frameId:0,tab},()=>assert.fail()),undefined);
  assert.ok((await call("capture-settings-preferences",{preferences:{profile:"invalid",background:true}})).error);
  assert.equal(state.capturePreferences,undefined);
  const preferences={profile:"low-impact",background:false};
  inspectionTabs=[tab,otherSender.tab];stalledPreferenceTab=1;
  const saved=await Promise.race([call("capture-settings-preferences",{preferences}),new Promise(resolve=>setTimeout(()=>resolve(null),150))]);
  assert.ok(saved,"stalled preference delivery must not block saving settings");
  assert.equal(saved.preferencesUnacknowledged,1);
  assert.equal(messages.filter(m=>m.type==="capturePreferences").length,2);
  stalledPreferenceTab=undefined;inspectionTabs=[tab];
  assert.equal(JSON.stringify(saved.preferences),JSON.stringify(preferences));
  assert.equal(JSON.stringify(state.capturePreferences),JSON.stringify(preferences));
  assert.equal(JSON.stringify(messages.find(m=>m.type==="capturePreferences")),
    JSON.stringify({type:"capturePreferences",conversation:id,preferences}));
  const disabled=await select("disable-opened");
  assert.equal(disabled.opened,false);
  assert.equal(disabled.remembered.length,1);
  assert.equal(disabled.queued,1);
  assert.equal(state.durableCapturePending1,undefined);
  assert.equal((await call("capture-settings-retry")).queued,1);
  assert.equal(imports,1);
  const downgraded=await select("remember-capture",id);
  assert.equal(downgraded.remembered[0].durable,false);
  assert.equal(downgraded.queued,0);
  assert.ok(messages.some(m=>m.type==="recheckCapture"&&m.conversation===id),"discarded buffered acknowledgements must trigger a fresh observation");
  await select("opened-capture");
  assert.deepEqual([...(await select("forget-capture",other)).excluded],[other]);
  assert.equal((await select("include-capture",other)).excluded.length,0);
  assert.ok((await select("durable-capture","../invalid")).error);
  const popup={id:chrome.runtime.id,url:chrome.runtime.getURL("popup.html")};
  const mode=await new Promise(resolve=>assert.equal(receive({type:"capture-popup-mode",tabId:1,action:"forget-capture"},popup,resolve),true));
  assert.equal(mode.excluded,true);
  inspectionTabs=[tab,{id:2,url:`https://chatgpt.com/c/${other}`}];stalledRevokeTab=1;
  const stopped=await Promise.race([select("stop-all-capture"),new Promise(resolve=>setTimeout(()=>resolve(null),150))]);
  assert.equal(stopped?.opened,false);assert.equal(stopped?.stopUnacknowledged,1);
  assert.equal(messages.filter(m=>m.type==="revokeRemembered").length,2);
  stalledRevokeTab=undefined;
  assert.equal((await call("capture-settings-state")).remembered.length,0);
  // Recovery of an empty queue must inspect keys only on modern Chrome.
  const emptyReads=bodyReads;
  await call("capture-settings-retry");
  assert.equal(bodyReads,emptyReads);
});

test("durable queue inspects metadata without rereading staged message bodies", async () => {
  let receive;
  let bodyReads = 0;
  let keyReads = 0;
  let accessUpdates = 0;
  let imports = 0;
  let approvalReads = 0;
  let permissionReads = 0;
  let alarm;
  const stored = {rememberedConversations: [id], durableCaptureConversations: [id]};
  const pending = (key) => key.startsWith("durableCapturePending");
  const chrome = {
    runtime: {
      id: "extension-id",
      onMessage: {addListener: (fn) => { receive = fn; }},
      sendNativeMessage: async () => { imports++; return {ok: false}; }
    },
    permissions: {contains: async () => { permissionReads++; return true; }},
    tabs: {onUpdated: {addListener() {}}},
    alarms: {
      get: async () => alarm,
      create: async () => { alarm = true; },
      clear: async () => { alarm = undefined; },
      onAlarm: {addListener() {}}
    },
    storage: {local: {
      getKeys: async () => { keyReads++; return Object.keys(stored); },
      get: async (keys) => {
        if (Array.isArray(keys) && keys.includes("rememberedConversations")) approvalReads++;
        return Object.fromEntries([keys].flat().map((key) => {
          if (pending(key)) bodyReads++;
          return [key, stored[key]];
        }));
      },
      set: async (data) => Object.assign(stored, data),
      remove: async (keys) => { for (const key of [keys].flat()) delete stored[key]; },
      setAccessLevel: async () => { accessUpdates++; }
    }}
  };
  const context = runtime({chrome, importScripts() {}});
  vm.runInContext(source("service-worker.js"), context);
  await new Promise((resolve) => setImmediate(resolve));
  const readsAtStart = keyReads;
  const sender = {id: chrome.runtime.id, frameId: 0, url, tab: {id: 1, url}};
  for (let i = 0; i < 9; i++) {
    const text = `pending fixture batch ${i}`;
    const message_id = await context.codexFreeCaptureProtocol.revision(id, "user", text);
    const message = {type: "capture", conversation: id, remembered: true, messages: [{message_id, role: "user", text}]};
    assert.equal(await new Promise((resolve) => receive(message, sender, resolve)), i < 8 ? "buffered" : false);
  }
  assert.equal(Object.keys(stored).filter(pending).length, 8);
  assert.equal(imports, 1);
  assert.equal(bodyReads, 0, "the immediate upload must reuse the just-persisted frame");
  assert.equal(keyReads - readsAtStart, 9, "the immediate upload must reuse the empty-queue admission snapshot");
  assert.equal(accessUpdates, 1, "the worker should establish trusted storage once");
  assert.equal(approvalReads, 18, "eight admission pairs, one native delivery, and one full-queue rejection");
  assert.equal(permissionReads, approvalReads);
  // A lost acknowledgement must not consume a second durable slot or
  // fail solely because all eight slots are occupied.
  const original=stored.durableCapturePending;
  const retry={type:"capture",conversation:id,remembered:true,messages:original.messages};
  assert.equal(await new Promise(resolve=>receive(retry,sender,resolve)),"buffered");
  assert.equal(Object.keys(stored).filter(pending).length,8);
  assert.equal(imports,1);
  assert.equal(bodyReads,1,"only the matching candidate needs an exact body comparison");
  const forged={...retry,messages:[{...retry.messages[0],text:"different text with reused ID"}]};
  assert.equal(await new Promise(resolve=>receive(forged,sender,resolve)),false);
  assert.equal(stored.durableCapturePending.messages[0].text,original.messages[0].text);
  stored.durableCapturePending={...original,messages:[{...original.messages[0],unexpected:true}]};
  assert.equal(await new Promise(resolve=>receive(retry,sender,resolve)),false,
    "a malformed stored record must not acknowledge an otherwise valid retry");
  stored.durableCapturePending=original;
});

test("durable capture stages eight batches and replays in order after worker restart", async () => {
  const state = {rememberedConversations:[id], durableCaptureConversations:[id]};
  const alarms = new Set(), imported = [], stopped = [];
  let allowed = true, bridgeAvailable = false, alarmCreations=0, largeSupported=true, extendedSupported=false, capabilityTransient=false, capabilityProbes=0;
  let retired;
  let slotReads = 0;
  let revokeOnArm = false;
  let keyEnumerationFails = false;
  function worker() {
    let receive, alarm, revoked;
    const chrome = {
      runtime:{id:"extension-id",onMessage:{addListener(fn){receive=fn;}},
        sendNativeMessage:async(name,request)=>{
          if(request.type==="large-capture-capabilities"){
            capabilityProbes++;
            return capabilityTransient?{ok:false,error:"The local archive status lookup timed out."}:largeSupported?{ok:true,maxTextBytes:1048576}:{ok:false,error:"Expected a status request with one conversation ID."};
          }
          if(request.type==="extended-capture-capabilities"){
            capabilityProbes++;
            return capabilityTransient?{ok:false,error:"The local archive status lookup timed out."}:extendedSupported?{ok:true,maxTextBytes:2097152}:{ok:false,error:"Expected a status request with one conversation ID."};
          }
          imported.push(request);
          return request.conversation === retired ? {ok: false, retired: true} : {ok: bridgeAvailable};
        }},
      storage:{local:{
        getKeys:async()=>{if(keyEnumerationFails)throw Error("key enumeration unavailable");return Object.keys(state);},
        get:async key=>{if(typeof key==="string"&&key.startsWith("durableCapturePending"))slotReads++;return storedKeys(state,key);},set:async value=>Object.assign(state,value),
        remove:async key=>{delete state[key];},
        setAccessLevel:async settings=>assert.equal(settings.accessLevel,"TRUSTED_CONTEXTS")
      }},
      permissions:{contains:async()=>allowed,onRemoved:{addListener(fn){revoked=fn;}}},
      alarms:{get:async name=>alarms.has(name)?{name}:undefined,create:async name=>{
        alarmCreations++;
        alarms.add(name);
        if(revokeOnArm){revokeOnArm=false;allowed=false;revoked();}
      },clear:async name=>alarms.delete(name),
        onAlarm:{addListener(fn){alarm=fn;}}},
      action:{onClicked:{addListener(){}},setBadgeText(){},setBadgeBackgroundColor(){},setTitle(){}},
      tabs:{onUpdated:{addListener(){}},query:async()=>[{id:1,url},{id:2,url:"https://chatgpt.com/"}],
        sendMessage:async (tab, message) => { stopped.push([tab, message]); return true; }}
    };
    const context=runtime({chrome,importScripts(){}});
    vm.runInContext(source("service-worker.js"),context);
    return {receive,alarm,protocol:context.codexFreeCaptureProtocol,
      revoke(){allowed=false;revoked({origins:["https://chatgpt.com/*"]});}};
  }
  const flush=()=>new Promise(resolve=>setTimeout(resolve,10));
  const first=worker();
  await flush();
  const text="recover me after a tab disappears";
  const message_id=await first.protocol.revision(id,"assistant",text);
  const payload={type:"capture",remembered:true,conversation:id,messages:[{message_id,role:"assistant",text}]};
  const sender={id:"extension-id",frameId:0,url,tab:{id:1,url}};
  assert.equal(await new Promise(resolve=>first.receive(payload,sender,resolve)),"buffered");
  await flush();
  assert.equal(state.durableCapturePending.messages[0].text,text);
  assert.ok(alarms.has("durableCaptureRetry"));
  const firstDeadline=alarmCreations;
  const queuedTexts=[text];
  for(let i=1;i<=8;i++){
    const secondText="pending text "+i;
    const secondId=await first.protocol.revision(id,"assistant",secondText);
    assert.equal(await new Promise(resolve=>first.receive({...payload,messages:[{message_id:secondId,role:"assistant",text:secondText}]},sender,resolve)),i<8?"buffered":false);
    if(i<8)queuedTexts.push(secondText);
    await flush();
  }
  assert.equal(state.durableCapturePending.messages[0].text,text);
  assert.equal(imported.length,1,"incoming batches must not repeatedly launch the failing importer");
  assert.equal(alarmCreations,firstDeadline,"incoming batches must not postpone the existing retry");
  bridgeAvailable=true;
  keyEnumerationFails=true;
  const readsBeforeRecovery=slotReads;
  worker(); // new worker context, no originating tab or collector state
  await flush();
  assert.equal(slotReads-readsBeforeRecovery,16,"eight-slot replay must read ordering once and each body once");
  assert.equal(state.durableCapturePending,undefined);
  assert.deepEqual(imported.slice(1).map(x=>x.messages[0].text),queuedTexts);
  assert.ok(!Object.keys(state).some(k=>k.startsWith("durableCapturePending")));
  assert.equal(alarms.size,0);
  keyEnumerationFails=false;
  bridgeAvailable=false;
  const third=worker();await flush();
  assert.equal(await new Promise(resolve=>third.receive(payload,sender,resolve)),"buffered");
  await flush();
  allowed=false;
  const before=imported.length;
  worker();await flush();
  assert.equal(imported.length,before);
  assert.equal(state.durableCapturePending,undefined);
  // Permission changes while the asynchronous alarm call is in flight
  // must not result in an acknowledged or delivered new batch.
  state.rememberedConversations=[id];state.durableCaptureConversations=[id];
  allowed=true;revokeOnArm=true;
  const fourth=worker();await flush();
  assert.equal(await new Promise(resolve=>fourth.receive(payload,sender,resolve)),false);
  await flush();
  assert.equal(state.durableCapturePending,undefined);
  assert.equal(imported.length,before);
  // Revocation after the storage acknowledgment still blocks immediate
  // native delivery, even when the worker already holds the frame in memory.
  state.rememberedConversations=[id];state.durableCaptureConversations=[id];allowed=true;
  const revokedAfterStage=worker();await flush();
  assert.equal(await new Promise(resolve=>revokedAfterStage.receive(payload,sender,reply=>{
    if(reply==="buffered")revokedAfterStage.revoke();
    resolve(reply);
  })),"buffered");
  await flush();
  assert.equal(imported.length,before);
  assert.equal(state.durableCapturePending,undefined);
  // A v0.3 single-slot batch without sequence metadata must remain
  // recoverable before newer slots. Each slot can be revoked separately.
  const other="01234567-89ab-cdef-0123-456789abcdef";
  allowed=true;bridgeAvailable=true;
  state.rememberedConversations=[id,other];
  state.durableCaptureConversations=[id];
  state.durableCapturePending={conversation:id,messages:payload.messages};
  state.durableCapturePending1={conversation:other,messages:payload.messages,sequence:1};
  worker();await flush();
  assert.equal(imported.length,before+1);
  assert.equal(imported.at(-1).conversation,id);
  assert.ok(!Object.keys(state).some(k=>k.startsWith("durableCapturePending")));

  // The durable sequence is local metadata, not part of the native wire
  // frame. A legal full-size frame must survive the recovery path.
  const fullWorker=worker();await flush();
  const largeTexts=["a".repeat(256*1024),"b".repeat(256*1024),"c"];
  const largeMessages=await Promise.all(largeTexts.map(async text=>({
    message_id:await fullWorker.protocol.revision(id,"assistant",text),role:"assistant",text
  })));
  const fullRequest={conversation:id,messages:largeMessages};
  const padding=fullWorker.protocol.maxFrameBytes-fullWorker.protocol.encodedSize(fullRequest);
  largeMessages[2].text+="c".repeat(padding);
  largeMessages[2].message_id=await fullWorker.protocol.revision(id,"assistant",largeMessages[2].text);
  assert.equal(fullWorker.protocol.encodedSize(fullRequest),fullWorker.protocol.maxFrameBytes);
  const beforeFull=imported.length;
  assert.equal(await new Promise(resolve=>fullWorker.receive({...fullRequest,type:"capture",remembered:true},sender,resolve)),"buffered");
  await flush();
  assert.equal(imported.length,beforeFull+1,"a valid max-size frame must reach the native importer");
  assert.equal(fullWorker.protocol.encodedSize(imported.at(-1)),fullWorker.protocol.maxFrameBytes);
  assert.ok(!Object.keys(state).some(k=>k.startsWith("durableCapturePending")));

  // Extended messages reserve two ordinary slots. Reject an unsupported
  // helper before staging anything; later replay retains exact identities.
  bridgeAvailable=false;largeSupported=false;
  const extended=worker();await flush();
  const extendedMessages=await Promise.all(Array.from({length:5},async(_,i)=>{
    const text=String(i)+"x".repeat(900000);
    return {message_id:await extended.protocol.revision(id,"user",text),role:"user",text};
  }));
  const submit=(m)=>new Promise(resolve=>extended.receive({...payload,messages:[m]},sender,resolve));
  capabilityTransient=true;
  assert.equal(await submit(extendedMessages[0]),false,"transient capability failure must retain the collector's retry rather than discard the message");
  capabilityTransient=false;
  assert.equal(await submit(extendedMessages[0]),"large-unavailable");
  assert.ok(!Object.keys(state).some(k=>k.startsWith("durableCapturePending")));
  largeSupported=true;
  for(let i=0;i<4;i++)assert.equal(await submit(extendedMessages[i]),"buffered");
  const probesBeforeFull=capabilityProbes;
  capabilityTransient=true;
  assert.equal(await submit(extendedMessages[0]),"buffered","an exact already-durable retry must not require a healthy native helper");
  assert.equal(await submit(extendedMessages[4]),false);
  assert.equal(capabilityProbes,probesBeforeFull,"duplicate and capacity rejection must not launch capability subprocesses");
  capabilityTransient=false;
  assert.equal(Object.keys(state).filter(k=>k.startsWith("durableCapturePending")).length,4);
  bridgeAvailable=true;worker();await flush();
  assert.deepEqual(imported.slice(-4).map(m=>m.messages[0].message_id),extendedMessages.slice(0,4).map(m=>m.message_id));
  assert.ok(!Object.keys(state).some(k=>k.startsWith("durableCapturePending")));

  // Two full 2 MiB packed records reserve four units each. The old
  // helper must still accept legacy records, but not admit wider ones.
  bridgeAvailable=false;const wider=worker();await flush();
  const wideMessages=await Promise.all(Array.from({length:3},async(_,i)=>{
    const text=String(i)+String.fromCharCode(92,34,10).repeat(699050)+"x";
    const original={message_id:await wider.protocol.revision(id,"assistant",text),role:"assistant",text};
    const fitted=wider.protocol.fitMessage(id,original);
    assert.ok(fitted.text_b64);
    assert.ok(wider.protocol.requestWireSize({conversation:id,messages:[fitted]})>3*wider.protocol.maxFrameBytes);
    return fitted;
  }));
  const submitWide=m=>new Promise(resolve=>wider.receive({...payload,messages:[m]},sender,resolve));
  assert.equal(await submitWide(wideMessages[0]),"extended-unavailable");
  assert.ok(!Object.keys(state).some(k=>k.startsWith("durableCapturePending")));
  assert.equal(await submitWide(extendedMessages[0]),"buffered","legacy large records remain compatible");
  extendedSupported=true;
  assert.equal(await submitWide(wideMessages[0]),"buffered");
  assert.equal(await submitWide(wideMessages[1]),false,"aggregate reservations include legacy records");
  bridgeAvailable=true;worker();await flush();
  assert.deepEqual(imported.slice(-2).map(m=>m.messages[0].message_id),[extendedMessages[0],wideMessages[0]].map(m=>m.message_id));
  bridgeAvailable=false;const wideRestart=worker();await flush();
  const submitAgain=m=>new Promise(resolve=>wideRestart.receive({...payload,messages:[m]},sender,resolve));
  assert.equal(await submitAgain(wideMessages[0]),"buffered");
  assert.equal(await submitAgain(wideMessages[1]),"buffered");
  const probesBeforeWideFull=capabilityProbes;
  assert.equal(await submitAgain(wideMessages[2]),false);
  assert.equal(capabilityProbes,probesBeforeWideFull);
  bridgeAvailable=true;worker();await flush();
  assert.deepEqual(imported.slice(-2).map(m=>m.messages[0].message_id),wideMessages.slice(0,2).map(m=>m.message_id));
  assert.ok(!Object.keys(state).some(k=>k.startsWith("durableCapturePending")));

  // A retired head must not block or delete another chat's queued batch.
  const beforeRetirement = imported.length;
  retired = id;
  state.rememberedConversations = [id, other];
  state.durableCaptureConversations = [id, other];
  state.durableCapturePending = {conversation: id, messages: payload.messages, sequence: 1};
  state.durableCapturePending1 = {conversation: other, messages: payload.messages, sequence: 2};
  state.durableCapturePending2 = {conversation: id, messages: payload.messages, sequence: 3};
  const afterRetirement = worker();
  await flush();
  assert.deepEqual(imported.slice(beforeRetirement).map((item) => item.conversation), [id, other]);
  assert.ok(!Object.keys(state).some(k=>k.startsWith("durableCapturePending")));
  assert.ok(stopped.some(([tab, message]) => tab === 1 && message.type === "retireCapture" && message.conversation === id));
  const direct = {...payload, remembered: false};
  assert.equal(await new Promise((resolve) => afterRetirement.receive(direct, sender, resolve)), "retired");
});

test("cold recovery reads a solitary durable batch once and still validates it", async (t) => {
  const key = "durableCapturePending";
  const messages = [{message_id:id+"-"+"a".repeat(64),role:"assistant",text:"Durable replay fixture"}];
  async function recover(mode) {
    let reads = 0, revoked;
    const delivered = [];
    const stored = {rememberedConversations:[id],durableCaptureConversations:[id],
      [key]:{conversation:id,sequence:1,messages:mode==="invalid"?[{...messages[0],extra:true}]:messages}};
    const chrome = {
      runtime:{id:"extension-id",onMessage:{addListener(){}},sendNativeMessage:async (_,request)=>{
        delivered.push(request);
        return {ok:true};
      }},
      storage:{local:{
        getKeys:async()=>Object.keys(stored),
        get:async selector=>{
          const data=structuredClone(storedKeys(stored,selector));
          if(selector===key&&++reads===1&&mode==="revoke")revoked({origins:["https://chatgpt.com/*"]});
          return data;
        },
        remove:async name=>{delete stored[name];},setAccessLevel:async()=>{}
      }},
      permissions:{contains:async()=>true,onRemoved:{addListener(fn){revoked=fn;}}},
      alarms:{get:async()=>true,clear:async()=>{},onAlarm:{addListener(){}}},
      tabs:{onUpdated:{addListener(){}},query:async()=>[]},action:{onClicked:{addListener(){}}}
    };
    vm.runInContext(source("service-worker.js"),runtime({chrome,importScripts(){}}));
    await new Promise(resolve=>setImmediate(resolve));
    assert.equal(stored[key],undefined);
    return {reads,delivered};
  }
  const first = await recover("valid");
  t.diagnostic(`${first.reads} storage reads to replay one queued message after worker restart`);
  assert.deepEqual(JSON.parse(JSON.stringify(first.delivered)),[{conversation:id,messages}]);
  assert.equal(first.reads,1);
  const malformed = await recover("invalid");
  assert.equal(malformed.reads,1);
  assert.deepEqual(malformed.delivered,[]);
  const revoked = await recover("revoke");
  assert.equal(revoked.reads,2,"an approval change invalidates the saved lookup");
  assert.deepEqual(revoked.delivered,[]);
});

test("a stalled native import releases its port and retains the durable FIFO for retry", async () => {
  const state={rememberedConversations:[id],durableCaptureConversations:[id]};
  let receive,alarm,opened=0,disconnected=0,legacy=0;
  const sent=[],alarms=new Set();
  const chrome={runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},
    sendNativeMessage:()=>{legacy++;return new Promise(()=>{});},
    connectNative:()=>{
      const attempt=++opened;let message,closed;
      return {onMessage:{addListener:fn=>message=fn},onDisconnect:{addListener:fn=>closed=fn},
        postMessage:request=>{sent.push(request);if(attempt>1)queueMicrotask(()=>message({ok:true}));},
        disconnect:()=>{disconnected++;closed?.();}};
    }},storage:{local:{get:async k=>storedKeys(state,k),set:async v=>Object.assign(state,v),
      remove:async k=>delete state[k],getKeys:async()=>Object.keys(state),setAccessLevel:async()=>{},
      getBytesInUse:async keys=>(Array.isArray(keys)?keys:[keys]).reduce((n,k)=>n+(state[k]===undefined?0:JSON.stringify(state[k]).length),0)}},
    permissions:{contains:async()=>true},alarms:{get:async n=>alarms.has(n)?{}:undefined,create:async n=>alarms.add(n),clear:async n=>alarms.delete(n),onAlarm:{addListener:fn=>alarm=fn}},
    tabs:{onUpdated:{addListener(){}},query:async()=>[]},action:{setBadgeText(){},setBadgeBackgroundColor(){},setTitle(){}}};
  const context=runtime({chrome,importScripts(){},setTimeout:(fn,ms)=>setTimeout(fn,Math.min(ms,15)),clearTimeout});
  vm.runInContext(source("service-worker.js"),context);
  const text="Durable stalled delivery fixture";const message_id=await context.codexFreeCaptureProtocol.revision(id,"user",text);
  const sender={id:"extension-id",frameId:0,url,tab:{id:1,url}};
  assert.equal(await new Promise(resolve=>receive({type:"capture",conversation:id,remembered:true,messages:[{message_id,role:"user",text}]},sender,resolve)),"buffered");
  await new Promise(resolve=>setTimeout(resolve,40));
  assert.equal(opened,1);assert.equal(disconnected,1);assert.equal(legacy,0);
  assert.ok(state.durableCapturePending,"timeout must not remove the unacknowledged message");
  alarm({name:"durableCaptureRetry"});
  await new Promise(resolve=>setTimeout(resolve,40));
  assert.equal(opened,2);assert.equal(disconnected,2);
  assert.deepEqual(sent[0],sent[1]);assert.equal(state.durableCapturePending,undefined);
});

test("timed-out archive diagnostics and capability probes release their native ports", async () => {
  let receive, legacy = 0, peak = 0;
  const active = new Set(), posted = [];
  const chrome = {
    runtime: {
      id: "extension-id",
      getURL: name => "chrome-extension://extension-id/" + name,
      onMessage: {addListener: fn => receive = fn},
      sendNativeMessage: () => { legacy++; return new Promise(() => {}); },
      connectNative: () => {
        let response, closed;
        const port = {
          onMessage: {addListener: fn => response = fn},
          onDisconnect: {addListener: fn => closed = fn},
          postMessage: request => {
            posted.push(request);
            if (request.type === "archive-location") {
              queueMicrotask(() => response({ok: true, directory: "/fixture archive", exists: true, revealSupported: true}));
            } else if (request.type === "reveal-archive") {
              queueMicrotask(() => {
                chrome.runtime.lastError = {message: "Specified native messaging host not found."};
                closed();
                delete chrome.runtime.lastError;
              });
            }
          },
          disconnect: () => active.delete(port),
        };
        active.add(port);
        peak = Math.max(peak, active.size);
        return port;
      },
    },
    tabs: {onUpdated: {addListener() {}}},
    action: {onClicked: {addListener() {}}},
  };
  const context = runtime({chrome, importScripts() {}, setTimeout: (fn, ms) => setTimeout(fn, Math.min(ms, 10)), clearTimeout});
  vm.runInContext(source("service-worker.js"), context);
  const settings = type => new Promise(resolve => receive({type},
    {id: chrome.runtime.id, url: chrome.runtime.getURL("options.html")}, resolve));
  for (let i = 0; i < 3; i++) {
    assert.match((await settings("capture-settings-health")).error, /timed out/);
    assert.equal(active.size, 0);
  }
  const text = "large probe before capture " + "x".repeat(530000);
  const message_id = await context.codexFreeCaptureProtocol.revision(id,"user",text);
  const result = await new Promise(resolve => receive({type:"capture",conversation:id,messages:[{message_id,role:"user",text}]},
    {id:chrome.runtime.id,frameId:0,url,tab:{id:1,url}}, resolve));
  assert.equal(result, false);
  assert.equal(active.size, 0);
  assert.equal(legacy, 0, "each issued request must have a cancellable port");
  assert.equal((await settings("capture-settings-archive")).directory, "/fixture archive");
  assert.match((await settings("capture-settings-reveal")).error, /Install the local capture helper/);
  assert.equal(active.size, 0);
  assert.equal(peak, 1);
  assert.deepEqual(posted.map(request => request.type), [
    "archive-health", "archive-health", "archive-health", "large-capture-capabilities", "archive-location", "reveal-archive",
  ]);
});

test("durable staging remains available while a native write is in flight", async () => {
  const state={rememberedConversations:[id],durableCaptureConversations:[id]};
  const imported=[],alarms=new Set();
  let receive,finish,alarm,revoked,hold=true;
  const chrome={
    runtime:{id:"extension-id",getURL:name=>"chrome-extension://extension-id/"+name,onMessage:{addListener:fn=>receive=fn},
      sendNativeMessage:async(_,req)=>{imported.push(req);if(hold){hold=false;return new Promise(r=>finish=r);}return {ok:true};}},
    storage:{local:{get:async k=>storedKeys(state,k),set:async data=>Object.assign(state,data),
      remove:async k=>delete state[k],getKeys:async()=>Object.keys(state),setAccessLevel:async()=>{},
      getBytesInUse:async keys=>(Array.isArray(keys)?keys:[keys]).reduce((n,k)=>n+(state[k]===undefined?0:JSON.stringify(state[k]).length),0)}},
    permissions:{contains:async()=>true,onRemoved:{addListener:fn=>revoked=fn}},
    alarms:{get:async n=>alarms.has(n)?{name:n}:undefined,create:async n=>alarms.add(n),
      clear:async n=>alarms.delete(n),onAlarm:{addListener:fn=>alarm=fn}},
    tabs:{onUpdated:{addListener(){}},query:async()=>[]},
    action:{setBadgeText(){},setBadgeBackgroundColor(){},setTitle(){}}
  };
  const ctx=runtime({chrome,importScripts(){}});
  vm.runInContext(source("service-worker.js"),ctx);
  const flush=()=>new Promise(r=>setTimeout(r,10));
  await flush();
  const sender={id:"extension-id",frameId:0,url,tab:{id:1,url}};
  async function capture(text,remembered=true){
    const message_id=await ctx.codexFreeCaptureProtocol.revision(id,"user",text);
    return new Promise(resolve=>receive({type:"capture",remembered,conversation:id,
      messages:[{message_id,role:"user",text}]},sender,resolve));
  }
  assert.equal(await capture("first"),"buffered");
  await flush();
  assert.equal(imported.length,1);
  assert.equal(await capture("second"),"buffered");
  assert.equal(await capture("third"),"buffered");
  assert.equal(imported.length,1,"only one native write may run");
  assert.equal(Object.keys(state).filter(k=>k.startsWith("durableCapturePending")).length,3);
  finish({ok:true});
  await flush();
  // A successful first pass must drain arrivals without a minute-long
  // alarm delay when the remaining work fits its bounded follow-up.
  assert.deepEqual(imported.map(r=>r.messages[0].text),["first","second","third"]);
  assert.equal(Object.keys(state).filter(k=>k.startsWith("durableCapturePending")).length,0);
  // A manual native write can also receive durable arrivals. Do not
  // leave those waiting for the recovery alarm after a successful write.
  hold=true;
  const direct=capture("manual write",false);
  await flush();
  assert.equal(imported.at(-1).messages[0].text,"manual write");
  assert.equal(await capture("durable behind manual"),"buffered");
  finish({ok:true});
  assert.equal(await direct,true);
  await flush();
  assert.equal(imported.at(-1).messages[0].text,"durable behind manual");
  assert.equal(Object.keys(state).filter(k=>k.startsWith("durableCapturePending")).length,0);
  // An old native acknowledgment must not delete a new batch staged
  // after the user stops and explicitly reapproves the conversation.
  hold=true;
  assert.equal(await capture("old admitted write"),"buffered");
  await flush();
  assert.equal(imported.length,6);
  const trusted={id:"extension-id",url:chrome.runtime.getURL("options.html")};
  const select=(action,conversation)=>new Promise(resolve=>receive({type:"capture-settings-mode",action,conversation},trusted,resolve));
  assert.equal((await select("stop-all-capture")).queued,0);
  assert.equal((await select("durable-capture",id)).remembered.length,1);
  assert.equal(await capture("new approval"),"buffered");
  assert.equal(state.durableCapturePending,undefined,"in-flight slot cannot be reused");
  assert.equal(state.durableCapturePending1.messages[0].text,"new approval");
  finish({ok:true});
  await flush();
  assert.equal(imported.at(-1).messages[0].text,"new approval");
  assert.equal(state.durableCapturePending1,undefined);
  // Chrome can report a removed origin after it was immediately
  // granted again. The removal event must still invalidate old consent.
  hold=true;
  assert.equal(await capture("revoked write"),"buffered");
  await flush();
  revoked({origins:["https://chatgpt.com/*"]});
  assert.ok((await select("durable-capture",id)).error);
  await flush();
  assert.equal(state.rememberedConversations,undefined);
  assert.equal(state.durableCapturePending,undefined);
  assert.equal(await capture("must not revive consent"),false);
  finish({ok:true});
  await flush();
});

test("collector waits for stable text, deduplicates copies and retains a failed batch", async () => {
  let receive;
  let tickNavigation;
  let now = 100;
  let reads = 0;
  let disconnects = 0;
  const timeouts = [];
  const captures = [];
  const statuses = [];
  const location = {href: url};
  const message = {id, role: "user", text: "stable message 🎮"};
  let nodes = [{...message}, {...message}];
  const root = {contains: (node) => node === root || nodes.includes(node)};
  const chrome = {
    runtime: {
      id: "extension-id",
      onMessage: {addListener: (fn) => { receive = fn; }},
      sendMessage: async (payload) => {
        if (payload.type === "status") {
          statuses.push(payload.state);
          return;
        }
        captures.push(payload);
        return captures.length > 1;
      }
    }
  };
  const context = runtime({
    chrome, location, performance: {now: () => now},
    NodeFilter: {SHOW_ELEMENT: 1},
    MutationObserver: class { observe() {} disconnect() { disconnects++; } },
    setInterval: (fn) => { tickNavigation = fn; return 1; },
    clearInterval() {},
    setTimeout: (fn, delay) => {
      const timer = {fn, delay};
      timeouts.push(timer);
      return timer;
    },
    clearTimeout: (timer) => { if (timer) timer.cancelled = true; },
    document: {
      body: {}, visibilityState: "visible", querySelector: (selector) => selector === "main" ? root : null,
      createTreeWalker() {
        let i = 0;
        return {currentNode: root, nextNode() {
          const next = nodes[i++];
          if (next) this.currentNode = next;
          return next ?? null;
        }};
      }
    }
  });
  context.codexFreeCaptureProtocol = {...context.codexFreeCaptureProtocol,
    visibleMessage(row) { reads++; return {...row,element:row}; }};
  vm.runInContext(source("collector.js"), context);
  const advance = async () => {
    const timer = timeouts.shift();
    assert.ok(timer && !timer.cancelled);
    now += timer.delay;
    timer.fn();
    for (let poll = 0; !timeouts.length && poll < 100; poll++) {
      await new Promise((resolve) => setTimeout(resolve, 1));
    }
  };

  receive({type: "toggle", conversation: id}, {id: "another-extension"}, () => assert.fail());
  assert.equal(timeouts.length, 0);
  receive({type: "toggle", conversation: id}, {id: chrome.runtime.id}, (ack) => assert.equal(ack, true));
  await advance();
  assert.equal(captures.length, 0);
  await advance();
  assert.equal(captures.length, 1);
  assert.equal(captures[0].messages.length, 1);
  assert.equal(reads, 3, "duplicate rows must not also duplicate confirmation reads");
  assert.ok(statuses.includes("retry"));
  const retry = timeouts[0];
  const historyAccess = context.codexFreeHistoryAccess;
  assert.equal(historyAccess.inspect(id).busy, true, "visible history must wait for the current retry");
  assert.equal(historyAccess.rescan(id), true);
  assert.equal(timeouts[0], retry, "a history rescan must preserve delivery backoff");
  nodes = [];
  await advance();
  assert.deepEqual(captures[0], captures[1]);
  location.href = "https://chatgpt.com/";
  tickNavigation();
  assert.equal(statuses.at(-1), "off");
  location.href = url;
  const internal = {id: chrome.runtime.id};
  const ack = (value) => assert.equal(value, true);
  receive({type: "startRemembered", conversation: id}, internal, ack);
  receive({type: "pauseCapture", conversation: id}, internal, ack);
  receive({type: "startRemembered", conversation: id}, internal, ack);
  receive({type: "captureState", conversation: id}, internal, (state) => assert.equal(state.active, false));
  receive({type: "startRemembered", conversation: id, reenable: true}, internal, ack);
  receive({type: "captureState", conversation: id}, internal, (state) => assert.equal(state.active, true));
  receive({type: "retireCapture", conversation: id}, internal, ack);
  assert.equal(statuses.at(-1), "retired");
  const scheduled = timeouts.length;
  receive({type: "startRemembered", conversation: id}, internal, ack);
  assert.equal(timeouts.length, scheduled, "automatic resume must remain suppressed in the retired tab");
  receive({type: "startRemembered", conversation: id, reenable: true}, internal, ack);
  assert.equal(statuses.at(-1), "waiting");
  const beforeInvalidation = disconnects;
  delete chrome.runtime.id;
  chrome.runtime.sendMessage = () => assert.fail("invalidated collector must stop without a badge request");
  tickNavigation();
  assert.equal(disconnects, beforeInvalidation + 1);
});

for(const rowCount of [81,321,641])test(`collector bounds each DOM slice and captures later rows without rescanning an acknowledged prefix (${rowCount} rows)`, async (t) => {
  let receive, changed, scrolled, removedScroll=false;
  let reads = 0;
  let digests = 0;
  let validations = 0;
  let rootChecks = 0;
  let now = 0;
  const timers = [];
  const captures = [];
  const statuses = [];
  const rows = Array.from({length: rowCount}, (_, i) => ({
    id: `00000000-0000-4000-a000-${String(i).padStart(12, "0")}`,
    role: "user",
    text: `Rendered fixture ${i}`
  }));
  const finalRow = rows.at(-1);
  const innerScroller = {parentElement:finalRow, contains:node=>node===innerScroller||node===innerScroller.firstElementChild};
  const root = {contains:node=>node===root||node===innerScroller||rows.includes(node)};
  const context = runtime({
    location: {href: url},
    performance: {now: () => now},
    crypto: {subtle: {digest: async (_algorithm, bytes) => {digests++;return createHash("sha256").update(bytes).digest();}}},
    NodeFilter: {SHOW_ELEMENT: 1, SHOW_TEXT: 4},
    MutationObserver: class { constructor(notify) { changed = notify; } observe() {} disconnect() {} },
    setInterval() { return 1; },
    clearInterval() {},
    clearTimeout() {},
    setTimeout(fn, delay) { timers.push({fn, delay}); return 1; },
    document: {
      body: {},
      addEventListener(type,listener,options){
        if(type==="scrollend"){assert.equal(options.passive,true);scrolled=listener;}
        else assert.equal(type,"visibilitychange");
      },
      removeEventListener(type,listener){
        if(type==="scrollend"){assert.equal(listener,scrolled);removedScroll=true;}
        else assert.equal(type,"visibilitychange");
      },
      querySelector: (selector) => {
        if(selector==="main"){rootChecks++;return root;}
        return null;
      },
      createTreeWalker(scope) {
        let i = 0;
        const elements = scope === root ? rows : [innerScroller.firstElementChild];
        return {currentNode:scope, nextNode(){return (this.currentNode=elements[i++])??null;}};
      },
    },
    chrome: {runtime: {
      id: "extension-id",
      onMessage: {addListener: (fn) => { receive = fn; }},
      sendMessage: async (event) => {
        if (event.type === "capture") captures.push(event.messages);
        else statuses.push(event.state);
        return true;
      }
    }}
  });
  const protocol = context.codexFreeCaptureProtocol;
  context.codexFreeCaptureProtocol = {
    ...protocol,
    validText(text) {validations++;return protocol.validText(text);},
    containingMessage(node){return node===innerScroller?finalRow:null;},
    messageMarker(node){return node===finalRow?{layout:"legacy",role:node.role,id:node.id}:null;},
    visibleMessage(row) {
      if (row === innerScroller) return null;
      reads++;
      return row === rows[24] ? {limited: true} : {...row, element: row};
    }
  };
  vm.runInContext(source("collector.js"), context);
  receive({type: "toggle", conversation: id}, {id: "extension-id"}, (ack) => assert.equal(ack, true));
  async function step() {
    const timer = timers.shift();
    assert.ok(timer);
    const before = reads;
    now += timer.delay;
    timer.fn();
    await new Promise((resolve) => setImmediate(resolve));
    assert.ok(reads - before <= 16, "a single scheduled slice must read at most 16 rendered bodies");
  }
  await step();
  assert.equal(captures.length, 0);
  assert.equal(statuses.at(-1), "waiting");
  for (let i = 0; timers.length && i < 100; i++) await step();
  assert.deepEqual(captures.flat().map((m) => m.text), rows.filter((_, i) => i !== 24).map((row) => row.text));
  assert.equal(digests,rowCount-1,"stable short messages should reuse their exact-content fingerprints");
  assert.equal(statuses.at(-1), "limited", "skipped rows must not report a fully observed sweep");
  receive({type:"captureState",conversation:id},{id:"extension-id"},state=>{
    assert.equal(state.diagnostics.completedSweeps,1);
    assert.equal(state.diagnostics.limitedSweeps,1);
    assert.equal(state.diagnostics.fingerprintMisses,rowCount-1);
  });
  const total = captures.length;
  const previousDigests=digests;
  changed([{target: {}}]);
  assert.equal(timers.length, 0, "a mutation outside the active conversation must not start a scan");
  assert.equal(captures.length, total);
  scrolled({target:{}});
  assert.equal(timers.length,0,"unrelated scroll must not start a scan");
  scrolled({target:root});
  assert.equal(timers.length,1,"conversation scroll must schedule a bounded sweep");
  const previousRootChecks=rootChecks;
  const previousValidations=validations;
  for(let i=0;timers.length&&i<100;i++)await step();
  assert.equal(captures.length,total,"scroll rescan must not duplicate saved revisions");
  if(rowCount<=512){
    assert.equal(digests,previousDigests,"unchanged short rendered text must not be hashed again");
    assert.equal(validations,previousValidations,"exact cached text must not be validated again");
    assert.ok(rootChecks-previousRootChecks<Math.max(16,rowCount/2),"cache hits must not yield or re-query the transcript root per row");
  }else{
    assert.ok(digests-previousDigests<=rowCount-1-512,"saved overflow rows must not evict the hot fingerprint cache");
  }
  const afterRescan=digests;
  // Repeated automatic resume events carry the same preferences. They
  // should not wake an idle, already installed collector.
  receive({type:"startCapture",conversation:id,preferences:{profile:"balanced",background:true}},
    {id:"extension-id"},ack=>assert.equal(ack,true));
  assert.equal(timers.length,0,"unchanged preferences must leave the collector idle");
  rows[0].text="Edited rendered fixture";
  // An enclosing scroll container can expose CSS-virtualized text
  // without mutating any descendant of the transcript root.
  scrolled({target:{contains:node=>node===root}});
  assert.equal(timers.length,1,"enclosing transcript scroller must schedule a sweep");
  for(let i=0;timers.length&&i<100;i++)await step();
  if(rowCount<=512)assert.equal(digests,afterRescan+1,"changed text must receive a fresh digest");
  else assert.ok(digests>afterRescan,"changed text must receive a fresh digest even with a full cache");
  assert.equal(captures.at(-1)[0].text,"Edited rendered fixture");
  const beforeInnerScroll = reads;
  finalRow.text = "Edited after a scroll inside one message";
  scrolled({target:innerScroller});
  for(let i=0;timers.length&&i<100;i++)await step();
  assert.equal(captures.at(-1)[0].text,finalRow.text);
  t.diagnostic(`inner scroll caused ${reads-beforeInnerScroll} rendered reads across ${rowCount} rows`);
  assert.equal(reads-beforeInnerScroll,2,"an inner scroll needs only the owner's two observations");

  const nested = {id:"00000000-0000-4000-a000-000000001000",role:"assistant",text:"Nested row revealed inside the scroller"};
  rows.push(nested);
  innerScroller.firstElementChild = nested;
  innerScroller.querySelector = selector => selector===protocol.messageSelector?nested:null;
  scrolled({target:innerScroller});
  for(let i=0;timers.length&&i<100;i++)await step();
  assert.equal(captures.at(-1)[0].text,nested.text,"an independent nested row remains eligible");

  const beforeInvalid=captures.length;
  rows[0].text="Invalid\0edit";
  scrolled({target:root});
  for(let i=0;timers.length&&i<100;i++)await step();
  assert.equal(captures.length,beforeInvalid,"a cached ID must not allow newly invalid text");
  assert.equal(statuses.at(-1),"limited");
  receive({type:"pauseCapture",conversation:id},{id:"extension-id"},ack=>assert.equal(ack,true));
  assert.equal(removedScroll,true);
});

for(const beforeCallback of [false,true,"wrapper","added-overflow","record-overflow","removed-only","detached-target","detached-target-wrapper","detached-message-target"])test(`a focused region disappearing before its first observation reports possible loss (before callback: ${beforeCallback})`,async()=>{
  let receive,changed,now=0,ownerLookups=0;
  const timers=[],reports=[],captures=[];
  const rows=[{id,role:"user",text:"Initial captured row",nodeType:1}];
  const root={nodeType:1,contains:node=>node===root||rows.includes(node)||node?.parentElement===root};
  const context=runtime({location:{href:url},performance:{now:()=>now},NodeFilter:{SHOW_ELEMENT:1},
    crypto:{subtle:{digest:async(_,data)=>createHash("sha256").update(data).digest()}},
    MutationObserver:class{constructor(fn){changed=fn;}observe(){}disconnect(){}},
    setInterval:()=>1,clearInterval(){},
    setTimeout(fn,delay){const timer={fn,delay};timers.push(timer);return timer;},clearTimeout(timer){if(timer)timer.cancelled=true;},
    document:{body:{},visibilityState:"visible",querySelector:selector=>selector==="main"?root:null,
      createTreeWalker(scope){let i=0;return {currentNode:scope,nextNode(){const next=rows[i++];if(next)this.currentNode=next;return next??null;}};}},
    chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},
      sendMessage:async event=>{if(event.type==="captureCoverage")reports.push(event.gap);if(event.type==="capture")captures.push(...event.messages);return true;}}}});
  context.codexFreeCaptureProtocol={...context.codexFreeCaptureProtocol,
    containingMessage:node=>{ownerLookups++;return rows.includes(node)?node:null;},visibleMessage:node=>{
      assert.ok(rows.includes(node),"never read detached message prose");
      return {...node,element:node};
    }};
  vm.runInContext(source("collector.js"),context);
  receive({type:"startRemembered",conversation:id},{id:"extension-id"},ack=>assert.equal(ack,true));
  const drain=async()=>{for(let i=0;timers.length&&i<30;i++){const timer=timers.shift();if(timer.cancelled)continue;now+=timer.delay;timer.fn();await new Promise(resolve=>setImmediate(resolve));}assert.equal(timers.length,0);};
  await drain();
  assert.deepEqual(reports,[false]);
  ownerLookups=0;
  changed(Array.from({length:64},()=>({type:"characterData",target:rows[0]})));
  assert.equal(ownerLookups,1,"one mutation batch must resolve a repeated owner only once");
  await drain();
  ownerLookups=0;
  const otherText={nodeType:3,parentElement:root};
  changed(Array.from({length:64},(_,i)=>({type:"characterData",target:i%2?otherText:rows[0]})));
  assert.equal(ownerLookups,2,"interleaved records must resolve each current element only once");
  await drain();
  changed([{type:"childList",target:root,addedNodes:[{nodeType:1,matches:()=>false,firstElementChild:null}]}]);
  await drain();
  assert.deepEqual(reports,[false],"irrelevant detached leaves do not imply a gap");
  const lost={id:"10000000-0000-4000-a000-000000000998",role:"assistant",text:"Transient virtual row",nodeType:1,
    matches:selector=>selector===context.codexFreeCaptureProtocol.messageSelector};
  rows.push(lost);
  if(!beforeCallback)changed([{type:"childList",target:root,addedNodes:[lost]}]);
  rows.pop();
  const replacement={...lost,text:"Visible replacement"};
  // The host may remount without another mutation the collector can
  // attribute. Recovery must walk the live root, not the removed node.
  rows.push(replacement);
  if(beforeCallback==="removed-only"){
    // A pending traversal can lose a row before the walker reaches it.
    assert.equal(context.codexFreeHistoryAccess.rescan(id),true);
    changed([{type:"childList",target:root,addedNodes:[],removedNodes:[lost]}]);
  }else if(beforeCallback==="detached-target"){
    changed([{type:"childList",target:{nodeType:1,isConnected:false,matches:()=>false},addedNodes:[lost],removedNodes:[]}]);
  }else if(beforeCallback==="detached-target-wrapper"){
    changed([{type:"childList",target:{nodeType:1,isConnected:false,matches:()=>false},addedNodes:[{nodeType:1,matches:()=>false,firstElementChild:lost}],removedNodes:[]}]);
  }else if(beforeCallback==="detached-message-target"){
    changed([{type:"childList",target:{...lost,isConnected:false},addedNodes:[{nodeType:3}],removedNodes:[]}]);
  }else if(beforeCallback){
    const leaf={nodeType:1,matches:()=>false,firstElementChild:null};
    const record={type:"childList",target:root,addedNodes:[
      beforeCallback==="wrapper"?{nodeType:1,matches:()=>false,firstElementChild:lost}:lost]};
    if(beforeCallback==="added-overflow")record.addedNodes.unshift(...Array(64).fill(leaf));
    changed(beforeCallback==="record-overflow"?
      [...Array(64).fill({type:"childList",target:root,addedNodes:[leaf]}),record]:[record]);
  }
  await drain();
  assert.deepEqual(reports,[false,true],"the queued region was removed before it could be inspected");
  assert.deepEqual(captures.map(m=>m.text),["Initial captured row","Visible replacement"]);
});

for(const phase of ["observe","confirm"])test(`replacement during an asynchronous digest stops the obsolete DOM walk (${phase})`,async()=>{
  let receive,now=0,root,digests=0,replaced=false,detachedReads=0;
  const timers=[],reports=[],captures=[];
  const first={id,role:"user",text:"Initial observed text"};
  const lost={id:"10000000-0000-4000-a000-000000000998",role:"assistant",text:"Obsolete root text"};
  const fresh={...lost,text:"Current rendered replacement"};
  const makeRoot=items=>({items,contains(node){return node===this||items.includes(node);}});
  root=makeRoot([first,lost]);
  const context=runtime({location:{href:url},performance:{now:()=>now},NodeFilter:{SHOW_ELEMENT:1},
    crypto:{subtle:{digest:async(_,data)=>{
      if(++digests===(phase==="observe"?1:3)){
        replaced=true;root=makeRoot([first,fresh]);
      }
      return createHash("sha256").update(data).digest();
    }}},
    MutationObserver:class{observe(){}disconnect(){}},setInterval:()=>1,clearInterval(){},
    setTimeout(fn,delay){const timer={fn,delay};timers.push(timer);return timer;},clearTimeout(timer){if(timer)timer.cancelled=true;},
    document:{body:{},visibilityState:"visible",querySelector:selector=>selector==="main"?root:null,
      createTreeWalker(scope){let i=0;return {currentNode:scope,nextNode(){const next=scope.items[i++];if(next)this.currentNode=next;return next??null;}};}},
    chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},
      sendMessage:async event=>{if(event.type==="captureCoverage")reports.push(event.gap);if(event.type==="capture")captures.push(...event.messages);return true;}}}});
  // Force the confirmation to actually await a fresh digest. The normal
  // short-text fingerprint cache would otherwise return the first hash.
  first.text+="x".repeat(9000);lost.text+="y".repeat(9000);
  context.codexFreeCaptureProtocol={...context.codexFreeCaptureProtocol,
    visibleMessage:node=>{if(!root.contains(node))detachedReads++;return {...node,element:node};}};
  vm.runInContext(source("collector.js"),context);
  receive({type:"startRemembered",conversation:id},{id:"extension-id"},ack=>assert.equal(ack,true));
  for(let i=0;timers.length&&i<60;i++){
    const timer=timers.shift();if(timer.cancelled)continue;now+=timer.delay;timer.fn();
    await new Promise(resolve=>setImmediate(resolve));
  }
  assert.equal(timers.length,0);
  assert.equal(replaced,true);
  assert.equal(detachedReads,0,"never read the retired root after yielding");
  assert.ok(reports.includes(true),"unfinished observation of the old root has uncertain coverage");
  assert.ok(captures.some(m=>m.text===fresh.text),"recovery scans the new root");
  assert.ok(!captures.some(m=>m.text===lost.text));
});

test("a new stream interrupting confirmed assistant delivery reports uncertain coverage",async()=>{
  let receive,changed,now=0,active=false,reads=0;
  const timers=[],reports=[],captures=[];
  const first={id,role:"assistant",text:"Previous completed answer",nodeType:1};
  const rows=[first];
  const root={nodeType:1,contains:node=>node===root||rows.includes(node)};
  const context=runtime({location:{href:url},performance:{now:()=>now},NodeFilter:{SHOW_ELEMENT:1},
    crypto:{subtle:{digest:async(_,data)=>createHash("sha256").update(data).digest()}},
    MutationObserver:class{constructor(fn){changed=fn;}observe(){}disconnect(){}},
    setInterval:()=>1,clearInterval(){},
    setTimeout(fn,delay){const timer={fn,delay};timers.push(timer);return timer;},clearTimeout(timer){if(timer)timer.cancelled=true;},
    document:{body:{},visibilityState:"visible",querySelector:selector=>selector==="main"?root:active&&selector.includes("stop-button")?{}:null,
      createTreeWalker(scope){let i=0;return {currentNode:scope,nextNode(){const next=rows[i++];if(next)this.currentNode=next;return next??null;}};}},
    chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},
      sendMessage:async event=>{if(event.type==="captureCoverage")reports.push(event.gap);if(event.type==="capture")captures.push(...event.messages);return true;}}}});
  context.codexFreeCaptureProtocol={...context.codexFreeCaptureProtocol,
    containingMessage:node=>rows.includes(node)?node:null,visibleMessage:(node,streaming)=>{
      assert.ok(rows.includes(node),"never read removed prose");
      if(streaming&&node.role==="assistant")return null;
      const sample={...node,element:node};
      if(node===first&&++reads===2){active=true;rows.pop();}
      return sample;
    }};
  vm.runInContext(source("collector.js"),context);
  receive({type:"startRemembered",conversation:id},{id:"extension-id"},ack=>assert.equal(ack,true));
  const step=async()=>{const timer=timers.shift();assert.ok(timer);if(timer.cancelled)return;now+=timer.delay;timer.fn();await new Promise(resolve=>setImmediate(resolve));};
  for(let i=0;!active&&i<15;i++)await step();
  assert.equal(active,true);
  assert.deepEqual(captures,[],"do not submit an assistant revision during generation");
  assert.ok(reports.includes(true),"discarded assistant confirmation must report uncertainty");
  active=false;
  rows.push({...first,text:"Fresh visible answer"});
  changed([{type:"childList",target:root,addedNodes:[rows[0]]}]);
  for(let i=0;timers.length&&i<30;i++)await step();
  assert.equal(timers.length,0);
  assert.deepEqual(captures.map(m=>m.text),["Fresh visible answer"]);
});

test("a mounted or edited virtual row is collected without revisiting its loaded prefix", async (t) => {
  let receive, changed, finishBuffered;
  let selectorQueries = 0, watchedAttributes;
  let duringDigest;
  let holdNext = false;
  let reads = 0;
  let now = 0;
  const timers = [];
  const deliveryTimers = [];
  const captures = [];
  const coverageReports=[];
  const walkedScopes=[];
  const rows = Array.from({length: 257}, (_, i) => ({
    id: `10000000-0000-4000-a000-${String(i).padStart(12, "0")}`,
    role: "user", text: `Rendered row ${i}`, nodeType: 1
  }));
  const root = {
    nodeType: 1,
    isConnected: true,
    contains: (node) => node === root || rows.includes(node) || rows.includes(node.parentElement),
    querySelector: (selector) => rows.find((row) => selector.includes(row.id)) ?? null,
  };
  const context = runtime({
    location: {href: url},
    performance: {now: () => now},
    NodeFilter: {SHOW_ELEMENT: 1},
    crypto: {subtle: {digest: async (_, data) => {
      const hash = createHash("sha256").update(data).digest();
      const update = duringDigest;
      duringDigest = undefined;
      update?.();
      return hash;
    }}},
    MutationObserver: class {
      constructor(callback) { changed = callback; }
      observe(_root, options) { watchedAttributes = options.attributeFilter; }
      disconnect() {}
    },
    setInterval() { return 1; }, clearInterval() {}, clearTimeout(timer) { if(typeof timer==="object"&&timer)timer.cancelled=true; },
    setTimeout(fn, delay) { if(delay>=60000){const timer={fn,delay};deliveryTimers.push(timer);return timer;}timers.push({fn, delay}); return 1; },
    document: {body: {}, visibilityState: "visible", querySelector(selector) {
      selectorQueries++;
      return selector === "main" ? root : null;
    },
      createTreeWalker(node) {
        walkedScopes.push(node);
        let i = 0;
        return {currentNode: node, nextNode() {
          let next = rows[i++];
          while (node !== root && next && (next === node || !node.contains?.(next))) next = rows[i++];
          if (next) this.currentNode = next;
          return next ?? null;
        }};
      }},
    chrome: {runtime: {id: "extension-id", onMessage: {addListener: (fn) => { receive = fn; }},
      sendMessage: async (event) => {
        if(event.type==="captureCoverage")coverageReports.push(event.gap);
        if (event.type === "capture") {
          captures.push(...event.messages);
          if (holdNext) {
            holdNext = false;
            return new Promise((resolve) => { finishBuffered = resolve; });
          }
        }
        return true;
      }}}
  });
  let nestedOwner, outerOwner;
  context.codexFreeCaptureProtocol = {...context.codexFreeCaptureProtocol,
    containingMessage: (node) => node?.wrapper ? node.parentElement : rows.includes(node) ? node : null,
    messageMarker: node => node===nestedOwner||node===outerOwner ? {layout:"timeline",role:node.role,id:node.id}:null,
    visibleMessage: (node) => {
      if (node.wrapper || node.parentElement?.masked) return null;
      reads++;
      return node===nestedOwner?null:{...node, element: node};
    }};
  vm.runInContext(source("collector.js"), context);
  receive({type: "startRemembered", conversation: id}, {id: "extension-id"}, (ack) => assert.equal(ack, true));
  async function step() {
    const timer = timers.shift();
    now += timer.delay;
    timer.fn();
    await new Promise((resolve) => setImmediate(resolve));
  }
  async function drain() {
    for (let i = 0; timers.length && i < 100; i++) {
      await step();
    }
    assert.equal(timers.length, 0);
  }
  await drain();
  assert.equal(captures.length, 257);
  assert.deepEqual(coverageReports,[false],"only one initial coverage report");
  const historyAccess = context.codexFreeHistoryAccess;
  const initialTraversal = historyAccess.inspect(id).lastFullSweepStartedAt;
  assert.equal(initialTraversal, 0);

  const tail = rows.at(-1);
  tail.text = "Edited rendered tail";
  const editedFrom = reads;
  const textEdit = {type:"characterData", target:{nodeType:3, parentElement:tail}};
  const beforeTextEdits = selectorQueries;
  for (let i=0;i<128;i++) changed([textEdit]);
  const textQueryCount = selectorQueries - beforeTextEdits;
  t.diagnostic(`${textQueryCount} document selector queries for 128 text-only observer callbacks`);
  assert.equal(textQueryCount,0,"text-only edits must reuse the selected root and streaming state");
  assert.ok(watchedAttributes.includes("data-chatgpt-composer"),"watch every attribute that can change streaming detection");
  changed([textEdit,{type:"attributes",attributeName:"data-chatgpt-composer",target:{nodeType:1}}]);
  assert.ok(selectorQueries>beforeTextEdits,"structural selector changes must still revalidate from the document");
  const editDelay = timers[0]?.delay;
  await drain();
  assert.equal(captures.at(-1).text, tail.text);
  assert.ok(reads - editedFrom <= 2, `tail edit caused ${reads - editedFrom} rendered reads`);
  assert.ok(editDelay <= 16);
  assert.equal(historyAccess.inspect(id).lastFullSweepStartedAt, initialTraversal,
    "a completed targeted pass does not certify the entire viewport");

  // The actual prose may be inside a duplicate timeline wrapper that
  // is deliberately suppressed by visibleMessage. A mutation there
  // must revisit its canonical outer message instead.
  outerOwner=tail;
  nestedOwner={...tail,parentElement:tail};
  rows.push(nestedOwner);
  tail.text="Edited nested timeline prose";
  const nestedFrom=reads;
  changed([{type:"characterData",target:nestedOwner}]);
  await drain();
  assert.equal(captures.at(-1).text,tail.text);
  assert.ok(reads-nestedFrom<=2);
  rows.pop();

  const mounted = {...tail, id: "10000000-0000-4000-a000-000000000257", text: "Mounted after scrolling"};
  rows.push(mounted);
  const mountedFrom = reads;
  changed([{type: "childList", target: root, addedNodes: [mounted]}]);
  await drain();
  assert.equal(captures.at(-1).text, mounted.text);
  assert.ok(reads - mountedFrom <= 2, `new mount caused ${reads - mountedFrom} rendered reads`);

  const group = {...mounted, id:"10000000-0000-4000-a000-000000000272", text:"Outer rendered row"};
  const nestedMount = {...mounted, id:"10000000-0000-4000-a000-000000000273", text:"Nested rendered row", parentElement:group};
  group.contains = node => node === group || node.parentElement === group;
  group.querySelector = () => nestedMount;
  rows.push(group, nestedMount);
  const groupFrom = reads;
  changed([{type:"childList",target:root,addedNodes:[group]}]);
  await drain();
  assert.deepEqual(captures.slice(-2).map(m=>m.text),[group.text,nestedMount.text]);
  assert.equal(reads - groupFrom,4,"both mounted rows need two observations, with no prefix rescan");

  const wrapper = {wrapper:true,nodeType:1,parentElement:group};
  const lateNested = {...nestedMount, id:"10000000-0000-4000-a000-000000000274", text:"Later nested row",parentElement:wrapper};
  wrapper.querySelector = () => lateNested;
  wrapper.contains = node => node === wrapper || node.parentElement === wrapper;
  rows.push(wrapper,lateNested);
  const lateFrom = reads;
  changed([{type:"childList",target:group,addedNodes:[wrapper]}]);
  await drain();
  assert.equal(captures.at(-1).text,lateNested.text);
  assert.equal(reads - lateFrom,3,"opening a nested row should revisit only its owner and itself");
  t.diagnostic(`captured 3 newly rendered rows with ${reads - groupFrom} reads and no prefix rescan`);

  for(const [index,attributeName] of ["hidden","aria-hidden","inert"].entries()){
    const scope={wrapper:true,masked:true,nodeType:1,parentElement:group};
    const nested={...nestedMount,id:`10000000-0000-4000-a000-00000000028${index}`,
      text:`Independently rendered row revealed by ${attributeName}`,parentElement:scope};
    scope.firstElementChild=nested;
    scope.closest=selector=>scope.masked&&selector.includes(`[${attributeName}`)?scope:null;
    scope.querySelector=()=>nested;
    scope.contains=node=>node===scope||node===nested;
    rows.push(scope,nested);
    changed([{type:"childList",target:group,addedNodes:[scope]}]);
    await drain();
    assert.ok(!captures.some(message=>message.text===nested.text),"masked nested text is excluded");
    const mutation={type:"attributes",target:scope,attributeName};
    const walksBefore=walkedScopes.length;
    changed([mutation]);
    await drain();
    assert.equal(walkedScopes.length,walksBefore,"a still-masked subtree needs no walk");
    const revealFrom=reads;
    scope.masked=false;
    changed([mutation,mutation]);
    await drain();
    assert.equal(captures.at(-1).text,nested.text,"an attribute-only reveal must reach the nested message");
    assert.equal(reads-revealFrom,3,"only the existing owner and the two nested stability observations are needed");
    assert.deepEqual(walkedScopes.slice(walksBefore),[scope],"coalesce the reveal without walking the transcript root");
  }
  t.diagnostic("saved all three attribute-only reveals without revisiting 257 acknowledged rows");

  for (const [index, attributeName] of ["class", "style"].entries()) {
    const scope={wrapper:true,masked:true,nodeType:1,parentElement:group};
    const nested={...nestedMount,id:`10000000-0000-4000-a000-00000000029${index}`,
      text:`CSS-only reveal via ${attributeName}`,parentElement:scope};
    scope.firstElementChild=nested;
    scope.closest=()=>null; // CSS visibility is independent of explicit masks.
    let anchorQueries=0;
    scope.querySelector=selector=>{
      assert.equal(selector,context.codexFreeCaptureProtocol.messageSelector);
      anchorQueries++;
      return nested;
    };
    scope.contains=node=>node===scope||node===nested;
    rows.push(scope,nested);
    changed([{type:"childList",target:group,addedNodes:[scope]}]);
    await drain();
    assert.ok(!captures.some(message=>message.text===nested.text));
    const mutation={type:"attributes",target:scope,attributeName};
    changed([mutation]);
    await drain();
    assert.ok(!captures.some(message=>message.text===nested.text),"CSS-hidden prose remains excluded after a style mutation");
    const walksBefore=walkedScopes.length;
    const readsBefore=reads;
    anchorQueries=0;
    scope.masked=false;
    changed([mutation,mutation]);
    await drain();
    assert.equal(captures.at(-1).text,nested.text,"CSS-only reveal must recover the independent message");
    assert.equal(reads-readsBefore,3,"only the owner and nested stability reads are needed");
    assert.equal(anchorQueries,1,"duplicate CSS changes reuse the queued subtree");
    assert.deepEqual(walkedScopes.slice(walksBefore),[scope]);
  }
  let decorativeQueries=0;
  const decoration={wrapper:true,nodeType:1,parentElement:group,firstElementChild:{},
    querySelector:()=>{decorativeQueries++;return null;}};
  rows.push(decoration);
  const decorationWalks=walkedScopes.length;
  changed([{type:"attributes",target:decoration,attributeName:"class"},
    {type:"attributes",target:decoration,attributeName:"style"}]);
  await drain();
  assert.equal(walkedScopes.length,decorationWalks,"ordinary decorative changes need no subtree walk");
  assert.equal(decorativeQueries,1,"coalesce repeated negative CSS anchor checks");
  t.diagnostic("recovered CSS-only reveals without walking the acknowledged prefix");

  const overlap = {wrapper:true, nodeType:1};
  const overlappingRows = Array.from({length:8}, (_, i) => ({
    ...mounted, id:`10000000-0000-4000-a000-00000000031${i}`, text:`Stable overlapping row ${i}`,
    parentElement:overlap
  }));
  overlap.contains = node => node === overlap || overlappingRows.includes(node);
  overlap.firstElementChild = overlappingRows[0];
  overlap.querySelector = () => overlappingRows[0];
  rows.push(overlap,...overlappingRows);
  changed([{type:"childList",target:root,addedNodes:[overlap]}]);
  await drain();
  const sameTaskFrom = reads;
  const overlapFrom = captures.length;
  const subtreeChange = {type:"attributes",attributeName:"class",target:overlap};
  changed([subtreeChange,...overlappingRows.map(target=>({type:"characterData",target}))]);
  await drain();
  t.diagnostic(`overlapping stable subtree and direct mutations caused ${reads - sameTaskFrom} rendered reads for eight rows`);
  assert.equal(reads - sameTaskFrom,8);
  assert.equal(captures.length,overlapFrom);

  const editedOverlap = overlappingRows[0];
  editedOverlap.text="Pre-digest revision of overlapping row";
  duringDigest = () => { editedOverlap.text="Revised while digest was pending"; };
  const yieldedFrom = reads;
  changed([subtreeChange,{type:"characterData",target:editedOverlap}]);
  await step();
  assert.equal(reads - yieldedFrom,9,"a digest await must allow a fresh read of the same row");
  assert.equal(captures.length,overlapFrom,"the edit still needs delayed confirmation");
  await drain();
  assert.deepEqual(captures.slice(overlapFrom).map(({text})=>text),[editedOverlap.text]);

  const recycled = {...mounted, id: "10000000-0000-4000-a000-000000000258", text: "Survives a virtual remount"};
  rows.push(recycled);
  changed([{type: "childList", target: root, addedNodes: [recycled]}]);
  await step();
  assert.equal(timers[0].delay, 1500, "remounted text must still receive two observations");
  rows[rows.length - 1] = {...recycled};
  await drain();
  assert.equal(captures.at(-1).text, recycled.text);

  const displaced = {...mounted, id: "10000000-0000-4000-a000-000000000399", text: "Rendered remount beyond a parked clone"};
  rows.push(displaced);
  changed([{type:"childList",target:root,addedNodes:[displaced]}]);
  await step();
  assert.equal(timers[0].delay,1500);
  const mask = {wrapper:true, masked:true, nodeType:1};
  const parked = {...displaced, text:"Hidden parked copy", parentElement:mask,
    closest:selector=>selector.includes("[hidden]")?mask:null};
  const separators = Array.from({length:40}, ()=>({wrapper:true,nodeType:1}));
  const visible = {...displaced};
  rows.splice(rows.length-1,1,mask,parked,...separators,visible);
  const query = root.querySelector;
  let lookups = 0, nearby = 0;
  root.querySelector = selector => {
    if (!selector.includes(displaced.id)) return query(selector);
    lookups++;
    if (!selector.startsWith("[data-message-author-role=")) return null;
    return selector.includes(":not(") ? visible : parked;
  };
  root.ownerDocument = {createTreeWalker:()=>({root,currentNode:root,
    nextSibling(){
      this.currentNode = separators[0];
      nearby++;
      return this.currentNode;
    },
    nextNode(){
      this.currentNode = rows[rows.indexOf(this.currentNode)+1];
      nearby++;
      return this.currentNode;
    }
  })};
  const remountFrom = captures.length;
  await drain();
  t.diagnostic(`parked clone recovery used ${lookups} targeted lookups and ${nearby} nearby visits`);
  assert.deepEqual(captures.slice(remountFrom).map(({text})=>text),[displaced.text]);
  assert.equal(lookups,2);
  assert.equal(nearby,0);
  assert.deepEqual(coverageReports,[false],"a confirmed remount leaves no coverage gap");
  root.querySelector = query;
  delete root.ownerDocument;

  const disappeared={...mounted,id:"10000000-0000-4000-a000-000000000270",text:"Unconfirmed virtual row"};
  rows.push(disappeared);
  changed([{type:"childList",target:root,addedNodes:[disappeared]}]);
  await step();
  rows.pop();
  await drain();
  assert.ok(!captures.some(({text})=>text===disappeared.text),"unconfirmed text must not be saved");
  assert.deepEqual(coverageReports,[false,true],"first gap upgrades durable coverage without repeated normal reports");
  assert.equal(historyAccess.inspect(id).lastFullSweepStartedAt, undefined,
    "a later known coverage gap invalidates the reusable traversal");
  receive({type:"captureState",conversation:id},{id:"extension-id"},state=>{
    assert.equal(state.diagnostics.unconfirmed,1);
    assert.equal(state.state,"limited","lost confirmation must be reported as a coverage gap");
  });

  const review = {...mounted, id: "10000000-0000-4000-a000-000000000259", text: "Recheck during acknowledgment"};
  holdNext = true;
  rows.push(review);
  changed([{type: "childList", target: root, addedNodes: [review]}]);
  await drain();
  assert.equal(captures.at(-1).text, review.text);
  receive({type: "recheckCapture", conversation: id}, {id: "extension-id"}, (ack) => assert.equal(ack, true));
  finishBuffered("buffered");
  await new Promise((resolve) => setImmediate(resolve));
  await drain();
  const deliveries = captures.filter(({text}) => text === review.text);
  assert.equal(deliveries.length, 2, "late buffered acknowledgment must not defeat explicit recheck");
  assert.equal(deliveries[0].message_id, deliveries[1].message_id);

  const editing = {...mounted, id: "10000000-0000-4000-a000-000000000260", text: "Unsettled edit"};
  rows.push(editing);
  const editingFrom = reads;
  const deliveriesBeforeEdit = captures.length;
  changed([{type: "childList", target: root, addedNodes: [editing]}]);
  await step();
  editing.text = "Final rendered edit";
  await step();
  const finalFirstObservedAt = now;
  assert.equal(captures.length, deliveriesBeforeEdit, "a changed snapshot is never a stable confirmation");
  assert.ok(timers[0].delay >= 1500);
  await drain();
  assert.equal(captures.at(-1).text, editing.text);
  assert.ok(now - finalFirstObservedAt >= 1500);
  assert.equal(reads - editingFrom, 3, `an unstable row caused ${reads - editingFrom} rendered reads`);

  const primary = {...editing, id: "10000000-0000-4000-a000-000000000271", text: "Stable mounted duplicate"};
  const duplicate = {...primary};
  rows.push(primary, duplicate);
  const duplicateFrom = reads;
  const capturesBeforeDuplicate = captures.length;
  changed([{type:"childList",target:root,addedNodes:[primary,duplicate]}]);
  await step();
  const duplicateObservedAt = now;
  primary.text = "Rendered edit alongside the old stable copy";
  await step();
  const editObservedAt = now;
  assert.ok(now - duplicateObservedAt >= 1500);
  assert.deepEqual(captures.slice(capturesBeforeDuplicate).map(({text}) => text), [duplicate.text],
    "the unchanged visible copy confirms the older revision even when the primary copy has changed");
  await drain();
  assert.ok(now - editObservedAt >= 1500);
  assert.deepEqual(captures.slice(capturesBeforeDuplicate).map(({text}) => text), [duplicate.text, primary.text]);
  assert.equal(reads - duplicateFrom, 5, "alternate confirmation stays local to the two rendered copies");
  t.diagnostic(`saved both visible revisions with ${reads - duplicateFrom} rendered reads`);

  const stalled={...editing,id:"10000000-0000-4000-a000-000000000261",text:"Stalled delivery fixture"};
  holdNext=true;rows.push(stalled);changed([{type:"childList",target:root,addedNodes:[stalled]}]);
  await drain();
  const expired=deliveryTimers.findLast(t=>!t.cancelled);
  assert.ok(expired,"a pending delivery must have a bounded acknowledgement deadline");
  const oldReply=finishBuffered;now+=expired.delay;expired.fn();await new Promise(resolve=>setImmediate(resolve));
  await drain();
  const retries=captures.filter(m=>m.text===stalled.text);
  assert.equal(retries.length,2);assert.equal(retries[0].message_id,retries[1].message_id);
  oldReply("buffered");await new Promise(resolve=>setImmediate(resolve));
  receive({type:"captureState",conversation:id},{id:"extension-id"},state=>{
    assert.equal(state.diagnostics.failure,null);assert.notEqual(state.state,"buffered","expired reply must not overwrite newer success");
  });
  const exhausted={...stalled,id:"10000000-0000-4000-a000-000000000262",text:"Exhausted delivery fixture"};
  holdNext=true;rows.push(exhausted);changed([{type:"childList",target:root,addedNodes:[exhausted]}]);
  await drain();
  for(let attempt=0;attempt<4;attempt++){
    const timer=deliveryTimers.findLast(t=>!t.cancelled);assert.ok(timer);
    holdNext=attempt<3;now+=timer.delay;timer.fn();await new Promise(resolve=>setImmediate(resolve));await drain();
  }
  assert.equal(captures.filter(m=>m.text===exhausted.text).length,4,"four stalled deliveries must stop automatic attempts");
  receive({type:"captureState",conversation:id},{id:"extension-id"},state=>assert.equal(state.diagnostics.deliveryUnacknowledged,true));
  receive({type:"recheckCapture",conversation:id},{id:"extension-id"},ack=>assert.equal(ack,true));
  await drain();
  assert.equal(captures.filter(m=>m.text===exhausted.text).length,5);
  receive({type:"captureState",conversation:id},{id:"extension-id"},state=>assert.equal(state.diagnostics.deliveryUnacknowledged,false));
});

for (const {padding, hiddenChildren, attachedEdit} of [{padding:1}, {padding:1,attachedEdit:true},
  {padding:80,hiddenChildren:true}, {padding:80}]) {
  test(`same-layout remount recovery stays local (${attachedEdit ? "attached edit" :
    `intervening ${hiddenChildren ? "hidden" : "ordinary"} nodes: ${padding}`})`, async (t) => {
    let receive, now = 0, reads = 0, walks = 0, lookupVisits = 0;
    const timers = [], captures = [], coverage = [];
    const text = "Stable visible message across a renderer remount";
    const makeRow = hidden => {
      const element = {text, dataset:{messageAuthorRole:"user",messageId:id},
        matches: selector => selector === "[data-message-author-role]" ||
          (selector.includes('[data-message-author-role="user"]') && selector.includes(id)),
        closest: selector => hidden && selector.includes("[hidden]") ? element : null,
        checkVisibility: () => !hidden,
        querySelector: () => null, querySelectorAll: () => [],
        get innerText() { assert.equal(hidden,false,"never read the masked placeholder"); reads++; return element.text; },
        ownerDocument:document
      };
      return element;
    };
    let rows;
    const root = {
      contains: node => node === root || rows.includes(node),
      querySelector: selector => rows.find(node => node.matches(selector)) ?? null,
      get ownerDocument() { return document; }
    };
    const document = {body:{}, visibilityState:"visible", querySelector:selector=>selector==="main"?root:null,
      createTreeWalker(scope, show) {
        if (show === 4) {
          let done = false;
          return {nextNode: () => done ? null : (done = true, {length:text.length})};
        }
        const lookup = ++walks > 1;
        function move(next) {
          if (next) {
            walker.currentNode = next;
            if (lookup) lookupVisits++;
          }
          return next ?? null;
        }
        const walker = {root:scope,currentNode:scope,
          nextNode() { return move(rows[rows.indexOf(this.currentNode) + 1]); },
          nextSibling() {
            const parent = this.currentNode.parentElement;
            return move(rows.slice(rows.indexOf(this.currentNode) + 1).find(row => row.parentElement === parent));
          },
          parentNode() {
            this.currentNode = this.currentNode.parentElement;
            return this.currentNode;
          }
        };
        return walker;
      }
    };
    rows = [makeRow(false)];
    const context = runtime({location:{href:url}, performance:{now:()=>now}, document, NodeFilter:{SHOW_ELEMENT:1,SHOW_TEXT:4},
      crypto:{subtle:{digest:async (_,data)=>createHash("sha256").update(data).digest()}},
      MutationObserver:class { observe() {} disconnect() {} },
      setInterval:()=>1,clearInterval(){},clearTimeout(){},
      setTimeout(fn,delay){timers.push({fn,delay});return timers.length;},
      chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},
        sendMessage:async message=>{
          if(message.type==="capture")captures.push(...message.messages);
          if(message.type==="captureCoverage")coverage.push(message.gap);
          return true;
        }}}
    });
    vm.runInContext(source("collector.js"),context);
    receive({type:"startRemembered",conversation:id},{id:"extension-id"},ack=>assert.equal(ack,true));
    async function step() {
      const timer = timers.shift();
      now += timer.delay;
      timer.fn();
      await new Promise(resolve=>setImmediate(resolve));
    }
    await step();
    assert.equal(reads,1);
    assert.equal(captures.length,0);
    assert.ok(timers[0].delay>=1500);
    const placeholder = Object.assign(attachedEdit ? rows[0] : makeRow(true), {parentElement:root});
    if (attachedEdit) placeholder.text = "Edited copy observed while the original is remounting";
    const between = Array.from({length:padding}, () => ({matches:()=>false,parentElement:hiddenChildren?placeholder:root}));
    rows = [placeholder, ...between, Object.assign(makeRow(false),{parentElement:root})];
    await step();
    t.diagnostic(`rendered reads ${reads}, additional element visits ${lookupVisits}`);
    if (padding === 1 || hiddenChildren) {
      const revision = await context.codexFreeCaptureProtocol.revision(id,"user",text);
      assert.deepEqual(captures.map(message=>message.message_id),[revision]);
      assert.equal(reads,attachedEdit ? 3 : 2);
      assert.equal(lookupVisits,hiddenChildren ? 1 : 2);
      if (attachedEdit) {
        assert.deepEqual(coverage,[],"the edit must stabilize before the sweep can finish");
        assert.ok(timers[0].delay>=1500);
        await step();
        assert.deepEqual(captures.map(message=>message.text),[text,placeholder.text]);
      }
      assert.deepEqual(coverage,[false]);
    } else {
      assert.deepEqual(captures,[]);
      assert.deepEqual(coverage,[true]);
      assert.equal(reads,1);
      assert.equal(lookupVisits,32);
    }
  });
}

for (const {mode,overflowBytes,retry,revoked,keepMounted} of [
  {mode:"ordinary frame overflow",overflowBytes:420*1024},
  {mode:"extended singleton after a rejection",overflowBytes:1150*1024,retry:true},
  {mode:"revocation",overflowBytes:420*1024,revoked:true},
  {mode:"still rendered",overflowBytes:420*1024,keepMounted:true}
]) {
  test(`confirmed overflow keeps its stability and delivery order (${mode})`, async (t) => {
    let receive, now=0, finishFirst;
    const timers=[], deliveries=[], reads=new Map();
    const first={id,role:"user",text:"a".repeat(400*1024)};
    const second={id:"10000000-0000-4000-a000-000000000010",role:"user",text:"b".repeat(overflowBytes)};
    const rows=[first,second];
    const root={contains:node=>node===root||rows.includes(node)};
    const context=runtime({location:{href:url},performance:{now:()=>now},NodeFilter:{SHOW_ELEMENT:1},
      crypto:{subtle:{digest:async(_,data)=>createHash("sha256").update(data).digest()}},
      MutationObserver:class { observe() {} disconnect() {} },
      setInterval:()=>1,clearInterval(){},
      setTimeout(fn,delay){const timer={fn,at:now+delay};timers.push(timer);return timer;},
      clearTimeout(timer){if(timer)timer.cancelled=true;},
      document:{body:{},querySelector:selector=>selector==="main"?root:null,createTreeWalker(){
        let index=0;
        return {currentNode:root,nextNode(){const next=rows[index++];if(next)this.currentNode=next;return next??null;}};
      }},
      chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},
        sendMessage:async message=>{
          if(message.type!=="capture")return true;
          deliveries.push([...message.messages]);
          if(deliveries.length===1)return new Promise(resolve=>{finishFirst=resolve;});
          return true;
        }}}
    });
    context.codexFreeCaptureProtocol={...context.codexFreeCaptureProtocol,visibleMessage(row){
      assert.ok(rows.includes(row),"detached text must never be read");
      reads.set(row,(reads.get(row)??0)+1);
      return {...row,element:row};
    }};
    vm.runInContext(source("collector.js"),context);
    const send=type=>receive({type,conversation:id},{id:"extension-id"},ack=>assert.equal(ack,true));
    const tick=()=>new Promise(resolve=>setImmediate(resolve));
    async function step() {
      timers.sort((a,b)=>a.at-b.at);
      while(timers[0]?.cancelled)timers.shift();
      const timer=timers.shift();
      if(!timer)return false;
      now=timer.at;timer.fn();await tick();return true;
    }
    send("startRemembered");
    await step();await step();
    assert.deepEqual([...reads.values()],[2,2],"both rows already passed stability before first delivery");
    assert.deepEqual(deliveries.map(batch=>batch.map(message=>message.text.length)),[[first.text.length]]);
    if(!keepMounted)rows.pop();
    if(revoked)send("revokeRemembered");
    finishFirst(!retry);
    await tick();
    for(let i=0;i<10&&await step();i++){}
    const submitted=deliveries.flatMap(batch=>batch.map(message=>message.text.length));
    assert.deepEqual(submitted,revoked?[first.text.length]:retry?
      [first.text.length,first.text.length,second.text.length]:[first.text.length,second.text.length]);
    assert.equal(reads.get(second),2);
    t.diagnostic(`submitted ${submitted.length} ordered frames with ${reads.get(second)} reads of the overflow row`);
  });
}

for (const repeated of [false, true]) test(`collector overlaps bounded stability waits (repeated text: ${repeated})`, async (t) => {
  let receive, now = 0, digests = 0;
  const timers = [];
  const deliveries = [];
  const observed = new Map();
  const rows = Array.from({length: 64}, (_, i) => ({
    id: `20000000-0000-4000-a000-${String(i).padStart(12, "0")}`,
    role: repeated && (i & 4) ? "assistant" : "user",
    text: `Stable loaded row ${repeated ? i % 4 : i}`,
  }));
  const root = {contains: (node) => node === root || rows.includes(node)};
  const context = runtime({
    location: {href: url}, performance: {now: () => now}, NodeFilter: {SHOW_ELEMENT: 1},
    crypto: {subtle: {digest: async (_, data) => { digests++; return createHash("sha256").update(data).digest(); }}},
    MutationObserver: class { observe() {} disconnect() {} },
    setInterval() { return 1; }, clearInterval() {},
    setTimeout(fn, delay) { const timer = {fn, at: now + delay}; timers.push(timer); return timer; },
    clearTimeout(timer) { if (timer) timer.cancelled = true; },
    document: {body: {}, querySelector: (selector) => selector === "main" ? root : null,
      createTreeWalker() {
        let i = 0;
        return {currentNode: root, nextNode() {
          const next = rows[i++];
          if (next) this.currentNode = next;
          return next ?? null;
        }};
      }},
    chrome: {runtime: {id: "extension-id", onMessage: {addListener: (fn) => { receive = fn; }},
      sendMessage: async ({type, messages}) => {
        if (type === "capture") deliveries.push({at: now, messages});
        return true;
      }}}
  });
  context.codexFreeCaptureProtocol = {...context.codexFreeCaptureProtocol,
    visibleMessage(row) {
      const times = observed.get(row.id) ?? [];
      times.push(now);
      observed.set(row.id, times);
      return {...row, element: row};
    }};
  vm.runInContext(source("collector.js"), context);
  receive({type: "startCapture", conversation: id}, {id: "extension-id"}, (ack) => assert.equal(ack, true));
  for (let i = 0; timers.length && i < 100; i++) {
    const timer = timers.shift();
    if (timer.cancelled) continue;
    now = timer.at;
    timer.fn();
    await new Promise((resolve) => setImmediate(resolve));
  }
  assert.equal(timers.length, 0);
  assert.deepEqual(deliveries.map(({messages}) => messages.length), [16, 16, 16, 16]);
  const captured = deliveries.flatMap(({messages}) => messages);
  assert.deepEqual(captured.map(({text}) => text), rows.map(({text}) => text));
  assert.deepEqual(captured.map(({message_id}) => message_id), rows.map(({id,role,text}) =>
    id + "-" + createHash("sha256").update(JSON.stringify([role,text])).digest("hex")));
  for (const times of observed.values()) {
    assert.equal(times.length, 2);
    assert.ok(times[1] - times[0] >= 1500, `candidate was confirmed after ${times[1] - times[0]} ms`);
  }
  const submittedAt = deliveries.at(-1).at;
  t.diagnostic(`last of 64 rows submitted at ${submittedAt} ms on the fixture clock`);
  t.diagnostic(`64 independent revisions, ${digests} content digests, ${observed.size * 2} rendered reads`);
  assert.equal(digests, repeated ? 8 : 64);
  assert.ok(submittedAt <= 1600, `last of 64 rows submitted at ${submittedAt} ms`);
});

test("a confirmed wide text is classified once before fitting the unchanged frame", async (t) => {
  let receive,now=0;
  const timers=[],frames=[];
  const text="界".repeat(290_000);
  const row={id,role:"assistant",text};
  const root={contains:node=>node===root||node===row};
  const context=runtime({location:{href:url},performance:{now:()=>now},NodeFilter:{SHOW_ELEMENT:1},
    payloadUnits:text.length,bodyCharReads:0,
    crypto:{subtle:{digest:async(_,data)=>createHash("sha256").update(data).digest()}},
    MutationObserver:class{observe(){}disconnect(){}},setInterval:()=>1,clearInterval(){},clearTimeout(){},
    setTimeout(fn,delay){timers.push({fn,delay});return timers.length;},
    document:{body:{},querySelector:selector=>selector==="main"?root:null,createTreeWalker(){
      let done=false;return {currentNode:root,nextNode(){if(done)return null;done=true;return this.currentNode=row;}};
    }},
    chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},sendMessage:async message=>{
      if(message.type==="capture")frames.push(message.messages);return true;
    }}}
  });
  vm.runInContext(`{
    const charCodeAt = String.prototype.charCodeAt;
    String.prototype.charCodeAt = function(index) {
      if (this.length === payloadUnits) bodyCharReads++;
      return charCodeAt.call(this,index);
    };
  }`,context);
  context.codexFreeCaptureProtocol={...context.codexFreeCaptureProtocol,visibleMessage:node=>({...node,element:node})};
  vm.runInContext(source("collector.js"),context);
  receive({type:"startCapture",conversation:id},{id:"extension-id"},ack=>assert.equal(ack,true));
  for(let i=0;timers.length&&i<16;i++){
    const timer=timers.shift();now+=timer.delay;timer.fn();
    await new Promise(resolve=>setImmediate(resolve));
  }
  assert.equal(timers.length,0);
  assert.equal(frames.length,1);
  assert.equal(frames[0].length,1);
  const message=frames[0][0];
  assert.equal(message.text,text);
  assert.equal(message.message_id,id+"-"+createHash("sha256").update(JSON.stringify([row.role,text])).digest("hex"));
  t.diagnostic(`${context.bodyCharReads} scalar text-unit reads to size and fit one ${Buffer.byteLength(text)}-byte message`);
  assert.ok(context.bodyCharReads<=407145,"fitting must reuse the classified UTF-8 threshold");
});

for(const mode of ["packed","extended"])test(`collector preserves compatible delivery when helper lacks ${mode} support and rechecks after upgrade`,async()=>{
  let receive,now=0,legacy=true;const timers=[],commits=[],reports=[];
  const text="\ufeff🚀"+String.fromCharCode(92,34,10).repeat(mode==="extended"?600000:160000);
  const rows=[{id,role:"assistant",text},{id:"10000000-0000-4000-a000-000000000001",role:"user",text:"Ordinary text"}];
  if(mode==="extended")rows.push({id:"10000000-0000-4000-a000-000000000002",role:"assistant",text:"L".repeat(900000)});
  const diagnostic=mode==="extended"?"extendedUnavailable":"encodingUnavailable";
  const root={contains:node=>node===root||rows.includes(node),querySelector:()=>null};
  const context=runtime({location:{href:url},performance:{now:()=>now},NodeFilter:{SHOW_ELEMENT:1},
    crypto:{subtle:{digest:async(_,data)=>createHash("sha256").update(data).digest()}},MutationObserver:class{observe(){}disconnect(){}},
    setInterval:()=>1,clearInterval(){},clearTimeout(){},setTimeout(fn,delay){timers.push({fn,delay});return 1;},
    document:{body:{},querySelector:selector=>selector==="main"?root:null,createTreeWalker(scope){let i=0;return {currentNode:scope,nextNode(){const next=rows[i++];if(next)this.currentNode=next;return next??null;}};}},
    chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},sendMessage:async event=>{
      if(event.type==="captureCoverage")reports.push(event.gap);
      if(event.type==="capture"){
        if(legacy&&event.messages.some(m=>mode==="extended"?context.codexFreeCaptureProtocol.extendedMessage(m):m.text_b64))
          return mode==="extended"?"extended-unavailable":"encoding-unavailable";
        commits.push(...event.messages);
      }
      return true;
    }}}});
  context.codexFreeCaptureProtocol={...context.codexFreeCaptureProtocol,visibleMessage:row=>({...row,element:row})};
  vm.runInContext(source("collector.js"),context);
  receive({type:"startRemembered",conversation:id},{id:"extension-id"},ack=>assert.equal(ack,true));
  const drain=async()=>{for(let i=0;timers.length&&i<30;i++){const timer=timers.shift();now+=timer.delay;timer.fn();await new Promise(resolve=>setImmediate(resolve));}assert.equal(timers.length,0);};
  await drain();assert.deepEqual(commits.map(m=>m.text),rows.slice(1).map(row=>row.text));assert.deepEqual(reports,[true]);
  receive({type:"captureState",conversation:id},{id:"extension-id"},state=>assert.equal(state.diagnostics[diagnostic],true));
  legacy=false;receive({type:"recheckCapture",conversation:id},{id:"extension-id"},ack=>assert.equal(ack,true));await drain();
  assert.equal(Buffer.from(commits.find(m=>m.text_b64).text_b64,"base64").toString("utf8"),text);
  receive({type:"captureState",conversation:id},{id:"extension-id"},state=>{assert.equal(state.diagnostics[diagnostic],false);assert.equal(state.diagnostics.packedWireAcknowledgements,1);});
});

test("known capture gap is reported before the sweep finishes",async()=>{
  let receive,now=0;const timers=[],reports=[];
  const rows=[{id,role:"user",text:"Unsupported content",limited:true},{id:"10000000-0000-4000-a000-000000000001",role:"assistant",text:"Still stabilizing"}];
  const root={contains:node=>node===root||rows.includes(node),querySelector:()=>null};
  const context=runtime({location:{href:url},performance:{now:()=>now},NodeFilter:{SHOW_ELEMENT:1},
    crypto:{subtle:{digest:async(_,data)=>createHash("sha256").update(data).digest()}},MutationObserver:class{observe(){}disconnect(){}},
    setInterval:()=>1,clearInterval(){},clearTimeout(){},setTimeout(fn,delay){timers.push({fn,delay});return 1;},
    document:{body:{},querySelector:selector=>selector==="main"?root:null,createTreeWalker(scope){let i=0;return {currentNode:scope,nextNode(){const next=rows[i++];if(next)this.currentNode=next;return next??null;}};}},
    chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},sendMessage:async event=>{if(event.type==="captureCoverage")reports.push(event.gap);return true;}}}});
  context.codexFreeCaptureProtocol={...context.codexFreeCaptureProtocol,visibleMessage:row=>({...row,element:row})};
  vm.runInContext(source("collector.js"),context);
  receive({type:"startRemembered",conversation:id},{id:"extension-id"},ack=>assert.equal(ack,true));
  const timer=timers.shift();now+=timer.delay;timer.fn();await new Promise(resolve=>setImmediate(resolve));
  receive({type:"captureState",conversation:id},{id:"extension-id"},state=>assert.equal(state.diagnostics.completedSweeps,0));
  assert.deepEqual(reports,[true]);
});

for(const hide of [false,true])test(`root replacement reports unvisited transcript nodes before discarding the walk (hidden: ${hide})`,async()=>{
  let receive,now=0;const timers=[],reports=[],captures=[],listeners=new Map();
  const rows=Array.from({length:40},(_,i)=>({id:`10000000-0000-4000-a000-${String(i).padStart(12,"0")}`,role:"user",text:`Message ${i}`}));
  const makeRoot=items=>({contains(node){return node===this||items.includes(node);},querySelector:selector=>items.find(row=>selector.includes(row.id))??null,items});
  let root=makeRoot(rows);
  const context=runtime({location:{href:url},performance:{now:()=>now},NodeFilter:{SHOW_ELEMENT:1},
    crypto:{subtle:{digest:async(_,data)=>createHash("sha256").update(data).digest()}},MutationObserver:class{observe(){}disconnect(){}},
    setInterval:()=>1,clearInterval(){},clearTimeout(timer){if(timer)timer.cancelled=true;},setTimeout(fn,delay){const timer={fn,delay};timers.push(timer);return timer;},
    document:{body:{},visibilityState:"visible",addEventListener:(name,fn)=>listeners.set(name,fn),removeEventListener:name=>listeners.delete(name),querySelector:selector=>selector==="main"?root:null,createTreeWalker(scope){let i=0;return {currentNode:scope,nextNode(){const next=scope.items[i++];if(next)this.currentNode=next;return next??null;}};}},
    chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},sendMessage:async event=>{if(event.type==="captureCoverage")reports.push(event.gap);if(event.type==="capture")captures.push(...event.messages);return true;}}}});
  context.codexFreeCaptureProtocol={...context.codexFreeCaptureProtocol,visibleMessage:row=>({...row,element:row})};
  vm.runInContext(source("collector.js"),context);
  receive({type:"startRemembered",conversation:id,preferences:{profile:"balanced",background:false}},{id:"extension-id"},ack=>assert.equal(ack,true));
  const step=async()=>{let timer=timers.shift();while(timer?.cancelled)timer=timers.shift();assert.ok(timer);now+=timer.delay;timer.fn();await new Promise(resolve=>setImmediate(resolve));};
  await step();
  let observed=0;
  receive({type:"captureState",conversation:id},{id:"extension-id"},state=>observed=state.diagnostics.candidates);
  assert.ok(observed>0&&observed<rows.length);
  if(hide){
    context.document.visibilityState="hidden";
    listeners.get("visibilitychange")();
    assert.deepEqual(reports,[true],"coverage gap must be recorded before releasing hidden observation");
  }
  root=makeRoot(rows.slice(0,observed));
  if(hide){
    context.document.visibilityState="visible";
    listeners.get("visibilitychange")();
  }
  await step();
  assert.deepEqual(reports,[true]);
  for(let i=0;timers.length&&i<60;i++)await step();
  assert.equal(captures.length,observed);
  assert.deepEqual(reports,[true]);
});

for(const stage of ["initial","streaming","clean","queued-mutation","callback-before-visibility"])test(`foreground capture preserves uncertainty on pause (stage: ${stage})`,async()=>{
  let receive,changed,now=0;
  let undelivered=[];
  const reports=[],listeners=new Map(),timers=[];
  const row={id,role:"assistant",text:"Pending visible reply"};
  const root={contains:node=>node===root||node===row};
  const doc={body:{},visibilityState:"visible",
    addEventListener:(name,fn)=>listeners.set(name,fn),removeEventListener:name=>listeners.delete(name),
    querySelector(selector){
      assert.equal(this.visibilityState,"visible","hidden observation must not inspect DOM");
      return selector==="main"?root:stage==="streaming"&&selector.includes("stop-button")?{}:null;
    },
    createTreeWalker(){let done=false;return {currentNode:root,nextNode(){if(done)return null;done=true;return this.currentNode=row;}};}};
  const context=runtime({location:{href:url},document:doc,performance:{now:()=>now},NodeFilter:{SHOW_ELEMENT:1},
    crypto:{subtle:{digest:async(_,data)=>createHash("sha256").update(data).digest()}},
    MutationObserver:class{constructor(fn){changed=fn;}observe(){}disconnect(){undelivered=[];}takeRecords(){const out=undelivered;undelivered=[];return out;}},setInterval:()=>1,clearInterval(){},
    setTimeout(fn,delay){const timer={fn,delay};timers.push(timer);return timer;},
    clearTimeout(timer){if(timer)timer.cancelled=true;},
    chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},
      sendMessage:async message=>{if(message.type==="captureCoverage")reports.push(message.gap);return true;}}}});
  context.codexFreeCaptureProtocol={...context.codexFreeCaptureProtocol,visibleMessage:(node,skip)=>skip?null:{...node,element:node}};
  vm.runInContext(source("collector.js"),context);
  receive({type:"startRemembered",conversation:id,preferences:{profile:"balanced",background:false}},{id:"extension-id"},ack=>assert.equal(ack,true));
  const step=async()=>{let timer=timers.shift();while(timer?.cancelled)timer=timers.shift();if(!timer)return false;now+=timer.delay;timer.fn();await new Promise(resolve=>setImmediate(resolve));return true;};
  if(stage==="streaming")await step();
  if(stage==="clean"||stage==="queued-mutation"||stage==="callback-before-visibility")for(let i=0;i<30&&await step();i++){}
  if(stage==="queued-mutation"||stage==="callback-before-visibility"){
    assert.deepEqual(reports,[false]);
    // The observer has not run its callback yet. Only the existence
    // of these pending records may be inspected after visibility loss.
    undelivered=[new Proxy({}, {get(){throw Error("Must not inspect hidden mutation nodes");}})];
  }
  const prior=reports.slice();
  doc.visibilityState="hidden";
  if(stage==="callback-before-visibility"){
    const records=undelivered;undelivered=[];
    changed(records);
  }
  listeners.get("visibilitychange")();
  if(stage==="clean")assert.deepEqual(reports,prior,"idle, completed scan should not report a new gap");
  else assert.equal(reports.at(-1),true);
});

for (const [temporarilyMissing,rejections,stall] of [[false,0,false],[true,0,false],[true,1,false],[true,4,false],[true,1,true],[true,4,true]]) test(`a replaced transcript root retains stable candidate identities (temporarily missing: ${temporarilyMissing}, coverage rejections: ${rejections}, stalled: ${stall})`,async()=>{
  let receive,now=0,reads=0;
  const timers=[],captures=[],reports=[],lateCoverage=[];
  const first={id,role:"user",text:"Root replacement fixture"};
  const second={id:"10000000-0000-4000-a000-000000000001",role:"assistant",text:"Lost during root replacement"};
  let rows=[first,second];
  const makeRoot=items=>({contains(node){return node===this||items.includes(node);},querySelector:selector=>items.find(row=>selector.includes(row.id))??null,items});
  let root=makeRoot(rows);
  const context=runtime({location:{href:url},performance:{now:()=>now},NodeFilter:{SHOW_ELEMENT:1},
    crypto:{subtle:{digest:async(_,data)=>createHash("sha256").update(data).digest()}},
    MutationObserver:class{observe(){}disconnect(){}},setInterval:()=>1,clearInterval(){},clearTimeout(){},
    setTimeout(fn,delay){timers.push({fn,delay});return 1;},
    document:{body:{},querySelector:selector=>selector==="main"?root:null,
      createTreeWalker(scope){let i=0;return {currentNode:scope,nextNode(){const next=scope.items[i++];if(next)this.currentNode=next;return next??null;}};}},
    chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},sendMessage:async event=>{
      if(event.type==="capture")captures.push(...event.messages);
      if(event.type==="captureCoverage"){
        reports.push(event.gap);
        if(reports.length<=rejections)return stall?new Promise(resolve=>lateCoverage.push(resolve)):false;
      }
      return true;
    }}}});
  context.codexFreeCaptureProtocol={...context.codexFreeCaptureProtocol,visibleMessage:row=>{reads++;return {...row,element:row};}};
  vm.runInContext(source("collector.js"),context);
  receive({type:"startRemembered",conversation:id},{id:"extension-id"},ack=>assert.equal(ack,true));
  const step=async()=>{const timer=timers.shift();assert.ok(timer);now+=timer.delay;timer.fn();await new Promise(resolve=>setImmediate(resolve));};
  await step();assert.equal(reads,2);assert.equal(captures.length,0);
  if(temporarilyMissing){
    root=null;context.document.body=null;
    await step();
    assert.equal(captures.length,0);
    context.document.body={};
  }
  rows=[{...first}];root=makeRoot(rows);
  if(temporarilyMissing) receive({type:"recheckCapture",conversation:id},{id:"extension-id"},()=>{});
  for(let i=0;timers.length&&i<30;i++)await step();
  assert.deepEqual(captures.map(m=>m.text),[first.text]);
  assert.deepEqual(reports,Array(Math.min(rejections+1,4)).fill(true),"lost old-root candidate must be a historical gap, even after a transient rejection");
  assert.equal(timers.length,0,"coverage retries must stop after four attempts");
  // A late response to a logically expired request cannot overwrite a
  // newer coverage result or clear the exhausted retry diagnostic.
  for(const resolve of lateCoverage)resolve(true);
  await new Promise(resolve=>setImmediate(resolve));
  receive({type:"captureState",conversation:id},{id:"extension-id"},state=>{
    assert.equal(state.diagnostics.unconfirmed,1);
    assert.equal(state.diagnostics.coverageUnacknowledged,rejections===4);
  });
});

for(const spa of [false,true])for(const stage of ["unscanned","unconfirmed","stable","streaming","queued",...(spa?["queued-cancel"]:[])])test(`automatic page departure preserves confirmed retry and reports gaps (SPA: ${spa}, stage: ${stage})`,async()=>{
  const stable=stage==="stable";
  let queued=[];
  let receive,now=0;const timers=[],reports=[],deliveries=[],listeners=new Map();
  const navListeners=new Map();
  const navigation=spa?{oncurrententrychange:null,addEventListener:(name,fn)=>navListeners.set(name,fn),removeEventListener:name=>navListeners.delete(name)}:undefined;
  const destination="https://chatgpt.com/c/aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
  let row={id,role:"assistant",text:"Unconfirmed before closing tab"};
  const root={contains:node=>node===root||node===row,querySelector:()=>null};
  const context=runtime({location:{href:url},navigation,performance:{now:()=>now},NodeFilter:{SHOW_ELEMENT:1},
    addEventListener:(name,fn)=>listeners.set(name,fn),removeEventListener:name=>listeners.delete(name),
    crypto:{subtle:{digest:async(_,data)=>createHash("sha256").update(data).digest()}},MutationObserver:class{observe(){}disconnect(){queued=[];}takeRecords(){const records=queued;queued=[];return records;}},setInterval:()=>1,clearInterval(){},clearTimeout(timer){if(timer)timer.cancelled=true;},
    setTimeout(fn,delay){const timer={fn,delay};timers.push(timer);return timer;},
    document:{body:{},querySelector:selector=>selector==="main"?root:stage==="streaming"&&selector.includes("stop-button")?{}:null,createTreeWalker(scope){let done=false;return {currentNode:scope,nextNode(){if(done)return null;done=true;return this.currentNode=row;}};}},
    chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},sendMessage:async event=>{if(event.type==="captureCoverage"){reports.push(event);if(stage==="queued-cancel"&&event.gap&&reports.filter(r=>r.gap).length===1)return false;}if(event.type==="capture"){deliveries.push(event);return deliveries.length>1?"buffered":false;}return true;}}}});
  context.codexFreeCaptureProtocol={...context.codexFreeCaptureProtocol,visibleMessage:(node,skipAssistant)=>skipAssistant?null:({...node,element:node})};
  vm.runInContext(source("collector.js"),context);
  const send=(type)=>{let receipt;receive({type,conversation:id},{id:"extension-id"},value=>receipt=value);return receipt;};
  const step=async()=>{let timer=timers.shift();while(timer?.cancelled)timer=timers.shift();assert.ok(timer);now+=timer.delay;timer.fn();await new Promise(resolve=>setImmediate(resolve));};
  send("startRemembered");
  if(stage!=="unscanned")await step();
  assert.equal(send("captureState").diagnostics.candidates,stage==="unscanned"||stage==="streaming"?0:1);
  if(stable){await step();assert.equal(deliveries.length,1);}
  if(stage==="queued"||stage==="queued-cancel"){
    // Finish the first stable observation and its delivery. Only the
    // next undelivered mutation makes the departing page uncertain.
    for(let i=0;timers.some(t=>!t.cancelled)&&i<30;i++)await step();
    assert.equal(reports.at(-1)?.gap,false);
    reports.length=0;deliveries.length=0;
    queued=[new Proxy({}, {get(){throw Error("Do not inspect departing nodes");}})];
    if(stage==="queued-cancel"){
      row={id:"10000000-0000-4000-a000-000000000001",role:"user",text:"New visible message after cancelled navigation"};
      navListeners.get("navigate")?.({destination:{url:destination,sameDocument:true}});
      assert.equal(send("captureState").active,true);
      assert.equal(context.location.href,url);
      for(let i=0;timers.some(t=>!t.cancelled)&&i<30;i++)await step();
      assert.ok(deliveries.some(event=>event.messages.some(m=>m.text===row.text)),"cancelled navigation must rescan after draining queued notifications");
      assert.equal(reports.filter(report=>report.gap===true).length,2,"cancelled navigation must retry rejected coverage");
      return;
    }
  }
  const leave=()=>{
    if(!spa){listeners.get("pagehide")();return;}
    navListeners.get("navigate")?.({destination:{url:url+"?query=1",sameDocument:true}});
    assert.equal(send("captureState").active,true);
    assert.equal(reports.length,0);
    navListeners.get("navigate")?.({destination:{url:destination,sameDocument:true}});
    assert.equal(send("captureState").active,true,"navigation may be cancelled; do not stop early");
    context.location.href=destination;
    navListeners.get("currententrychange")();
    context.location.href=url;
  };
  leave();
  assert.equal(send("captureState").active,false);
  assert.deepEqual(JSON.parse(JSON.stringify(reports)),[{type:"captureCoverage",conversation:id,gap:true}]);
  if(stable){assert.equal(deliveries.length,2);assert.deepEqual(deliveries[1],deliveries[0]);}
  else assert.equal(deliveries.length,0,"unconfirmed messages must never be flushed");
  send("startCapture");await step();
  if(spa){
    navListeners.get("navigate")?.({destination:{url:destination,sameDocument:true}});
    context.location.href=destination;navListeners.get("currententrychange")();context.location.href=url;
  }else listeners.get("pagehide")();
  assert.equal(reports.length,1,"manual mode must not send durable coverage metadata");
});

test("reducing the candidate budget reports lost unconfirmed observations immediately",async()=>{
  let receive,now=0;const timers=[],reports=[],captured=[];
  const rows=Array.from({length:32},(_,i)=>({id:`30000000-0000-4000-a000-${String(i).padStart(12,"0")}`,role:"user",text:`Row ${i}`}));
  const root={contains:node=>node===root||rows.includes(node),querySelector:()=>null};
  const context=runtime({location:{href:url},performance:{now:()=>now},NodeFilter:{SHOW_ELEMENT:1},
    crypto:{subtle:{digest:async(_,data)=>createHash("sha256").update(data).digest()}},MutationObserver:class{observe(){}disconnect(){}},setInterval:()=>1,clearInterval(){},clearTimeout(timer){if(timer)timer.cancelled=true;},
    setTimeout(fn,delay){const timer={fn,delay};timers.push(timer);return timer;},
    document:{body:{},querySelector:selector=>selector==="main"?root:null,createTreeWalker(scope){let i=0;return {currentNode:scope,nextNode(){const next=rows[i++];if(next)this.currentNode=next;return next??null;}};}},
    chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},sendMessage:async event=>{if(event.type==="captureCoverage")reports.push(event.gap);if(event.type==="capture")captured.push(...event.messages);return true;}}}});
  context.codexFreeCaptureProtocol={...context.codexFreeCaptureProtocol,visibleMessage:row=>({...row,element:row})};
  vm.runInContext(source("collector.js"),context);
  const send=(type,extra={})=>{let receipt;receive({type,conversation:id,...extra},{id:"extension-id"},value=>receipt=value);return receipt;};
  send("startRemembered");for(let i=0;i<2;i++){let timer=timers.shift();while(timer?.cancelled)timer=timers.shift();assert.ok(timer);now+=timer.delay;timer.fn();await new Promise(resolve=>setImmediate(resolve));}
  assert.equal(send("captureState").diagnostics.candidates,32);assert.equal(captured.length,0);
  send("capturePreferences",{preferences:{profile:"low-impact",background:true}});
  await new Promise(resolve=>setImmediate(resolve));
  assert.deepEqual(reports,[true]);assert.equal(send("captureState").diagnostics.unconfirmed,16);
});

test("live collector preferences bound low-impact work and preserve delivery while hidden", async () => {
  let receive, changed, now=0, walked=0, reads=0, watching=false;
  const timers=[], deliveries=[], listeners=new Map();
  const rows=Array.from({length:40},(_,i)=>({
    id:`30000000-0000-4000-a000-${String(i).padStart(12,"0")}`,role:"user",text:`Fixture row ${i}`
  }));
  const nodes=[...Array.from({length:140},()=>({})),...rows];
  const root={contains:node=>node===root||nodes.includes(node)};
  const document={
    body:{},visibilityState:"hidden",
    addEventListener:(event,fn)=>listeners.set(event,fn),removeEventListener:event=>listeners.delete(event),
    querySelector(selector){
      assert.equal(this.visibilityState,"visible","hidden mode must not query the DOM");
      return selector==="main"?root:null;
    },
    createTreeWalker(){
      let i=0;
      return {currentNode:root,nextNode(){
        walked++;
        const node=nodes[i++];
        if(node)this.currentNode=node;
        return node??null;
      }};
    }
  };
  const context=runtime({
    document,location:{href:url},performance:{now:()=>now},NodeFilter:{SHOW_ELEMENT:1},
    crypto:{subtle:{digest:async(_,data)=>createHash("sha256").update(data).digest()}},
    MutationObserver:class{
      constructor(fn){changed=fn;}
      observe(){watching=true;}
      disconnect(){watching=false;}
    },
    setInterval(){return 1;},clearInterval(){},
    setTimeout(fn,delay){const timer={fn,at:now+delay};timers.push(timer);return timer;},
    clearTimeout(timer){if(timer)timer.cancelled=true;},
    chrome:{runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},
      sendMessage:async({type,messages})=>{
        if(type!=="capture")return true;
        deliveries.push({at:now,messages});
        return deliveries.length!==1;
      }}}
  });
  context.codexFreeCaptureProtocol={...context.codexFreeCaptureProtocol,visibleMessage(node){
    if(!node.id)return null;
    reads++;
    return {...node,element:node};
  }};
  vm.runInContext(source("collector.js"),context);
  function message(type,preferences){
    let reply;
    receive({type,conversation:id,preferences},{id:"extension-id"},value=>{reply=value;});
    return reply;
  }
  function nextTimer(){
    while(timers[0]?.cancelled)timers.shift();
    return timers[0];
  }
  async function step(){
    const timer=nextTimer();
    assert.ok(timer);
    timers.shift();
    now=timer.at;
    timer.fn();
    await new Promise(resolve=>setImmediate(resolve));
  }
  function visibility(visible){
    document.visibilityState=visible?"visible":"hidden";
    listeners.get("visibilitychange")();
  }
  const low={profile:"low-impact",background:false};
  assert.equal(message("capturePreferences",low),false);
  assert.equal(message("startCapture",low),true);
  assert.equal(watching,false);
  assert.equal(nextTimer(),undefined);
  visibility(true);
  await step();
  assert.equal(watching,true);
  assert.equal(walked,128);
  await step();
  assert.equal(reads,16);
  assert.equal(nextTimer().at-now,1500);
  assert.equal(message("capturePreferences",{profile:"balanced",background:false}),true);
  await step();
  assert.equal(reads,32,"balanced mode can stage another window during stability");
  while(!deliveries.length)await step();
  const retry=nextTimer();
  const readsBeforeHide=reads;
  const missesBeforeHide=message("captureState").diagnostics.fingerprintMisses;
  visibility(false);
  assert.equal(watching,false);
  assert.equal(nextTimer(),retry);
  changed([{type:"childList",target:root,addedNodes:rows}]);
  await step();
  assert.equal(deliveries.length,2);
  assert.equal(deliveries[1].at-deliveries[0].at,1500);
  assert.deepEqual(deliveries[1].messages,deliveries[0].messages);
  assert.equal(reads,readsBeforeHide);
  assert.equal(nextTimer(),undefined);
  nodes.push({id:"30000000-0000-4000-a000-000000000040",role:"user",text:"Mounted during visibility pause"});
  visibility(true);
  for(let i=0;nextTimer()&&i<30;i++)await step();
  assert.equal(new Set(deliveries.flatMap(({messages})=>messages.map(m=>m.message_id))).size,41);
  assert.equal(message("captureState").diagnostics.fingerprintMisses-missesBeforeHide,41,
    "resumed observation must rebuild the released text cache");
  visibility(false);
  assert.equal(message("capturePreferences",{profile:"low-impact",background:true}),true);
  assert.equal(watching,true);
  assert.ok(nextTimer());
  assert.equal(message("capturePreferences",low),true);
  assert.equal(watching,false);
  assert.equal(nextTimer(),undefined);
  assert.equal(message("pauseCapture"),true);
  assert.equal(listeners.has("visibilitychange"),false);
});

test("modern collector stops on committed SPA navigation without idle polling", async () => {
  let receive, now=0, intervalCalls=0, disconnects=0, streaming=false;
  const listeners=new Map(), windowListeners=new Map(), timers=[], sent=[], historyStops=[];
  const location={href:url};
  const eventTarget=(events)=>({
    addEventListener:(event,fn)=>events.set(event,fn),
    removeEventListener:(event,fn)=>{if(events.get(event)===fn)events.delete(event);}
  });
  const navigation={oncurrententrychange:null,...eventTarget(listeners)};
  const row={id,role:"user",text:"Rendered before navigation"};
  const root={contains:node=>node===root||node===row};
  const document={
    body:{},visibilityState:"visible",
    querySelector(selector){return selector==="main"?root:streaming&&selector.includes("stop-button")?{}:null;},
    createTreeWalker(){
      let finished=false;
      return {currentNode:root,nextNode(){
        if(finished)return null;
        finished=true;
        return this.currentNode=row;
      }};
    }
  };
  const chrome={runtime:{id:"extension-id",onMessage:{addListener:fn=>receive=fn},
    sendMessage:async message=>{sent.push(message);return true;}}};
  const context=runtime({
    chrome,document,location,navigation,...eventTarget(windowListeners),
    performance:{now:()=>now},NodeFilter:{SHOW_ELEMENT:1},
    crypto:{subtle:{digest:async(_,data)=>createHash("sha256").update(data).digest()}},
    MutationObserver:class{observe(){} disconnect(){disconnects++;}},
    setInterval(){intervalCalls++;return 1;},clearInterval(){},
    setTimeout(fn,delay){const timer={fn,at:now+delay};timers.push(timer);return timer;},
    clearTimeout(timer){if(timer)timer.cancelled=true;},
    codexFreeHistorySweep:{
      status:conversation=>({active:false,conversation}),
      stop:(conversation,reason)=>historyStops.push([conversation,reason])
    }
  });
  context.codexFreeCaptureProtocol={...context.codexFreeCaptureProtocol,visibleMessage:node=>({...node,element:node})};
  vm.runInContext(source("collector.js"),context);
  function ask(type,fields={}){
    let result;
    receive({type,conversation:id,...fields},{id:"extension-id"},reply=>{result=reply;});
    return result;
  }
  async function step(){
    while(timers[0]?.cancelled)timers.shift();
    const timer=timers.shift();
    assert.ok(timer);
    now=timer.at;
    timer.fn();
    await new Promise(resolve=>setImmediate(resolve));
  }
  assert.equal(ask("startCapture"),true);
  assert.equal(intervalCalls,0,"modern Chrome must not use a recurring route timer");
  assert.equal(listeners.has("currententrychange"),true);
  const access=context.codexFreeHistoryAccess;
  assert.equal(access.inspect(id).root,root);
  assert.equal(access.inspect(id).busy,true);
  assert.equal(ask("captureState").history.active,false);
  streaming=true;
  assert.equal(access.inspect(id),null);
  assert.equal(access.rescan(id),false);
  streaming=false;
  document.visibilityState="hidden";
  assert.equal(access.inspect(id),null);
  document.visibilityState="visible";
  await step();
  location.href=url+"?utm=added";
  listeners.get("currententrychange")();
  assert.equal(ask("captureState").active,true);
  location.href="https://chatgpt.com/c/aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
  listeners.get("currententrychange")();
  assert.equal(disconnects,1);
  assert.equal(listeners.size,0);
  assert.equal(windowListeners.size,0);
  assert.equal(timers.at(-1).cancelled,true);
  assert.equal(access.inspect(id),null);
  assert.equal(sent.some(message=>message.type==="capture"),false);
  assert.deepEqual(historyStops.at(-1),[id,"stopped"]);

  location.href=url;
  assert.equal(ask("startRemembered"),true);
  assert.equal(ask("pauseCapture"),true);
  assert.equal(listeners.size,0);
  assert.equal(ask("startRemembered"),true);
  assert.equal(ask("captureState").active,false);
  assert.equal(ask("startRemembered",{reenable:true}),true);
  assert.equal(ask("revokeRemembered"),true);
  assert.equal(listeners.size,0);

  assert.equal(ask("startCapture"),true);
  const beforePageHide=sent.length;
  windowListeners.get("pagehide")();
  assert.equal(sent.length,beforePageHide,"pagehide must release capture without badge traffic");
  assert.equal(listeners.size,0);
  assert.equal(windowListeners.size,0);

  assert.equal(ask("startRemembered"),true);
  windowListeners.get("pagehide")({persisted:true});
  assert.equal(ask("captureState").active,false);
  assert.equal(windowListeners.size,1);
  const restored=windowListeners.get("pageshow");
  restored({persisted:true});
  assert.equal(windowListeners.size,0);
  assert.deepEqual(JSON.parse(JSON.stringify(sent.at(-1))),{type:"restoreCapture",conversation:id});
  assert.equal(ask("captureState").active,false,"restore must wait for worker authorization");
  assert.equal(ask("startCapture"),true);
  windowListeners.get("pagehide")({persisted:true});
  assert.equal(windowListeners.size,0,"manual capture must not automatically resume from BFCache");

  assert.equal(ask("startCapture"),true);
  await step();
  // The direct check still rejects a different route if its navigation
  // event has not reached this content script when a scan timer fires.
  location.href="https://chatgpt.com/";
  await step();
  assert.equal(sent.some(message=>message.type==="capture"),false);
  assert.equal(listeners.size,0);

  location.href=url;
  assert.equal(ask("startCapture"),true);
  const before=sent.length;
  delete chrome.runtime.id;
  listeners.get("currententrychange")();
  assert.equal(sent.length,before,"invalidated teardown must not message the worker");
  assert.equal(listeners.size,0);
  assert.equal(intervalCalls,0);
});

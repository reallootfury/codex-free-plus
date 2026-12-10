import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import test from "node:test";
import vm from "node:vm";

const script = readFileSync(new URL("extension/popup.js", import.meta.url), "utf8");
const settled = () => new Promise((resolve) => setImmediate(resolve));
const inactive = {eligible: true, state: "off", active: false, conversation: "01234567-89ab-cdef-0123-456789abcdef"};
const active = {...inactive, state: "buffered", active: true, remembered: true, durable: true};

function popup(handle,confirmAnswer=true) {
  const calls = [];
  let writes=0;
  const tracked = object => new Proxy(object, {set(target,key,value){writes++;target[key]=value;return true;}});
  const elements = Object.fromEntries(
    ["state-title", "state-detail", "mode", "toggle", "check", "error", "archive-detail","capture-mode","settings","rescan","capture-history","capture-history-extended","history-detail","inventory","inventory-detail"].map((id) => [id, tracked({
      parentElement: {dataset: tracked({})}, dataset: tracked({}), disabled: true, hidden: true,
      addEventListener(_event, listener) { this.click = listener; },
    })])
  );
  let poll;
  let updated;
  const document = {
    getElementById: (id) => elements[id],
    addEventListener() {},
    hidden: false,
  };
  let permissions=0,settingsOpened=0;
  vm.runInNewContext(script, {
    document,
    confirm:()=>confirmAnswer,
    setInterval(callback, delay) {
      assert.equal(delay, 2500);
      poll = callback;
    },
    chrome: {
      permissions:{request:async()=>{permissions++;return true;}},
      tabs: {
        query: async () => [{id: 7, url: "https://chatgpt.com/c/private"}],
        onUpdated: {addListener(callback) { updated = callback; }},
      },
      runtime: {openOptionsPage:async()=>{settingsOpened++;},sendMessage: async (request) => {
        const {type, tabId} = request;
        assert.deepEqual(Object.keys(request).sort(), type==="capture-popup-history"?["action","conversation","tabId","type"]:
          type==="capture-popup-mode"?["action","tabId","type"]:type==="capture-popup-inventory"?["conversation","tabId","type"]:["tabId", "type"]);
        assert.equal(tabId, 7);
        calls.push(type);
        return handle(type,request);
      }},
    },
  });
  return {elements, calls, document, poll: () => poll(), updated: (...args) => updated(...args),permissions:()=>permissions,settingsOpened:()=>settingsOpened,writes:()=>writes};
}

test("unchanged popup polls perform no DOM property writes",async()=>{
  let state=active;
  const ui=popup(()=>state);
  await settled();
  const before=ui.writes();
  for(let n=0;n<20;n++){ui.poll();await settled();}
  assert.equal(ui.writes()-before,0,"idle polls must not rewrite the UI");
  state=inactive;ui.poll();await settled();
  assert.equal(ui.elements.toggle.textContent,"Start capture");
  assert.equal(ui.elements.mode.hidden,true);
});

test("popup controls this tab and checks its native archive only on request", async () => {
  let state = inactive;
  let archive = {archive: "ready", savedMessages: 1, retired: false};
  const {elements, calls, poll, document} = popup((type) => {
    if (type === "capture-popup-toggle") state = state.active ? inactive : active;
    return type === "capture-popup-check" ? archive : state;
  });
  await settled();
  assert.equal(elements["state-title"].textContent, "Capture off");
  assert.equal(elements.toggle.textContent, "Start capture");
  assert.deepEqual(calls, ["capture-popup-state"]);

  await elements.toggle.click();
  assert.equal(elements.toggle.textContent, "Stop capture");
  assert.equal(elements["state-title"].textContent, "Capture on");
  assert.match(elements["state-detail"].textContent, /local retry buffer/);
  assert.equal(elements.mode.textContent, "Remembered chat · local retry buffer");
  assert.equal(elements.mode.hidden, false);

  poll();
  await settled();
  assert.equal(calls.filter((type) => type === "capture-popup-check").length, 0);
  document.hidden = true;
  const before = calls.length;
  poll();
  assert.equal(calls.length, before);
  document.hidden = false;
  await elements.check.click();
  assert.equal(elements["archive-detail"].textContent, "1 saved message.");
  archive = {archive: "ready", savedMessages: 0, retired: true};
  await elements.check.click();
  assert.match(elements["archive-detail"].textContent, /^0 saved messages.*retired/);
  archive = {archive: "missing_helper", savedMessages: null, retired: false};
  await elements.check.click();
  assert.match(elements["archive-detail"].textContent, /native host is missing/);

  await elements.toggle.click();
  assert.equal(elements.mode.hidden, true);
  assert.equal(elements.toggle.textContent, "Start capture");
});

test("popup reports scan and delivery diagnostics without message text", async () => {
  const {elements,poll}=popup(()=>({...active,diagnostics:{scanned:512,candidates:0,submitted:0,committed:0,buffered:0,unconfirmed:2,coverageUnacknowledged:true,deliveryUnacknowledged:true,extendedUnavailable:true}}));
  await settled();
  assert.match(elements["state-detail"].textContent,/Scanned 512 elements/);
  assert.match(elements["state-detail"].textContent,/No supported message elements detected/);
  assert.match(elements["state-detail"].textContent,/Unconfirmed observations: 2/);
  assert.match(elements["state-detail"].textContent,/Coverage ledger update not acknowledged/);
  assert.match(elements["state-detail"].textContent,/Pending text is retained in this tab; recheck to retry/);
  assert.match(elements["state-detail"].textContent,/Messages above 1 MiB require the updated native helper and bridge/);
  poll();await settled();
  assert.match(elements["state-detail"].textContent,/0 committed/);
});

test("visible chat inventory is explicit and displays archive coverage without claiming completeness",async()=>{
  const {elements,calls}=popup((type)=>type==="capture-popup-inventory"?{ok:true,discovered:3,committed:1,empty:2,retired:0,limited:true}:active);
  await settled();assert.ok(!calls.includes("capture-popup-inventory"));
  await elements.inventory.click();assert.equal(calls.filter(t=>t==="capture-popup-inventory").length,1);
  assert.match(elements["inventory-detail"].textContent,/3 distinct chat links.*2 with no committed IDs.*Not an account-wide inventory/);
});

test("an unresponsive collector is not presented as stopped and polling recovers",async()=>{
  let current=active;
  const {elements,poll}=popup(()=>current);
  await settled();assert.equal(elements["state-title"].textContent,"Capture on");
  current={error:"Capture status unknown: the collector did not acknowledge within one second."};
  poll();await settled();
  assert.equal(elements["state-title"].textContent,"Capture status unavailable");
  assert.match(elements["state-detail"].textContent,/unknown/);
  for(const id of ["toggle","rescan","capture-history","capture-history-extended","capture-mode"])assert.equal(elements[id].disabled,true);
  current=active;poll();await settled();
  assert.equal(elements["state-title"].textContent,"Capture on");assert.equal(elements.toggle.disabled,false);
});

test("unacknowledged actions disable stale controls until a fresh poll",async()=>{
  for(const [action,element] of [["capture-popup-toggle","toggle"],["capture-popup-rescan","rescan"],["capture-popup-history","capture-history"]]){
    const ui=popup(type=>type===action?{error:"Action unacknowledged; state unknown.",statusUnknown:true}:active);
    await settled();await ui.elements[element].click();
    assert.equal(ui.elements["state-title"].textContent,"Capture status unavailable");
    assert.match(ui.elements["state-detail"].textContent,/unacknowledged/);
    for(const id of ["toggle","rescan","capture-history","capture-mode","inventory"]){assert.equal(ui.elements[id].disabled,true,id);}
    ui.poll();await settled();assert.equal(ui.elements["state-title"].textContent,"Capture on");
    assert.equal(ui.elements.toggle.disabled,false);
  }
});

test("popup starts and stops explicit scrolling only from an active chat", async () => {
  let state = inactive;
  const actions = [];
  const {elements, poll} = popup((type, request) => {
    if (type === "capture-popup-history") {
      assert.equal(request.conversation, active.conversation);
      actions.push(request.action);
      state = {...active, history: {phase: request.action === "start" ? "running" : "stopped", steps: 0}};
    }
    return state;
  });
  await settled();
  const button = elements["capture-history"];
  assert.equal(button.disabled, true);
  await button.click();
  assert.deepEqual(actions, []);
  state = active;
  poll(); await settled();
  await button.click();
  assert.equal(button.textContent, "Stop scrolling");
  assert.match(elements["history-detail"].textContent, /Checking messages/);
  await button.click();
  assert.deepEqual(actions, ["start", "stop"]);
  assert.equal(button.textContent, "Capture earlier by scrolling");
  assert.match(elements["history-detail"].textContent, /stopped/);
});

test("extended scrolling requires consent and disables duplicate starts",async()=>{
  const denied=popup(()=>active,false);
  await settled();
  await denied.elements["capture-history-extended"].click();
  assert.equal(denied.calls.filter(type=>type==="capture-popup-history").length,0);
  let state=active;
  const actions=[];
  const accepted=popup((type,request)=>{
    if(type==="capture-popup-history"){
      actions.push(request.action);
      state={...active,history:{phase:request.action==="stop"?"stopped":"running",steps:0}};
    }
    return state;
  });
  await settled();
  await accepted.elements["capture-history-extended"].click();
  assert.deepEqual(actions,["start-extended"]);
  assert.equal(accepted.elements["capture-history-extended"].disabled,true);
  await accepted.elements["capture-history-extended"].click();
  await accepted.elements["capture-history"].click();
  assert.deepEqual(actions,["start-extended","stop"]);
});

test("popup exposes mode controls, requires consent and opens settings",async()=>{
  let mode=inactive;
  const ui=popup((type,request)=>{
    if(type==="capture-popup-mode"){
      assert.equal(request.action,"opened-capture");
      mode={...active,opened:true};
    }
    return mode;
  });
  await settled();
  ui.elements["capture-mode"].value="opened-capture";
  await ui.elements["capture-mode"].click();
  assert.equal(ui.permissions(),1);
  assert.equal(ui.elements["capture-mode"].value,"opened-capture");
  assert.equal(ui.elements["capture-mode"].disabled,false);
  await ui.elements.settings.click();
  assert.equal(ui.settingsOpened(),1);
  await ui.elements.rescan.click();
  assert.equal(ui.calls.at(-1),"capture-popup-rescan");
  assert.match(ui.elements["archive-detail"].textContent,/Rescan requested/);
  const denied=popup(()=>inactive,false);
  await settled();
  denied.elements["capture-mode"].value="opened-capture";
  await denied.elements["capture-mode"].click();
  assert.equal(denied.permissions(),0);
  assert.deepEqual(denied.calls,["capture-popup-state"]);
});

test("popup ignores stale polls after toggling and disables unsupported tabs", async () => {
  let release;
  let result = inactive;
  const {elements, calls, poll} = popup((type) => {
    if (type === "capture-popup-toggle") return active;
    return result;
  });
  await settled();
  result = new Promise((resolve) => { release = resolve; });
  poll();
  await elements.toggle.click();
  release(inactive);
  await settled();
  assert.equal(elements.toggle.textContent, "Stop capture");

  result = {eligible: false, state: "unsupported", active: false};
  poll();
  await settled();
  assert.equal(elements.toggle.disabled, true);
  assert.equal(elements.check.disabled, true);
  const before = calls.length;
  await Promise.all([elements.toggle.click(), elements.check.click()]);
  assert.equal(calls.length, before);
});

test("popup hides prior archive results after navigation", async () => {
  let finishArchive;
  const {elements, updated} = popup((type) => type === "capture-popup-check"
    ? new Promise((resolve) => { finishArchive = resolve; })
    : inactive);
  await settled();
  const checking = elements.check.click();
  assert.equal(elements["archive-detail"].hidden, false);
  updated(8, {status: "loading"});
  assert.equal(elements["archive-detail"].hidden, false);
  updated(7, {status: "loading"});
  assert.equal(elements["archive-detail"].hidden, true);
  finishArchive({archive: "ready", savedMessages: 412, retired: false});
  await checking;
  await settled();
  assert.equal(elements["archive-detail"].hidden, true);
  assert.doesNotMatch(elements["archive-detail"].textContent, /412/);
});

test("navigation immediately hides stale history and requests the new chat after an in-flight poll", async () => {
  let resolveOld;
  let current={...active,history:{phase:"running",steps:2}};
  const ui=popup(()=>current);
  await settled();
  assert.equal(ui.elements["history-detail"].hidden,false);
  current=new Promise(resolve=>{resolveOld=resolve;});
  ui.poll();
  ui.updated(7,{url:"https://chatgpt.com/c/other"});
  assert.equal(ui.elements["history-detail"].hidden,true);
  assert.equal(ui.elements["capture-history"].disabled,true);
  assert.equal(ui.elements["capture-history-extended"].disabled,true);
  current=inactive;
  resolveOld({...active,history:{phase:"running",steps:3}});
  await settled();await settled();
  assert.equal(ui.elements["state-title"].textContent,"Capture off");
  assert.equal(ui.elements["history-detail"].hidden,true);
});

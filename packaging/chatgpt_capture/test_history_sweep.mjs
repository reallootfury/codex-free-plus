import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("extension/history-sweep.js", import.meta.url), "utf8");
const protocolSource = readFileSync(new URL("extension/protocol.js", import.meta.url), "utf8");
const protocol = vm.runInNewContext(`${protocolSource}\nglobalThis.codexFreeCaptureProtocol`, {TextEncoder});
const conversation = "01234567-89ab-cdef-0123-456789abcdef";

function fixture(initialTop = 300, nested = false, earlyMarker = false, scrollableShell = false) {
  let now = 0, visible = true, active = true, busy = false, completedSweeps = 0, limitedSweeps = 0;
  let visits = 0;
  let renderedAnchor = true;
  let explicitStartedAt, lastFullSweepStartedAt;
  let listener;
  const timers = new Map(), events = new Map(), scrolls = [], scanned = [], shellScrolls = [];
  const makeScroller = top => ({
    clientHeight: 200, scrollHeight: 2500, scrollTop: top, overflowY: "auto",
    contains(node) { return !nested && node.parentElement === this; },
    scrollTo({top, behavior}) {
      assert.equal(behavior, "instant");
      assert.equal(this, scroller, "the detached scroller must never move");
      this.scrollTop = top;
      scrolls.push(top);
    }
  });
  let scroller = makeScroller(initialTop);
  let row = {parentElement: scroller, matches: () => true};
  const marker = earlyMarker ? {parentElement: null} : undefined;
  const masked = earlyMarker === "masked";
  const parked = masked ? Array.from({length:513},()=>({matches:()=>false})) : [];
  if (masked) marker.closest = selector => selector.includes("[hidden]") ? marker : null;
  const makeRoot = () => nested
    ? {querySelector(selector) {
        if (masked && selector.startsWith(`:is(${protocol.messageSelector}):not(`)) return row;
        return marker ?? row;
      },
      contains(node) { return node === this || node.parentElement === this; },
      ...(scrollableShell ? {
        clientHeight: 400, scrollHeight: 1800, scrollTop: 450, overflowY: "auto",
        scrollTo({top}) { this.scrollTop = top; shellScrolls.push(top); }
      } : {})}
    : {parentElement: scroller, contains(node) { return node === this; },
      get clientHeight(){return scroller.clientHeight;},get scrollHeight(){return scroller.scrollHeight;}};
  let root = makeRoot();
  if (nested) scroller.parentElement = root;
  const context = vm.runInNewContext(`${source}\nglobalThis`, {
    location: {href: "fixture-route"}, performance: {now: () => now},
    codexFreeCaptureProtocol: {...protocol, conversationId: route => route === "fixture-route" ? conversation : "other",
      messageMarker: element => element === row ? {id: conversation} : null,
      hasVisibleMessageAnchor: element => renderedAnchor && element === row},
    codexFreeHistoryAccess: {
      inspect: route => route === conversation && active && visible
        ? {root, busy, completedSweeps, limitedSweeps, lastFullSweepStartedAt} : null,
      rescan: () => {
        busy = true;
        explicitStartedAt = now;
        scanned.push(scroller.scrollTop);
        return true;
      }
    },
    document: {
      body: {}, get visibilityState() { return visible ? "visible" : "hidden"; },
      createTreeWalker(scope) {
        const rows = marker ? [marker, ...parked, row] : [row];
        return {currentNode: scope, nextNode() {
          visits++;
          const next = rows[rows.indexOf(this.currentNode) + 1];
          if (next) this.currentNode = next;
          return next ?? null;
        }};
      },
      addEventListener: (type, fn) => events.set(type, fn),
      removeEventListener: (type, fn) => { if (events.get(type) === fn) events.delete(type); }
    },
    NodeFilter: {SHOW_ELEMENT: 1}, getComputedStyle: node => ({overflowY: node.overflowY ?? "visible"}),
    chrome: {runtime: {id: "extension", onMessage: {addListener: handler => { listener = handler; }}}},
    setTimeout(fn, delay) { const token = Symbol(); timers.set(token, {at: now + delay, fn}); return token; },
    clearTimeout: token => timers.delete(token)
  });
  return {
    scrolls, shellScrolls, scanned, events, timers, get scroller() { return scroller; },
    get visits() { return visits; },
    status: () => context.codexFreeHistorySweep.status(conversation),
    send(type, sender = "extension", route = conversation, mode) {
      let reply;
      listener({type, conversation: route,mode}, {id: sender}, result => { reply = result; });
      return reply;
    },
    tick(count = 1) {
      for (let i = 0; i < count && timers.size; i++) {
        const [token, scheduled] = timers.entries().next().value;
        timers.delete(token);
        now = scheduled.at;
        scheduled.fn();
      }
    },
    waitForObserver() { busy = true; },
    setAnchorRendered(value) { renderedAnchor = value; },
    finish({limited = false, fullStartedAt = explicitStartedAt} = {}) {
      completedSweeps++;
      if (limited) {
        limitedSweeps++;
        lastFullSweepStartedAt = undefined;
      } else if (typeof fullStartedAt === "number") lastFullSweepStartedAt = fullStartedAt;
      explicitStartedAt = undefined;
      busy = false;
    },
    remount(replaceRoot) {
      const previous = scroller;
      scroller = makeScroller(previous.scrollTop);
      row = {parentElement: scroller, matches: () => true};
      if (replaceRoot) root = makeRoot();
      if (nested) {
        previous.parentElement = undefined;
        scroller.parentElement = root;
      } else root.parentElement = scroller;
    },
    navigate() { active = false; context.location.href = "other"; },
    hide() { visible = false; events.get("visibilitychange")?.(); }
  };
}

test("explicit history capture waits for each collector sweep before exposing an older viewport", () => {
  const page = fixture();
  assert.equal(page.send("startCaptureHistory", "web-page"), undefined);
  assert.equal(page.send("startCaptureHistory", "extension", "other"), undefined);
  assert.equal(page.timers.size, 0);
  assert.equal(page.send("startCaptureHistory"), true);
  page.tick(3);
  assert.deepEqual(page.scanned, [300]);
  assert.deepEqual(page.scrolls, []);
  page.finish(); page.tick(3);
  assert.deepEqual(page.scanned, [300, 150]);
  assert.deepEqual(page.scrolls, [150]);
  page.tick(3);
  assert.deepEqual(page.scrolls, [150], "outstanding archive delivery must hold the viewport");
  page.finish({limited: true}); page.tick(3);
  assert.deepEqual(page.scanned, [300, 150, 0]);
  assert.deepEqual(page.scrolls, [150, 0]);
  page.finish(); page.tick(10);
  assert.deepEqual({...page.status()}, {phase: "top", steps: 2, limited: true});
  assert.equal(page.events.size + page.timers.size, 0);
});

test("history reuses a completed post-settle full traversal without forcing a duplicate", () => {
  const page = fixture();
  assert.equal(page.send("startCaptureHistory"), true);
  page.tick();
  page.finish();
  page.tick();
  assert.deepEqual(page.scrolls, [150]);
  page.waitForObserver();
  page.tick(3);
  assert.deepEqual(page.scrolls, [150], "capture must wait for the observer and delivery");
  page.finish({fullStartedAt: 1200});
  page.tick();
  assert.deepEqual(page.scanned, [300], "scroll-end traversal already covered the second viewport");
  assert.deepEqual(page.scrolls, [150, 0]);
  page.waitForObserver();
  page.tick(3);
  page.finish();
  page.tick();
  assert.deepEqual(page.scanned, [300, 0], "an incremental sweep cannot certify the post-scroll viewport");
});

test("targeted completion of an explicit viewport scan does not permit scrolling away",()=>{
  const page=fixture();
  page.send("startCaptureHistory");page.tick();
  page.finish({fullStartedAt:null});page.tick();
  assert.deepEqual(page.scanned,[300,300]);
  assert.deepEqual(page.scrolls,[]);
  page.finish();page.tick(3);
  assert.deepEqual(page.scrolls,[150]);
  page.finish({fullStartedAt:null});page.tick();
  assert.deepEqual(page.scanned,[300,300,150,150]);
  assert.deepEqual(page.scrolls,[150]);
  page.finish({fullStartedAt:null});page.tick(3);
  assert.equal(page.status().limited,true);
  assert.deepEqual(page.scrolls,[150,0]);
  page.send("stopCaptureHistory");
});

test("a changing interior viewport must be captured again before scrolling",()=>{
  const page=fixture(600);
  page.send("startCaptureHistory");
  page.tick();
  assert.deepEqual(page.scanned,[600]);
  // Older content can load while the explicit traversal is in progress.
  // Its completed receipt alone cannot certify the changed viewport.
  page.scroller.scrollHeight+=300;
  page.finish();page.tick();
  assert.deepEqual(page.scrolls,[]);
  assert.deepEqual(page.scanned,[600,600]);
  page.finish();page.tick();
  assert.deepEqual(page.scrolls,[450]);
  page.send("stopCaptureHistory");
  assert.equal(page.timers.size+page.events.size,0);
});

test("an observer traversal cannot certify geometry changed after its start",()=>{
  const page=fixture(600);
  page.send("startCaptureHistory");page.tick();page.finish();page.tick();
  assert.deepEqual(page.scrolls,[450]);
  page.waitForObserver();page.tick(3);
  page.scroller.scrollHeight+=300;
  page.finish({fullStartedAt:1200});page.tick();
  assert.deepEqual(page.scrolls,[450]);
  assert.deepEqual(page.scanned,[600,450]);
  page.finish();page.tick();
  assert.deepEqual(page.scrolls,[450,300]);
  page.send("stopCaptureHistory");
});

test("a full traversal begun before motion settled cannot replace the fresh sweep", () => {
  const page = fixture();
  page.send("startCaptureHistory");
  page.tick();
  page.finish();
  page.tick();
  page.waitForObserver();
  page.tick(3);
  page.finish({fullStartedAt: 900});
  page.tick();
  assert.deepEqual(page.scanned, [300, 150]);
  assert.deepEqual(page.scrolls, [150]);
});

for (const replaceRoot of [true, false]) {
  test(`history reacquires a remounted ${replaceRoot ? "transcript root" : "nested scroller"} on the approved route`, () => {
    const page = fixture(450, !replaceRoot);
    assert.equal(page.send("startCaptureHistory"), true);
    page.tick(); page.finish(); page.tick();
    assert.deepEqual(page.scrolls, [300]);
    page.remount(replaceRoot);
    page.tick(2);
    assert.equal(page.status().phase, "running");
    assert.deepEqual(page.scanned, [450], "replacement must settle before beginning a new scan");
    page.tick(2);
    assert.deepEqual(page.scanned, [450, 300]);
    assert.deepEqual(page.scrolls, [300], "the newly mounted viewport must be captured before another move");
    page.finish(); page.tick();
    assert.deepEqual(page.scrolls, [300, 150]);
    assert.deepEqual({...page.status()}, {phase:"running", steps:2, limited:true});
    page.navigate(); page.tick();
    assert.deepEqual({...page.status()}, {phase:"interrupted", steps:2, limited:true});
    assert.equal(page.timers.size + page.events.size, 0);
  });
}

test("remounting cannot renew a history run's deadline", () => {
  const page = fixture();
  page.send("startCaptureHistory");
  for (let n=0; n<200; n++) {
    page.remount(true);
    page.tick();
  }
  assert.deepEqual({...page.status()}, {phase:"time-limit", steps:0, limited:true});
  assert.deepEqual(page.scanned, []);
  assert.deepEqual(page.scrolls, []);
  assert.equal(page.timers.size + page.events.size, 0);
});

test("a legacy main region scrolls the nested transcript that encloses a supported row", () => {
  const page = fixture(300, true);
  assert.equal(page.send("startCaptureHistory"), true);
  page.tick();
  page.finish(); page.tick(3);
  assert.deepEqual(page.scrolls, [150]);
  assert.deepEqual(page.scanned, [300, 150]);
  assert.equal(page.send("stopCaptureHistory"), true);
  assert.equal(page.timers.size + page.events.size, 0);
});

test("history moves the rendered transcript inside a separately scrollable page shell", () => {
  for (const earlyMarker of [false, true]) {
    const page = fixture(300, true, earlyMarker, true);
    assert.equal(page.send("startCaptureHistory"), true);
    page.tick();
    page.finish();
    page.tick(3);
    assert.deepEqual(page.shellScrolls, []);
    assert.deepEqual(page.scrolls, [150]);
    assert.deepEqual(page.scanned, [300, 150]);
    assert.equal(page.send("stopCaptureHistory"), true);
    assert.equal(page.timers.size + page.events.size, 0);
  }
});

test("a transcript that renders during the first sweep is captured before the shell can move", () => {
  const page = fixture(300, true, false, true);
  page.setAnchorRendered(false);
  assert.equal(page.send("startCaptureHistory"), true);
  page.tick();
  page.setAnchorRendered(true);
  page.finish();
  page.tick();
  assert.deepEqual(page.scanned, [300, 300]);
  assert.deepEqual(page.shellScrolls, []);
  assert.deepEqual(page.scrolls, []);
  page.finish();
  page.tick();
  assert.deepEqual(page.scrolls, [150]);
  assert.equal(page.send("stopCaptureHistory"), true);
});

test("history discovers a later eligible nested transcript after a marker without a source ID", () => {
  const page = fixture(300, true, true);
  assert.equal(page.send("startCaptureHistory"), true);
  page.tick();
  page.finish();
  page.tick();
  assert.deepEqual(page.scrolls, [150]);
  assert.deepEqual({...page.status()}, {phase: "running", steps: 1, limited: false});
  assert.equal(page.send("stopCaptureHistory"), true);
});

test("history finds a rendered transcript beyond the parked transcript's walk limit", t => {
  const page = fixture(300,true,"masked",true);
  assert.equal(page.send("startCaptureHistory"),true);
  page.tick();
  page.finish();
  page.tick();
  t.diagnostic(`parked node visits: ${page.visits}; outer shell moves: ${page.shellScrolls.length}`);
  assert.deepEqual(page.shellScrolls,[]);
  assert.deepEqual(page.scrolls,[150]);
  assert.equal(page.visits,0);
  assert.equal(page.send("stopCaptureHistory"),true);
});

test("late older-message loading restarts the top quiet window",()=>{
  const page=fixture(0);
  page.send("startCaptureHistory");page.tick();
  page.finish();page.tick(4);
  // An older page arrives while the scroll position stays at zero.
  page.scroller.scrollHeight+=300;
  page.finish({fullStartedAt: 1500});page.tick(4);
  assert.deepEqual(page.scanned,[0,0]);
  assert.equal(page.status().phase,"running");
  page.finish();page.tick(8);
  assert.equal(page.status().phase,"top");
  assert.equal(page.timers.size+page.events.size,0);
});

test("a non-scrollable loaded chat still gets a completed capture sweep",()=>{
  const page=fixture(0);
  page.scroller.scrollHeight=page.scroller.clientHeight;
  assert.equal(page.send("startCaptureHistory"),true);
  page.tick();
  assert.deepEqual(page.scanned,[0]);
  assert.equal(page.status().phase,"running");
  page.finish({limited:true});
  page.tick(7);
  assert.deepEqual({...page.status()},{phase:"no-scroll",steps:0,limited:true});
  assert.equal(page.events.size+page.timers.size,0);
});

test("a short non-scrollable transcript rescan covers late geometry changes",()=>{
  const page=fixture(0);
  page.scroller.scrollHeight=page.scroller.clientHeight;
  page.send("startCaptureHistory");page.tick();page.finish();page.tick(2);
  page.scroller.clientHeight+=100;
  page.scroller.scrollHeight+=100;
  page.tick(8);
  assert.equal(page.status().phase,"running");
  assert.deepEqual(page.scanned,[0,0]);
  page.finish({fullStartedAt:null});page.tick();
  assert.deepEqual(page.scanned,[0,0,0]);
  page.finish();page.tick(8);
  assert.equal(page.status().phase,"no-scroll");
  assert.equal(page.status().limited,false);
  assert.equal(page.timers.size+page.events.size,0);
});

test("history requests a fresh capture if top geometry changes without a collector sweep",()=>{
  for (const field of ["scrollHeight","clientHeight"]) {
    const page=fixture(0);
    page.send("startCaptureHistory");page.tick();
    page.finish();page.tick(2);
    page.scroller[field]+=100;
    page.tick();
    assert.deepEqual(page.scanned,[0,0],"newly exposed viewport must be captured");
    page.tick(8);
    assert.equal(page.status().phase,"running","completion must await fresh capture");
    page.finish();page.tick(8);
    assert.equal(page.status().phase,"top");
    assert.equal(page.timers.size+page.events.size,0);
  }
});

test("a targeted sweep cannot certify changed geometry at the top",()=>{
  const page=fixture(0);
  page.send("startCaptureHistory");page.tick();
  page.finish();page.tick(2);
  page.scroller.scrollHeight+=100;
  page.finish(); // targeted completion, no new full-traversal timestamp
  page.tick();
  assert.deepEqual(page.scanned,[0,0]);
  page.tick(8);
  assert.equal(page.status().phase,"running");
  page.finish();page.tick(8);
  assert.equal(page.status().phase,"top");
});

test("a newer full sweep begun before a newly observed top layout cannot certify it",()=>{
  const page=fixture(0);
  page.send("startCaptureHistory");page.tick();
  page.finish();page.tick(2);
  // A traversal began after the previous full scan, but before the
  // viewport changed. Its completion may arrive with the geometry change.
  page.waitForObserver();
  page.tick();
  page.scroller.scrollHeight+=100;
  page.finish({fullStartedAt:600});
  page.tick();
  assert.deepEqual(page.scanned,[0,0],"require a traversal begun after observing the layout");
  page.finish();page.tick(8);
  assert.equal(page.status().phase,"top");
  assert.equal(page.status().limited,false);
});

test("history retries a top rescan when only a targeted completion arrives",()=>{
  const page=fixture(0);
  page.send("startCaptureHistory");page.tick();
  page.finish();page.tick(2);
  page.scroller.scrollHeight+=100;
  page.tick();
  assert.deepEqual(page.scanned,[0,0]);
  page.finish({fullStartedAt:null});
  page.tick(8);
  assert.equal(page.status().phase,"running");
  assert.deepEqual(page.scanned,[0,0,0]);
  page.finish();page.tick(8);
  assert.equal(page.status().phase,"top");
});

test("unconfirmed top geometry is bounded and reported as limited",()=>{
  const page=fixture(0);
  page.send("startCaptureHistory");page.tick();
  page.finish();page.tick(2);
  page.scroller.scrollHeight+=100;page.tick();
  page.finish({fullStartedAt:null});page.tick();
  page.finish({fullStartedAt:null});page.tick(8);
  assert.deepEqual(page.scanned,[0,0,0]);
  assert.deepEqual({...page.status()},{phase:"top",steps:0,limited:true});
  assert.equal(page.timers.size+page.events.size,0);
});

test("history waits for a late scroll container and captures its settled viewport",()=>{
  const page=fixture(300);
  page.scroller.scrollHeight=page.scroller.clientHeight;
  page.send("startCaptureHistory");page.tick();
  page.finish();page.tick(2);
  assert.equal(page.status().phase,"running");
  page.scroller.scrollHeight=2500;
  page.tick(3);
  assert.deepEqual(page.scanned,[300,300]);
  assert.deepEqual(page.scrolls,[]);
  page.finish();page.tick();
  assert.deepEqual(page.scrolls,[150]);
  assert.equal(page.send("stopCaptureHistory"),true);
});

test("history does not move a cached scroller after its overflow is hidden",()=>{
  const page=fixture(300);
  page.send("startCaptureHistory");page.tick();
  page.finish();page.scroller.overflowY="hidden";page.tick();
  assert.deepEqual(page.scrolls,[]);
  assert.equal(page.status().phase,"running");
  page.scroller.overflowY="auto";page.tick(4);
  assert.deepEqual(page.scanned,[300,300]);
  assert.deepEqual(page.scrolls,[]);
  page.finish();page.tick(3);
  assert.deepEqual(page.scrolls,[150]);
  page.send("stopCaptureHistory");
});

test("history recovers when the same transcript temporarily loses scrollability",()=>{
  const page=fixture(300);
  page.send("startCaptureHistory");page.tick();
  page.finish();page.tick();
  assert.deepEqual(page.scrolls,[150]);
  page.scroller.scrollHeight=page.scroller.clientHeight;
  page.scroller.scrollTop=0;
  page.tick(2);page.finish();page.tick(2);
  assert.equal(page.status().phase,"running");
  page.scroller.scrollHeight=2500;
  page.scroller.scrollTop=150;
  page.tick(3);
  assert.deepEqual(page.scrolls,[150],"restored viewport must be captured first");
  assert.deepEqual(page.scanned,[300,0,150]);
  page.finish();page.tick();
  assert.deepEqual(page.scrolls,[150,0]);
  assert.equal(page.send("stopCaptureHistory"),true);
});

test("history capture respects user input, route changes and tab visibility", () => {
  const input = fixture();
  input.send("startCaptureHistory"); input.tick();
  input.events.get("wheel")({isTrusted: false});
  assert.equal(input.status().phase, "running");
  input.events.get("wheel")({isTrusted: true}); input.tick();
  assert.equal(input.status().phase, "stopped");
  assert.deepEqual(input.scrolls, []);
  assert.equal(input.events.size + input.timers.size, 0);

  const navigation = fixture();
  navigation.send("startCaptureHistory"); navigation.tick();
  navigation.finish(); navigation.navigate(); navigation.tick();
  assert.equal(navigation.status().phase, "interrupted");
  assert.deepEqual(navigation.scrolls, []);
  assert.equal(navigation.events.size + navigation.timers.size, 0);

  const hidden = fixture();
  hidden.send("startCaptureHistory"); hidden.hide(); hidden.tick();
  assert.equal(hidden.status().phase, "interrupted");
  assert.equal(hidden.send("startCaptureHistory"), false);
  assert.deepEqual(hidden.scanned, []);
});

test("history capture stops after twelve steps, blocked movement, or an archive stall", () => {
  const page = fixture(2200);
  page.send("startCaptureHistory"); page.tick();
  for (let i = 0; i < 12; i++) { page.finish(); page.tick(3); }
  page.finish(); page.tick();
  assert.deepEqual({...page.status()}, {phase: "step-limit", steps: 12, limited: false});
  assert.equal(page.scrolls.length, 12);
  assert.equal(page.timers.size, 0);

  const blocked = fixture();
  blocked.scroller.scrollTo = () => {};
  blocked.send("startCaptureHistory"); blocked.tick();
  for (let i = 0; i < 2; i++) { blocked.finish(); blocked.tick(3); }
  blocked.finish(); blocked.tick();
  assert.equal(blocked.status().phase, "blocked");
  assert.equal(blocked.timers.size, 0);

  const stalled = fixture();
  stalled.send("startCaptureHistory"); stalled.tick(205);
  assert.equal(stalled.status().phase, "time-limit");
  assert.deepEqual(stalled.scrolls, []);
  assert.equal(stalled.events.size + stalled.timers.size, 0);
});

test("extended history sweep is explicit, bounded, and rejects unknown modes",()=>{
  const page=fixture(10000);
  assert.equal(page.send("startCaptureHistory","extension",conversation,"unbounded"),false);
  assert.equal(page.timers.size,0);
  assert.equal(page.send("startCaptureHistory","extension",conversation,"extended"),true);
  page.tick();
  for(let i=0;i<48;i++){page.finish();page.tick(3);}
  page.finish();page.tick();
  assert.deepEqual({...page.status()},{phase:"step-limit",steps:48,limited:false});
  assert.equal(page.scrolls.length,48);
  assert.equal(page.timers.size+page.events.size,0);
  const stalled=fixture();
  stalled.send("startCaptureHistory","extension",conversation,"extended");
  stalled.tick(205);
  assert.equal(stalled.status().phase,"running");
  stalled.tick(410);
  assert.equal(stalled.status().phase,"time-limit");
  assert.equal(stalled.timers.size+stalled.events.size,0);
});

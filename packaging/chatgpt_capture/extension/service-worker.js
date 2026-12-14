importScripts("protocol.js");

const protocol = globalThis.codexFreeCaptureProtocol;
const nativeHost = "org.codexfreeplus.chatgpt_capture";
const captureOrigin = {origins: ["https://chatgpt.com/*"]};
const rememberedKey = "rememberedConversations";
const maxRemembered = 256;
const maxResumeTabs=8;
// Automatic recovery is a finite startup/update pass, not a polling loop.
// Keep only two resume requests active even when many tabs were restored.
const maxAutomaticResumeTabs=64;
const automaticResumeWorkers=2;
const resumeDeadlineMs=5000;
const durableKey = "durableCaptureConversations";
const openedKey = "captureOpenedConversations";
const excludedKey = "excludedCaptureConversations";
const preferencesKey = "capturePreferences";
const coverageKey = "captureCoverageV1";
const maxCoverage = 512;
let coverageBusy=false;
let coverageQueued=0;
let coverageTail=Promise.resolve();
let coverageBatch;
const pendingKey = "durableCapturePending";
// Eight individually bounded slots fit inside the normal 10 MiB local
// storage quota. Never load all pending bodies into the worker at once.
const pendingKeys = Array.from({length: 8}, (_, i) => i ? pendingKey + i : pendingKey);
const retryAlarm = "durableCaptureRetry";
const nativeDiagnosticDeadlineMs=7000;
// The helper allows 45 seconds for its child import. Leave room for
// startup, validation, serialization and browser scheduling.
const nativeImportDeadlineMs=55000;
const nativeTimedOut=Symbol("native request deadline");
const historyPhases = new Set(["running", "top", "step-limit", "time-limit", "stopped", "interrupted", "blocked", "no-scroll"]);
let importBusy = false;
let stageBusy = false;
let inFlightKey;
let lastSequence = 0;
let stagedDuringImport = false;
let retiringConversation;
let selectionChange = false;
let selectionFinished=Promise.resolve();
let revocationBusy=false;
let approvalEpoch = 0;
let archiveChecking = false;
let loadedChecking = false;
let trustedStorageRequest;
let preferencesRequest;
let savedPreferences;
let savingPreferences = false;
const resumingTabs = new Map();
let automaticResumePass;
const pendingMetadata = new Map();
function selectionList(stored) {
  if (!Array.isArray(stored)) return [];
  const selected = [];
  const limit = Math.min(stored.length, maxRemembered);
  for (let i = 0; i < limit; i++) {
    const id = stored[i];
    if (protocol.isCanonicalConversationId(id)) selected.push(id);
  }
  return selected;
}
async function selections(key) {
  return selectionList((await chrome.storage.local.get(key))[key]);
}
// Read approval metadata in one browser IPC round-trip. Do not cache it
// across authorization boundaries or retrieve any pending message body.
async function approvalSnapshot(){
  const data=await chrome.storage.local.get([rememberedKey,durableKey,openedKey,excludedKey]);
  return {remembered:selectionList(data[rememberedKey]),durable:selectionList(data[durableKey]),
    opened:data[openedKey]===true,excluded:selectionList(data[excludedKey])};
}
function allowedBy(snapshot,conversation){
  return !snapshot.excluded.includes(conversation)&&(snapshot.opened||snapshot.remembered.includes(conversation));
}
async function remembered() { return selections(rememberedKey); }
async function openedEnabled() {
  return (await chrome.storage.local.get(openedKey))[openedKey] === true;
}
async function captureApproval(conversation) {
  if (revocationBusy || !await chrome.permissions.contains(captureOrigin)) return "off";
  const snapshot = await approvalSnapshot();
  if (revocationBusy || !allowedBy(snapshot, conversation)) return "off";
  return snapshot.opened || snapshot.durable.includes(conversation) ? "disk" : "memory";
}
async function approved(conversation) {
  return await captureApproval(conversation) !== "off";
}
async function durableApproved(conversation) {
  return await captureApproval(conversation) === "disk";
}
function trustedStorage() {
  // Never write pending text if the browser cannot restrict its storage
  // area to trusted extension contexts.
  trustedStorageRequest ??= chrome.storage.local.setAccessLevel({accessLevel: "TRUSTED_CONTEXTS"}).catch(error => {
    trustedStorageRequest = undefined;
    throw error;
  });
  return trustedStorageRequest;
}
// Historical observation evidence, not a host inventory or a completeness
// assertion. One bounded, text-free record per approved conversation.
function coverageRecords(value){
  if(!Array.isArray(value))return [];
  const seen=new Set(),rows=[];
  const limit = Math.min(value.length, maxCoverage);
  for (let i = 0; i < limit; i++) {
    const row = value[i];
    if(!protocol.isCanonicalConversationId(row?.conversation)||
      typeof row.gap!=="boolean"||seen.has(row.conversation))continue;
    seen.add(row.conversation);rows.push({conversation:row.conversation,gap:row.gap});
  }
  return rows;
}
function recordCoverage(conversation,gap){
  if(coverageQueued>=32||selectionChange||revocationBusy||retiringConversation===conversation)return Promise.resolve(false);
  const epoch=approvalEpoch;
  coverageQueued++;
  if(!coverageBatch){
    const batch=[];coverageBatch=batch;
    coverageTail=coverageTail.then(async()=>{
      coverageBatch=undefined;
      let results;
      try{results=await recordCoverageBatch(batch);}catch{}
      finally{
        coverageQueued-=batch.length;
        for(let i=0;i<batch.length;i++)batch[i].reply(results?.[i]===true);
      }
    });
  }
  return new Promise(reply=>coverageBatch.push({conversation,gap,epoch,reply}));
}
async function recordCoverageBatch(batch){
  const results=batch.map(()=>false);
  const epoch=approvalEpoch;
  const current=()=>!selectionChange&&!revocationBusy&&epoch===approvalEpoch;
  if(coverageBusy||!current())return results;
  coverageBusy=true;
  try{
    if(!await chrome.permissions.contains(captureOrigin)||!current())return results;
    const initial=await approvalSnapshot();
    if(!current())return results;
    await trustedStorage();
    const rows=coverageRecords((await chrome.storage.local.get(coverageKey))[coverageKey]);
    // Fresh authorization after asynchronous preparation; no approval
    // cache crosses the batch or a selection/revocation epoch.
    if(!current()||!await chrome.permissions.contains(captureOrigin)||!current())return results;
    const final=await approvalSnapshot();
    if(!current())return results;
    const byId=new Map(rows.map(row=>[row.conversation,row]));
    let changed=false;
    for(let i=0;i<batch.length;i++){
      const {conversation,gap,epoch:requestedEpoch}=batch[i];
      if(requestedEpoch!==epoch||retiringConversation===conversation||!allowedBy(initial,conversation)||!allowedBy(final,conversation))continue;
      const old=byId.get(conversation);
      // Sticky gaps never downgrade. Preserve admission order at capacity.
      if(old){if(gap&&!old.gap){old.gap=true;changed=true;}results[i]=true;continue;}
      if(rows.length>=maxCoverage)continue;
      const row={conversation,gap};rows.push(row);byId.set(conversation,row);changed=true;results[i]=true;
    }
    if(changed)await chrome.storage.local.set({[coverageKey]:rows});
    return current()?results:batch.map(()=>false);
  }finally{coverageBusy=false;}
}
async function coverageStatus(offset){
  await trustedStorage();
  const rows=coverageRecords((await chrome.storage.local.get(coverageKey))[coverageKey]);
  rows.sort((a,b)=>Number(b.gap)-Number(a.gap)||a.conversation.localeCompare(b.conversation));
  const page=rows.slice(offset,offset+32);
  let archiveAvailable=page.length===0;
  // Explicit settings inspection only. One native request for the page;
  // never send message bodies or arbitrary caller-supplied conversation IDs.
  if(page.length&&!archiveChecking){
    archiveChecking=true;
    try{
      const receipt=await boundedNativeDiagnostic({type:"status-batch",conversations:page.map(row=>row.conversation)});
      if(receipt?.ok===true&&Array.isArray(receipt.rows)&&receipt.rows.length===page.length&&
        receipt.rows.every((row,i)=>row?.conversation===page[i].conversation&&Number.isSafeInteger(row.savedMessages)&&row.savedMessages>=0&&typeof row.retired==="boolean")){
        for(let i=0;i<page.length;i++){
          page[i].savedMessages=receipt.rows[i].savedMessages;page[i].retired=receipt.rows[i].retired;
        }
        archiveAvailable=true;
      }
    }catch{}finally{archiveChecking=false;}
  }
  return {ok:true,observed:rows.length,gaps:rows.filter(row=>row.gap).length,capacity:maxCoverage,
    atCapacity:rows.length>=maxCoverage,archiveAvailable,rows:page,nextOffset:offset+page.length<rows.length?offset+page.length:null};
}
async function clearCoverage(){
  if(coverageBusy||coverageQueued)return {error:"Coverage recording is busy; retry."};
  coverageBusy=true;
  try{await trustedStorage();await chrome.storage.local.remove(coverageKey);return {ok:true};}
  finally{coverageBusy=false;}
}
function readPreferences() {
  if (savedPreferences) return Promise.resolve(savedPreferences);
  preferencesRequest ??= chrome.storage.local.get(preferencesKey).then(data => {
    return protocol.capturePreferences(data[preferencesKey]);
  }).catch(() => {
    preferencesRequest = undefined;
    return protocol.capturePreferences();
  });
  return preferencesRequest;
}
function requestMetadata(request) {
  if(!request||typeof request!=="object")return null;
  const {conversation,messages}=request;
  if(!protocol.isCanonicalConversationId(conversation)||!Array.isArray(messages)||
    !messages.length||messages.length>protocol.maxMessages)return null;
  const multiple=messages.length>1;
  const seen=multiple?new Set():null;
  const frameLimit=multiple?protocol.maxFrameBytes:protocol.maxLargeFrameBytes;
  let wireBytes=protocol.emptyRequestWireSize(conversation);
  for(let i=0;i<messages.length;i++){
    const message=messages[i];
    if(seen?.has(message?.message_id)||!protocol.validMessage(message))return null;
    const size=protocol.messageWireSize(message);
    wireBytes+=size+Number(i>0);
    if(wireBytes>frameLimit)return null;
    // A single record's exact wire size upper-bounds its raw UTF-8 body.
    // Only a larger record needs the raw limit checked separately.
    if(multiple&&size>protocol.normalTextBytes&&protocol.largeMessage(message))return null;
    seen?.add(message.message_id);
  }
  const large=!multiple&&protocol.largeRequest(request,wireBytes);
  const extended=large&&protocol.extendedRequest(request,wireBytes);
  return {wireBytes,large,extended};
}
function validRequest(request){return requestMetadata(request)!==null;}
async function armRetry() {
  // A full queue must not postpone recovery indefinitely when collectors
  // keep retrying. Preserve an existing deadline.
  if (!await chrome.alarms.get(retryAlarm))
    await chrome.alarms.create(retryAlarm, {delayInMinutes: 1});
}
function indexPending(key, item, wireBytes) {
  // Store only bounded, validated revision identifiers, not text. This
  // lets retry admission locate a duplicate without rereading every body.
  const revisionIds = Array.isArray(item?.messages) && item.messages.length <= protocol.maxMessages &&
    item.messages.every(m => typeof m?.message_id === "string" &&
      /^[0-9a-f-]{36}-[0-9a-f]{64}$/.test(m.message_id))
    ? item.messages.map(m => m.message_id).join(",") : null;
  let units=pendingKeys.length;
  try{
    const bytes=wireBytes??protocol.requestWireSize(item);
    if(Number.isSafeInteger(bytes)&&bytes>0&&bytes<=protocol.maxLargeFrameBytes)
      units=Math.ceil(bytes/protocol.maxFrameBytes);
  }catch{}
  const metadata = {
    key,
    sequence: Number.isSafeInteger(item?.sequence) && item.sequence >= 0 ? item.sequence : 0,
    conversation: typeof item?.conversation === "string" ? item.conversation : null,
    revisionIds,units
  };
  pendingMetadata.set(key, metadata);
  return metadata;
}

async function removePending(key) {
  await chrome.storage.local.remove(key);
  pendingMetadata.delete(key);
}

async function storageKeys(){
  if(typeof chrome.storage.local.getKeys!=="function")return null;
  try{
    const keys=await chrome.storage.local.getKeys();
    return Array.isArray(keys)?keys:null;
  }catch{return null;}
}

async function queueState(reuseSingleBody = false) {
  let free, oldest, loaded, newest = 0;
  const epoch = approvalEpoch;
  const ordered = [];
  // Chrome 130+ can enumerate storage keys without materializing their
  // values. Most successful captures leave the durable queue empty.
  // Older browsers retain the bounded eight-slot compatibility path.
  const keys=await storageKeys();
  let occupied=keys?new Set(keys):null;
  // Legacy or failing getKeys: the common cold empty queue needs only
  // one aggregate size probe. Nonempty or failed probes still use the
  // original bounded per-slot body validation. Never use this shortcut
  // while the worker holds metadata for an existing batch.
  if(!occupied&&!pendingMetadata.size&&typeof chrome.storage.local.getBytesInUse==="function"){
    try{
      const bytes=await chrome.storage.local.getBytesInUse(pendingKeys);
      if(bytes===0&&!pendingMetadata.size)occupied=new Set();
    }catch{}
  }
  // A cold one-slot queue needs this body to rebuild ordering metadata.
  // Reuse it for replay without retaining bodies in the multi-slot case.
  const retainBody = reuseSingleBody && occupied && pendingKeys.filter(key=>occupied.has(key)).length===1;
  for (const key of pendingKeys) {
    if (occupied && !occupied.has(key)) {
      pendingMetadata.delete(key);
      if (key !== inFlightKey) free ??= key;
      continue;
    }
    // One worker owns queue writes. Rebuild only missing metadata from disk,
    // and leave message text in storage until a slot is actually delivered.
    let metadata = pendingMetadata.get(key);
    if (!metadata) {
      const item = (await chrome.storage.local.get(key))[key];
      if (item === undefined) { if (key !== inFlightKey) free ??= key; continue; }
      metadata = indexPending(key, item);
      if (retainBody) loaded = {slot:metadata,item,epoch};
    }
    lastSequence = Math.max(lastSequence, metadata.sequence);
    ordered.push(metadata);
    if (!oldest || metadata.sequence < oldest.sequence) oldest = metadata;
    newest = Math.max(newest, metadata.sequence);
  }
  ordered.sort((a,b)=>a.sequence-b.sequence);
  return {free, oldest, newest, ordered, loaded};
}
async function alreadyQueued(ordered, request) {
  const ids=request.messages.map(m=>m.message_id).join(",");
  for(const metadata of ordered){
    if(metadata.conversation!==request.conversation||metadata.revisionIds!==ids)continue;
    const item=(await chrome.storage.local.get(metadata.key))[metadata.key];
    if(!item||item.conversation!==request.conversation||
      (Number.isSafeInteger(item.sequence)&&item.sequence>=0?item.sequence:0)!==metadata.sequence||
      !Array.isArray(item.messages)||item.messages.length!==request.messages.length)continue;
    // Never trust an identifier alone: native validation checks the
    // content digest, so retries must also match the actual stored text.
    if(request.messages.every((m,i)=>{
      const other=item.messages[i];
      return other?.message_id===m.message_id&&Object.keys(other).length===3&&
        other.role===m.role&&other.text===m.text&&other.text_b64===m.text_b64;
    }))return true;
  }
  return false;
}
async function discardConversation(conversation) {
  let discarded=false;
  for (const metadata of (await queueState()).ordered) {
    if (metadata.conversation === conversation) {
      await removePending(metadata.key);
      discarded = true;
    }
  }
  return discarded;
}
async function recheckConversation(conversation) {
  for(const tab of await chrome.tabs.query({url:"https://chatgpt.com/*"})){
    if(tab.id===undefined||protocol.conversationId(tab.url)!==conversation)continue;
    // Only active collectors accept recheck; never enable paused tabs.
    await boundedCollectorMessage(tab.id,{type:"recheckCapture",conversation});
  }
}
async function retireCapture(conversation) {
  retiringConversation=conversation;
  approvalEpoch++;
  try {
    await discardConversation(conversation);
    for (const tab of await chrome.tabs.query({url: "https://chatgpt.com/*"})) {
      if (tab.id === undefined || protocol.conversationId(tab.url) !== conversation) continue;
      const stopped = await boundedCollectorMessage(tab.id,{type:"retireCapture",conversation});
      if (stopped === true) await showStatus(tab.id, "retired").catch(() => {});
    }
  } finally {
    retiringConversation=undefined;
  }
}
// Called only under importBusy. A successful archive acknowledgement is
// required before discarding a still-approved pending batch. A failed
// acknowledgement is safe to replay with the same content revision IDs.
async function drainOne(metadata, loaded, validated) {
  inFlightKey=metadata.key;
  try{return await drainReserved(metadata, loaded, validated);}
  finally{inFlightKey=undefined;}
}
async function drainReserved({key, sequence, conversation}, loaded, validated) {
  const epoch = approvalEpoch;
  if (selectionChange) { await armRetry(); return false; }
  const pending = loaded ?? (await chrome.storage.local.get(key))[key];
  if (pending === undefined) {
    pendingMetadata.delete(key);
    return "progress";
  }
  const actual=Number.isSafeInteger(pending?.sequence)&&pending.sequence>=0?pending.sequence:0;
  const actualConversation = typeof pending?.conversation === "string" ? pending.conversation : null;
  if (actual !== sequence || actualConversation !== conversation) {
    pendingMetadata.delete(key);
    await armRetry();
    return false;
  }
  await trustedStorage();
  // Replay validates the stored frame. Immediate delivery already holds
  // the exact validated payload that this worker just persisted.
  const wire={conversation:pending.conversation,messages:pending.messages};
  if (!validated && !validRequest(wire)) {
    if (selectionChange || epoch !== approvalEpoch) { await armRetry(); return false; }
    await removePending(key);
    return "progress";
  }
  await armRetry();
  // Check after the last asynchronous preparation step before calling native.
  if (selectionChange || epoch !== approvalEpoch) return false;
  const allowed = await durableApproved(pending.conversation);
  if (selectionChange || epoch !== approvalEpoch) return false;
  if (!allowed) {
    await removePending(key);
    return "progress";
  }
  const receipt = await nativeImport(wire);
  if (receipt?.ok === false && receipt.retired === true) {
    await retireCapture(pending.conversation);
    return "progress";
  }
  if (receipt?.ok !== true) return false;
  await removePending(key);
  return "progress";
}
async function drainPending(staged) {
  // Allow one immediate follow-up snapshot after a successful drain.
  // Never spin on failures or process more than eight slots in a wake.
  let remaining=pendingKeys.length;
  for(let pass=0;pass<2;pass++){
    stagedDuringImport=false;
    // The serialized admission already established that this was the only
    // slot. Use that snapshot only while its approval and metadata are current.
    const immediate = pass===0 && staged && staged.epoch===approvalEpoch &&
      pendingMetadata.get(staged.slot.key)===staged.slot;
    const {ordered, loaded} = immediate ? {ordered:[staged.slot],loaded:staged} : await queueState(true);
    for (const metadata of ordered) {
      if(stageBusy||remaining===0){await armRetry();return false;}
      remaining--;
      const currentBody = loaded?.slot===metadata && loaded.epoch===approvalEpoch &&
        pendingMetadata.get(metadata.key)===metadata;
      const result = await drainOne(metadata, currentBody ? loaded.item : undefined, immediate && currentBody);
      if (result !== "progress") return false;
    }
    if(stageBusy){await armRetry();return true;}
    if(!stagedDuringImport)break;
    if(pass===1||remaining===0){await armRetry();return true;}
  }
  if(stageBusy||stagedDuringImport){await armRetry();return true;}
  stageBusy=true;
  try{await chrome.alarms.clear(retryAlarm);}
  finally{stageBusy=false;}
  return true;
}
async function recoverPending(staged) {
  if (importBusy||stageBusy) { await armRetry(); return; }
  importBusy = true;
  try { await drainPending(staged); }
  catch { await armRetry().catch(() => {}); }
  finally { importBusy = false; }
}
const states = {
  off: ["", "Local capture is off. Open Chat Capture for controls.", "#454545"],
  watching: ["ON", "Local capture is on. Open Chat Capture for controls.", "#276438"],
  waiting: ["ON", "Local capture on. Waiting for supported rendered messages.", "#276438"],
  retry: ["!", "Local archive unavailable. Capture will retry while this tab stays open.", "#9b311b"],
  limited: ["!", "Some page content was skipped due to capture limits or unsupported message formatting.", "#9b311b"],
  buffered: ["ON", "Latest batch entered the local retry buffer. Check the archive for delivery.", "#276438"],
  retired: ["!", "The local archive retired this conversation. Enable it in the bridge before resuming capture.", "#9b311b"],
  unsupported: ["!", "Open a ChatGPT conversation to enable local capture.", "#9b311b"]
};

async function showStatus(tabId, state) {
  const [text, title, color] = states[state];
  await Promise.all([
    chrome.action.setBadgeText({tabId, text}),
    chrome.action.setBadgeBackgroundColor({tabId, color}),
    chrome.action.setTitle({tabId, title})
  ]);
}

function injectCollector(tabId) {
  return chrome.scripting.executeScript({target: {tabId}, files: ["protocol.js", "collector.js"]});
}
async function startCollector(tabId, message, epoch = approvalEpoch, stillCurrent = () => true) {
  const preferences = await readPreferences();
  if (message.type === "startRemembered" && (epoch !== approvalEpoch || !stillCurrent())) return false;
  return chrome.tabs.sendMessage(tabId, {...message, preferences: savedPreferences ?? preferences}, {frameId: 0});
}
function resume(tabId, url, reenable = false) {
  const conversation = protocol.conversationId(url);
  if (!conversation) return Promise.resolve();
  return resumeConversation(tabId,conversation,reenable);
}
// Internal only: callers have validated an actual ChatGPT route. The
// approval epoch and collector route checks below are still authoritative.
function resumeConversation(tabId,conversation,reenable=false){
  const epoch=approvalEpoch;
  const previous=resumingTabs.get(tabId);
  if(previous?.conversation===conversation&&previous.epoch===epoch&&(!reenable||previous.reenable))return previous.promise;
  const job={conversation,epoch,reenable};
  resumingTabs.set(tabId,job);
  let timer;
  job.promise=Promise.race([resumeOnce(tabId,job),new Promise(resolve=>{
    timer=setTimeout(resolve,resumeDeadlineMs);
  })]).finally(()=>{
    clearTimeout(timer);
    if(resumingTabs.get(tabId)===job)resumingTabs.delete(tabId);
  });
  return job.promise;
}
async function resumeOnce(tabId,job){
  const {conversation,epoch,reenable}=job;
  const current=()=>resumingTabs.get(tabId)===job&&epoch===approvalEpoch;
  if (!await approved(conversation) || !current()) return;
  // Most activation events revisit an existing collector. Try the small
  // idempotent message before parsing/injecting two scripts again.
  const message = {type: "startRemembered", conversation, ...(reenable ? {reenable: true} : {})};
  if (await startCollector(tabId, message, epoch, current).catch(() => false) === true) return;
  if (!current()) return;
  await injectCollector(tabId);
  // Revocation or a preference change can occur while Chrome injects.
  if (!current() || !await approved(conversation) || !current()) return;
  await startCollector(tabId, message, epoch, current);
}
function loadedForResume(tab){
  return tab&&!tab.discarded&&!tab.frozen&&(tab.status===undefined||tab.status==="complete");
}
// Start already authorized, already loaded conversations on explicit
// broad-mode enable or browser startup. Never wake frozen/discarded
// tabs, navigate, or create tabs. Cap each event's fan-out.
function resumeLoadedTabs(skipId){
  const epoch=approvalEpoch;
  if(automaticResumePass?.epoch===epoch)return automaticResumePass.promise;
  const pass={epoch};
  automaticResumePass=pass;
  pass.promise=resumeLoadedPass(skipId,epoch).finally(()=>{
    if(automaticResumePass===pass)automaticResumePass=undefined;
  });
  return pass.promise;
}
async function resumeLoadedPass(skipId,epoch){
  if(!await chrome.permissions.contains(captureOrigin)||revocationBusy)return;
  const snapshot=await approvalSnapshot();
  if(!snapshot.opened&&!snapshot.remembered.length)return;
  const tabs=await chrome.tabs.query({url:"https://chatgpt.com/*"});
  const eligible=[];
  for(const tab of tabs){
    if(epoch!==approvalEpoch||revocationBusy||eligible.length>=maxAutomaticResumeTabs)break;
    if(tab.id===undefined||tab.id===skipId||!loadedForResume(tab))continue;
    const conversation=protocol.conversationId(tab.url);
    if(!conversation||
      !allowedBy(snapshot,conversation))continue;
    eligible.push({tab,conversation});
  }
  let cursor=0;
  async function consume(){
    while(epoch===approvalEpoch&&!revocationBusy&&cursor<eligible.length){
      const {tab,conversation}=eligible[cursor++];
      // Revalidate live tab metadata where the API is available, since
      // another tab may have navigated during an earlier resume.
      const fresh=chrome.tabs.get?await chrome.tabs.get(tab.id).catch(()=>null):tab;
      if(epoch!==approvalEpoch||revocationBusy)return;
      if(!loadedForResume(fresh)||fresh.id!==tab.id||
        (chrome.tabs.get&&protocol.conversationId(fresh.url)!==conversation))continue;
      await resumeConversation(tab.id,conversation).catch(()=>{});
    }
  }
  await Promise.all(Array.from({length:Math.min(automaticResumeWorkers,eligible.length)},consume));
}
// Revisit an already loaded tab without forcing reload or navigation.
chrome.tabs.onActivated?.addListener(({tabId}) => {
  void chrome.tabs.get(tabId).then(tab=>loadedForResume(tab)?resume(tabId,tab.url):undefined).catch(()=>{});
});
async function stopAllAutomatic() {
  // Keep archived records and explicit exclusions. Stop admission before
  // clearing temporary pending data, and never activate tabs or navigate.
  await chrome.storage.local.set({[openedKey]:false,[rememberedKey]:[],[durableKey]:[]});
  for (const key of pendingKeys) await removePending(key);
  await chrome.alarms?.clear(retryAlarm);
  let stopUnacknowledged=0;
  await forLoadedTabs(await chrome.tabs.query({url:"https://chatgpt.com/*"}),async tab=>{
    if (tab.id === undefined) return;
    const ack=await boundedCollectorMessage(tab.id,{type:"revokeRemembered"});
    if(ack===statusTimedOut){stopUnacknowledged++;return;}
    await showStatus(tab.id,"off").catch(()=>{});
  });
  return {stopUnacknowledged};
}
// Bound the number of simultaneous browser IPC operations. No navigation
// or injection; approval removal is committed before dispatch begins.
async function forLoadedTabs(tabs,operation){
  let cursor=0;
  async function worker(){while(cursor<tabs.length)await operation(tabs[cursor++]);}
  await Promise.all(Array.from({length:Math.min(4,tabs.length)},worker));
}
chrome.tabs.onUpdated.addListener((id, change, tab) => {
  if (change.status === "loading") {
    resumingTabs.delete(id);
    void showStatus(id, "off").catch(() => {});
  }
  if(change.url&&resumingTabs.get(id)?.conversation!==protocol.conversationId(change.url))resumingTabs.delete(id);
  if ((change.status === "complete" || change.url || change.frozen===false || change.discarded===false) && loadedForResume(tab)) void resume(id, change.url ?? tab.url).catch(() => {});
});
chrome.tabs.onRemoved?.addListener(id=>resumingTabs.delete(id));
chrome.permissions?.onRemoved?.addListener(removed => {
  // A real host-removal event is authoritative even if the user
  // immediately grants the site permission again. Do not revive old
  // approvals or pending text under the newly granted permission.
  if(removed&&!removed.origins?.includes(captureOrigin.origins[0]))return;
  approvalEpoch++;
  if(revocationBusy)return;
  revocationBusy=true;
  void (async () => {
    if (!removed&&await chrome.permissions.contains(captureOrigin)) return;
    await selectionFinished;
    await chrome.storage.local.remove(rememberedKey);
    await chrome.storage.local.remove(durableKey);
    await chrome.storage.local.remove(openedKey);
    for (const key of pendingKeys) await removePending(key);
    await chrome.alarms?.clear(retryAlarm);
    await forLoadedTabs(await chrome.tabs.query({}),async tab=>{
      if (tab.id !== undefined) await boundedCollectorMessage(tab.id,{type:"revokeRemembered"});
    });
  })().catch(() => {}).finally(()=>{revocationBusy=false;});
});

chrome.runtime.onInstalled?.addListener(({reason}) => {
  chrome.contextMenus.create({id: "remember-capture", title: "Automatically capture this conversation", contexts: ["action"]});
  chrome.contextMenus.create({id: "durable-capture", title: "Automatically capture with local disk retry buffer", contexts: ["action"]});
  chrome.contextMenus.create({id: "forget-capture", title: "Stop automatic capture of this conversation", contexts: ["action"]});
  chrome.contextMenus.create({id:"opened-capture",title:"Automatically capture opened chats in this browser (local disk)",contexts:["action"]});
  chrome.contextMenus.create({id:"stop-all-capture",title:"Stop all automatic capture and discard pending batches",contexts:["action"]});
  if (reason === "update") void resumeLoadedTabs().catch(() => {});
});
chrome.runtime.onStartup?.addListener(() => {
  void recoverPending();
  void resumeLoadedTabs().catch(()=>{});
});
chrome.alarms?.onAlarm.addListener(alarm => {
  if (alarm.name === retryAlarm) void recoverPending();
});
// The one-shot alarm may be lost across browser/extension restart.
if (chrome.alarms && chrome.storage?.local) {
  void (async () => {
    await trustedStorage();
    await recoverPending();
  })().catch(() => {});
}
const selectionActions=["remember-capture","durable-capture","forget-capture","opened-capture","include-capture","disable-opened","stop-all-capture"];
async function changeSelection(action, tab, {requestPermission = false, conversation = protocol.conversationId(tab?.url)} = {}) {
  if (selectionChange || revocationBusy || !selectionActions.includes(action)) return false;
  if (!conversation && !["stop-all-capture","opened-capture","disable-opened"].includes(action)) return false;
  selectionChange = true;
  let finishSelection;
  let resumeOpened=false;
  selectionFinished=new Promise(resolve=>finishSelection=resolve);
  approvalEpoch++;
  const selectionEpoch=approvalEpoch;
  try {
    if (action==="stop-all-capture") {
      return await stopAllAutomatic();
    }
    if(action==="disable-opened"){
      await chrome.storage.local.set({[openedKey]:false});
      const discarded=new Set();
      for(const {key,conversation} of (await queueState()).ordered){
        if(!await durableApproved(conversation)){
          await removePending(key);
          if(conversation!==null)discarded.add(conversation);
        }
      }
      if(!(await queueState()).oldest)await chrome.alarms?.clear(retryAlarm);
      for(const candidate of await chrome.tabs.query({url:"https://chatgpt.com/*"})){
        const id=protocol.conversationId(candidate.url);
        if(candidate.id===undefined||!id)continue;
        if(!await approved(id))await boundedCollectorMessage(candidate.id,{type:"stopRemembered",conversation:id});
        else if(discarded.has(id))await boundedCollectorMessage(candidate.id,{type:"recheckCapture",conversation:id});
      }
      return true;
    }
    if(action==="include-capture"){
      if(!await chrome.permissions.contains(captureOrigin)||!await openedEnabled())return false;
      await chrome.storage.local.set({[excludedKey]:(await selections(excludedKey)).filter(id=>id!==conversation)});
      if(tab?.id!==undefined)await resume(tab.id,tab.url,true);
      return true;
    }
    if (action==="opened-capture") {
      if (!await (requestPermission?chrome.permissions.request(captureOrigin):chrome.permissions.contains(captureOrigin))) return false;
      await trustedStorage();
      await chrome.storage.local.set({[openedKey]:true});
      resumeOpened=true;
      return true;
    }
    if (action !== "forget-capture") {
      // Request only in the explicit context-menu user gesture.
      if (!await (requestPermission?chrome.permissions.request(captureOrigin):chrome.permissions.contains(captureOrigin))) return false;
      const ids = await remembered();
      const durable = await selections(durableKey);
      if (!ids.includes(conversation) && ids.length>=maxRemembered) return false;
      if (action==="durable-capture" && !durable.includes(conversation) && durable.length>=maxRemembered) return false;
      await trustedStorage();
      await chrome.storage.local.set({
        [excludedKey]:(await selections(excludedKey)).filter(id=>id!==conversation),
        [rememberedKey]:ids.includes(conversation)?ids:[...ids,conversation],
        [durableKey]:action==="durable-capture"?(durable.includes(conversation)?durable:[...durable,conversation]):durable.filter(id=>id!==conversation)
      });
      // Switching to memory-only capture must not leave disk batches
      // unless the explicitly enabled browser-wide durable mode applies.
      if (action==="remember-capture" && !await openedEnabled() && await discardConversation(conversation)) await recheckConversation(conversation);
      if (tab?.id!==undefined) await resume(tab.id, tab.url, true);
    } else {
      if (await openedEnabled()) {
        const excluded=await selections(excludedKey);
        if (!excluded.includes(conversation)) {
          if (excluded.length>=maxRemembered) {
            // Never silently evict an exclusion. Fail closed instead.
            await stopAllAutomatic();
            if(tab?.id!==undefined) await showStatus(tab.id,"limited");
            return false;
          }
          await chrome.storage.local.set({[excludedKey]:[...excluded,conversation]});
        }
      }
      const ids = (await remembered()).filter((id) => id !== conversation);
      await chrome.storage.local.set({[rememberedKey]: ids});
      await chrome.storage.local.set({[durableKey]: (await selections(durableKey)).filter(id => id !== conversation)});
      await discardConversation(conversation);
      if (!(await queueState()).oldest) await chrome.alarms?.clear(retryAlarm);
      const tabs = await chrome.tabs.query({url: "https://chatgpt.com/*"});
      for (const candidate of tabs) {
        if (candidate.id === undefined || protocol.conversationId(candidate.url) !== conversation) continue;
        const ack=await boundedCollectorMessage(candidate.id,{type:"stopRemembered",conversation});
        if(ack!==statusTimedOut)await showStatus(candidate.id,"off").catch(()=>{});
      }
    }
    return true;
  } catch { if(tab?.id!==undefined) await showStatus(tab.id, "retry").catch(() => {}); return false; }
  finally {
    selectionChange = false;finishSelection();
    // Approval is committed before the finite recovery pass. A stalled
    // tab must not block capture admission or later permission changes.
    if(resumeOpened&&selectionEpoch===approvalEpoch&&!revocationBusy){
      if(tab?.id!==undefined)await resume(tab.id,tab.url,true).catch(()=>{});
      if(selectionEpoch===approvalEpoch&&!revocationBusy)await resumeLoadedTabs(tab?.id).catch(()=>{});
    }
  }
}
chrome.contextMenus?.onClicked.addListener(async (info, tab) => {
  await changeSelection(info.menuItemId, tab, {requestPermission: true});
});

async function popupState(tab, conversation) {
  if (!conversation) return {
    eligible: false, state: "unsupported", active: false, remembered: false, durable: false, opened: false
  };
  const status = await loadedCollectorState(tab.id,conversation);
  if(status===statusTimedOut)return {error:"Capture status unknown: the collector did not acknowledge within one second.",statusUnknown:true};
  const hasPermission = await chrome.permissions.contains(captureOrigin);
  const snapshot=hasPermission?await approvalSnapshot():{opened:false,excluded:[],remembered:[],durable:[]};
  const opened = snapshot.opened;
  const excluded = snapshot.excluded.includes(conversation);
  const approvedHere = !excluded && snapshot.remembered.includes(conversation);
  const diagnostics = {};
  for (const key of ["scanned","roleElements","identifiedElements","timelineUnits","timelineIds","transcriptItems","candidates","submitted","committed","buffered","fingerprintHits","fingerprintMisses","completedSweeps","limitedSweeps","unconfirmed","packedWireAcknowledgements"]) {
    const value = status?.diagnostics?.[key];
    if (Number.isSafeInteger(value) && value >= 0) diagnostics[key] = value;
  }
  if (["scan","delivery"].includes(status?.diagnostics?.failure)) diagnostics.failure = status.diagnostics.failure;
  if(status?.diagnostics?.coverageUnacknowledged===true)diagnostics.coverageUnacknowledged=true;
  if(status?.diagnostics?.deliveryUnacknowledged===true)diagnostics.deliveryUnacknowledged=true;
  if(status?.diagnostics?.encodingUnavailable===true)diagnostics.encodingUnavailable=true;
  if(status?.diagnostics?.largeUnavailable===true)diagnostics.largeUnavailable=true;
  if(status?.diagnostics?.extendedUnavailable===true)diagnostics.extendedUnavailable=true;
  const history = status?.history;
  const historyStatus = historyPhases.has(history?.phase) && Number.isSafeInteger(history.steps)
    && history.steps >= 0 && history.steps <= 48
    ? {phase: history.phase, steps: history.steps, limited: history.limited === true} : undefined;
  return {
    eligible: true,
    conversation,
    state: Object.hasOwn(states, status?.state) ? status.state : "off",
    active: status?.active === true,
    remembered: approvedHere,
    excluded,
    durable: (opened && !excluded) || (approvedHere && snapshot.durable.includes(conversation)),
    opened,
    diagnostics,
    ...(historyStatus ? {history: historyStatus} : {})
  };
}

function archiveStatus(archive, savedMessages = null, retired = false) {
  return {archive, savedMessages, retired};
}

async function checkPopupArchive(tab, conversation) {
  if (!conversation) return archiveStatus("unsupported");
  if (archiveChecking) return archiveStatus("unavailable");
  archiveChecking = true;
  try {
    let receipt;
    try {
      receipt = await boundedNativeDiagnostic({type: "status", conversation});
    } catch (error) {
      return archiveStatus(/native messaging host.*not found/i.test(error?.message ?? "")
        ? "missing_helper" : "unavailable");
    }
    if (protocol.conversationId((await chrome.tabs.get(tab.id)).url) !== conversation) {
      return archiveStatus("unsupported");
    }
    if (receipt?.ok !== true || !Number.isSafeInteger(receipt.savedMessages) || receipt.savedMessages < 0) {
      return archiveStatus("unavailable");
    }
    const result=archiveStatus("ready", receipt.savedMessages, receipt.retired === true);
    if (receipt.savedMessages === 0 && receipt.retired !== true) {
      const rescan=await boundedCollectorMessage(tab.id,{type:"rescanCapture",conversation});
      if(rescan===statusTimedOut)result.rescanUnacknowledged=true;
    }
    return result;
  } finally {
    archiveChecking = false;
  }
}

async function handlePopupHistory(tab, conversation, {action, conversation: expected}) {
  if (expected !== conversation) return {error: "The active conversation changed."};
  if (!conversation || !["start", "start-extended", "stop"].includes(action)) return {error: "Open an actively captured chat first."};
  if (action === "stop") {
    const stopped=await boundedCollectorMessage(tab.id,{type:"stopCaptureHistory",conversation});
    if(stopped===statusTimedOut)return {error:"History stop unacknowledged; scrolling state is unknown.",statusUnknown:true};
    if(stopped!==true)return {error:"Could not confirm history scrolling stopped."};
    return popupState(tab, conversation);
  }
  const epoch = approvalEpoch;
  const collector = await loadedCollectorState(tab.id,conversation);
  if(collector===statusTimedOut)return {error:"Capture status unknown; history scrolling was not started.",statusUnknown:true};
  if (collector?.active !== true || tab.discarded || tab.frozen) return {error: "Start capture in this chat first."};
  await chrome.scripting.executeScript({target: {tabId: tab.id, frameIds: [0]}, files: ["history-sweep.js"]});
  const [active] = await chrome.tabs.query({active: true, lastFocusedWindow: true});
  if (active?.id !== tab.id || protocol.conversationId(active?.url) !== conversation) {
    return {error: "The active conversation changed."};
  }
  if (epoch !== approvalEpoch || revocationBusy) return {error: "Capture permissions changed. Try again from this chat."};
  const started = await boundedCollectorMessage(tab.id, {type: "startCaptureHistory", conversation,
    mode: action==="start-extended"?"extended":"standard"});
  if(started===statusTimedOut)return {error:"History start unacknowledged; scrolling state is unknown.",statusUnknown:true};
  if (started !== true) return {error: "Keep this chat visible and wait for the response to finish."};
  return popupState(active, conversation);
}

async function handlePopup(message) {
  const [tab] = await chrome.tabs.query({active: true, lastFocusedWindow: true});
  if (!tab || tab.id !== message.tabId) return {error: "The active tab changed. Open Chat Capture again."};
  const conversation = protocol.conversationId(tab.url);
  if(message.type==="capture-popup-inventory"){
    if(!conversation||message.conversation!==conversation||Object.keys(message).length!==3||tab.frozen||tab.discarded||archiveChecking||revocationBusy||selectionChange)return {error:"Open an active captured conversation first."};
    const epoch=approvalEpoch;
    archiveChecking=true;
    try{
      const inventory=await boundedCollectorMessage(tab.id,{type:"visibleHistoryInventory",conversation});
      if(!Array.isArray(inventory?.ids)||inventory.ids.length>32||typeof inventory.limited!=="boolean"||new Set(inventory.ids).size!==inventory.ids.length||inventory.ids.some(id=>!protocol.isCanonicalConversationId(id)))return {error:"Visible history inspection unavailable."};
      const [active]=await chrome.tabs.query({active:true,lastFocusedWindow:true});
      if(active?.id!==tab.id||protocol.conversationId(active.url)!==conversation||epoch!==approvalEpoch)return {error:"The active conversation or approval changed."};
      if(!inventory.ids.length)return {ok:true,discovered:0,committed:0,empty:0,retired:0,limited:inventory.limited};
      const receipt=await boundedNativeDiagnostic({type:"status-batch",conversations:inventory.ids}).catch(()=>null);
      const [after]=await chrome.tabs.query({active:true,lastFocusedWindow:true});
      if(after?.id!==tab.id||protocol.conversationId(after.url)!==conversation||epoch!==approvalEpoch)return {error:"The active conversation or approval changed."};
      if(receipt?.ok!==true||!Array.isArray(receipt.rows)||receipt.rows.length!==inventory.ids.length||!receipt.rows.every((r,i)=>r?.conversation===inventory.ids[i]&&Number.isSafeInteger(r.savedMessages)&&r.savedMessages>=0&&typeof r.retired==="boolean"))return {ok:true,discovered:inventory.ids.length,limited:inventory.limited,archiveUnavailable:true};
      return {ok:true,discovered:inventory.ids.length,limited:inventory.limited,committed:receipt.rows.filter(r=>r.savedMessages>0).length,empty:receipt.rows.filter(r=>r.savedMessages===0).length,retired:receipt.rows.filter(r=>r.retired).length};
    }catch{return {error:"Visible history inspection unavailable."};}finally{archiveChecking=false;}
  }
  if (message.type === "capture-popup-check") return checkPopupArchive(tab, conversation);
  if (message.type === "capture-popup-history") return handlePopupHistory(tab, conversation, message);
  if (message.type==="capture-popup-rescan"){
    const rescanned=conversation?await boundedCollectorMessage(tab.id,{type:"recheckCapture",conversation}):null;
    if(rescanned===statusTimedOut)return {error:"Rescan unacknowledged; inspect capture status before retrying.",statusUnknown:true};
    if(rescanned!==true)
      return {error:"Start capture before rescanning."};
    return popupState(tab,conversation);
  }
  if (message.type === "capture-popup-mode") {
    if (!await changeSelection(message.action,tab)) return {error:"Capture setting was not changed."};
    return popupState(tab,conversation);
  }
  const current = await popupState(tab, conversation);
  if(current.error)return current;
  if (message.type !== "capture-popup-toggle" || !conversation) return current;
  if (current.active) {
    const paused=await boundedCollectorMessage(tab.id,{type:"pauseCapture",conversation});
    if(paused===statusTimedOut)return {error:"Capture pause unacknowledged; capture status is unknown.",statusUnknown:true};
    if (paused !== true) {
      return {error: "The chat changed. Open Chat Capture again."};
    }
  } else if (await approved(conversation)) {
    await resume(tab.id, tab.url, true);
  } else {
    const start = {type: "startCapture", conversation};
    if (await startCollector(tab.id, start).catch(() => false) !== true) {
      await injectCollector(tab.id);
      if (await startCollector(tab.id, start) !== true) return {error: "The chat changed. Open Chat Capture again."};
    }
  }
  return popupState(tab, conversation);
}

// Settings is a trusted extension page, never a content-script API.
// Read only bounded selection metadata and queue sizes, not message bodies.
async function queueUsage() {
  let queued=0,bytes=0;
  const keys=await storageKeys();
  if(keys){
    const occupied=new Set(keys);
    const slots=pendingKeys.filter(key=>occupied.has(key));
    queued=slots.length;
    if(queued)bytes=await chrome.storage.local.getBytesInUse(slots);
  }else{
    // Empty queues are common; on older Chromium builds one aggregate
    // metadata lookup can prove that every pending slot is absent.
    // Fall back to per-slot size reads on nonempty or uncertain results.
    try{
      if(await chrome.storage.local.getBytesInUse(pendingKeys)===0)return {queued:0,bytes:0};
    }catch{}
    const sizes=await Promise.all(pendingKeys.map(key=>chrome.storage.local.getBytesInUse(key)));
    for(const size of sizes){
      if(size>0){queued++;bytes+=size;}
    }
  }
  return {queued,bytes};
}
async function settingsState() {
  const [permitted, {remembered:ids,durable,excluded,opened}, preferences, {queued,bytes}] = await Promise.all([
    chrome.permissions.contains(captureOrigin), approvalSnapshot(), readPreferences(), queueUsage()
  ]);
  // Normalize the bounded metadata for keyed UI rows. Keep the existing
  // authorization snapshot untouched; duplicate IDs confer no new approval.
  const diskIds=new Set(durable);
  return {ok:true,permitted,opened:permitted&&opened,
    remembered:[...new Set(ids)].map(id=>({id,durable:diskIds.has(id)})),excluded:[...new Set(excluded)],
    queued,bytes,capacity:pendingKeys.length,busy:importBusy||stageBusy,preferences};
}

async function savePreferences(preferences) {
  if (savingPreferences) return {error: "Capture preferences are already being saved."};
  if (Object.keys(preferences ?? {}).length !== 2
      || !["balanced", "low-impact"].includes(preferences.profile)
      || typeof preferences.background !== "boolean") return {error: "Invalid capture preferences."};
  savingPreferences = true;
  try {
    const updated = protocol.capturePreferences(preferences);
    await trustedStorage();
    await chrome.storage.local.set({[preferencesKey]: updated});
    savedPreferences = updated;
    preferencesRequest = undefined;
    let preferencesUnacknowledged=0;
    await forLoadedTabs(await chrome.tabs.query({url: "https://chatgpt.com/*"}).catch(() => []),async tab=>{
      const conversation = protocol.conversationId(tab.url);
      if (tab.id === undefined || !conversation || tab.discarded || tab.frozen) return;
      // This message only updates an existing collector. It cannot activate capture.
      if(await boundedCollectorMessage(tab.id,{type:"capturePreferences",conversation,preferences:updated})===statusTimedOut)preferencesUnacknowledged++;
    });
    return {...await settingsState(),preferencesUnacknowledged};
  } finally {
    savingPreferences = false;
  }
}

async function settingsArchive(message) {
  if (Object.keys(message).length !== 1) return {error: "Invalid archive folder request."};
  if (archiveChecking) return {error: "An archive check is already running."};
  const reveal = message.type === "capture-settings-reveal";
  const health = message.type === "capture-settings-health";
  archiveChecking = true;
  try {
    const result = await boundedNativeDiagnostic({
      type: reveal ? "reveal-archive" : health ? "archive-health" : "archive-location"
    });
    if(result===nativeTimedOut)return {error:"The local capture helper timed out; the outcome is unknown."};
    if (result?.ok !== true) return {error: "Check that the local capture helper and bridge are up to date."};
    if (reveal) return {ok: true};
    if (health) {
      const report={ok:true};
      for(const key of ["transcripts_enabled","persistent_memory_enabled","recall_allowed"]){
        if(typeof result[key]!=="boolean")return {error:"Invalid local memory report."};
        report[key]=result[key];
      }
      const archiveAllowed=result.archive_recall_allowed??null;
      if(archiveAllowed!==null&&typeof archiveAllowed!=="boolean")return {error:"Invalid archive policy."};
      report.archive_recall_allowed=archiveAllowed;
      const capacityAllowed=archiveAllowed??report.recall_allowed;
      for(const key of ["transcript_records","conversations","browser_records","browser_conversations"]){
        const value=result[key];
        if(value!==null&&(!Number.isSafeInteger(value)||value<0))return {error:"Invalid local memory report."};
        report[key]=report.recall_allowed?value:null;
      }
      for(const key of ["archive_quota_bytes","database_bytes","reusable_page_bytes","browser_message_ids","browser_edited_ids","browser_unrecognized_records"]){
        const value=result[key]??null;
        if(value!==null&&(!Number.isSafeInteger(value)||value<0))return {error:"Invalid archive capacity."};
        const permitted=key==="archive_quota_bytes"||(key.startsWith("browser_")?report.recall_allowed:capacityAllowed);
        report[key]=permitted?value:null;
      }
      if(result.over_quota!=null&&typeof result.over_quota!=="boolean")return {error:"Invalid archive capacity."};
      report.over_quota=capacityAllowed?(result.over_quota??null):null;
      return report;
    }
    const {directory, exists, revealSupported} = result;
    // The native host validates against its local Path implementation.
    // Accept absolute POSIX, Windows drive-rooted and ordinary UNC paths.
    // This is display metadata, never an arbitrary path execution request.
    if (typeof directory !== "string" || directory.includes("\0")
        || !(directory.startsWith("/") || /^[A-Za-z]:[\\/]/.test(directory) || /^\\\\[^\\/?]+\\[^\\/?]+(?:\\|$)/.test(directory))
        || typeof exists !== "boolean" || typeof revealSupported !== "boolean") {
      return {error: "The local helper returned an invalid archive folder."};
    }
    return {ok: true, directory, exists, revealSupported};
  } catch (error) {
    return {error: /native messaging host.*not found/i.test(error?.message ?? "")
      ? "Install the local capture helper to find the archive folder."
      : "The local capture helper is unavailable."};
  } finally {
    archiveChecking = false;
  }
}

// A tab can freeze between enumeration and a status request. Bound
// read-only status waits; a timeout is not evidence that capture is off.
const statusTimedOut=Symbol("status timed out");
async function boundedCollectorMessage(tabId,message){
  let timer;
  try{
    return await Promise.race([
      chrome.tabs.sendMessage(tabId,message,{frameId:0}).catch(()=>null),
      new Promise(resolve=>{timer=setTimeout(()=>resolve(statusTimedOut),1000);})
    ]);
  }finally{clearTimeout(timer);}
}

// A native port confines the host's lifetime to this request, including
// diagnostics and capability probes. A timeout is never an archive receipt.
async function requestNative(request, deadlineMs){
  if(typeof chrome.runtime.connectNative!=="function"){
    let timer;
    try{
      return await Promise.race([
        chrome.runtime.sendNativeMessage(nativeHost,request),
        new Promise(resolve=>{timer=setTimeout(()=>resolve(nativeTimedOut),deadlineMs);})
      ]);
    }finally{clearTimeout(timer);}
  }
  return new Promise((resolve,reject)=>{
    let port,timer,settled=false;
    const finish=(complete,value)=>{
      if(settled)return;
      settled=true;clearTimeout(timer);
      try{port?.disconnect();}catch{}
      complete(value);
    };
    try{
      port=chrome.runtime.connectNative(nativeHost);
      port.onMessage.addListener(receipt=>finish(resolve,receipt));
      port.onDisconnect.addListener(()=>{
        const error=chrome.runtime.lastError;
        if(!settled)finish(reject,new Error(error?.message||"The native helper disconnected."));
      });
      timer=setTimeout(()=>finish(resolve,nativeTimedOut),deadlineMs);
      port.postMessage(request);
    }catch(error){finish(reject,error);}
  });
}

function boundedNativeDiagnostic(request){return requestNative(request,nativeDiagnosticDeadlineMs);}
function nativeImport(request){return requestNative(request,nativeImportDeadlineMs).catch(()=>null);}

// The installed helper is copied independently of the extension. Probe
// only when necessary, before a new-format payload can occupy the FIFO.
async function packedCaptureCapability(large=false,extended=false){
  const receipt=await requestNative({type:extended?"extended-capture-capabilities":large?"large-capture-capabilities":"capture-capabilities"},5000).catch(()=>null);
  if(large){
    if(receipt?.ok===true&&receipt.maxTextBytes===(extended?protocol.maxTextBytes:protocol.legacyTextBytes))return true;
    // Only explicit incompatibility can tell the collector to mark a gap.
    if(receipt?.ok===false&&["Expected a status request with one conversation ID.","The installed bridge does not support extended capture."].includes(receipt.error))return extended?"extended-unavailable":"large-unavailable";
    return false;
  }
  if(receipt?.ok===true&&receipt.packedText===true)return true;
  if(receipt?.ok===false&&receipt.error==="Expected a status request with one conversation ID.")return "encoding-unavailable";
  return false;
}
async function loadedCollectorState(tabId,conversation){return boundedCollectorMessage(tabId,{type:"captureState",conversation});}
function loadedTabState(tab){return tab.discarded?"discarded":tab.frozen?"frozen":
  tab.status==="loading"?"loading":tab.status!==undefined&&tab.status!=="complete"?"unavailable":"unknown";}

// Explicit paged inspection and bounded recovery of already loaded tabs.
// Only the resume action may inject, and only into automatically approved
// tabs. Never navigate, wake discarded/frozen tabs or override a pause.
async function loadedConversationStatus(mode="inspect",afterTabId=-1){
  if(loadedChecking)return {error:"A loaded-tab inspection is already running."};
  loadedChecking=true;
  try{
    const epoch=approvalEpoch;
    const permitted=async()=>!selectionChange&&!revocationBusy&&epoch===approvalEpoch&&await chrome.permissions.contains(captureOrigin)&&!selectionChange&&!revocationBusy&&epoch===approvalEpoch;
    if(!await permitted())return {ok:true,permitted:false,rows:[],remaining:0,nextAfterTabId:null};
    const snapshot=await approvalSnapshot();
    if(mode==="gap-recheck")await trustedStorage();
    const knownGaps=mode==="gap-recheck"?new Set(coverageRecords((await chrome.storage.local.get(coverageKey))[coverageKey]).filter(row=>row.gap).map(row=>row.conversation)):null;
    // Each query result is an immutable observation, not live tab state.
    // Parse its route once. Recovery still checks the fresh tab before
    // injection, and collectors still validate the conversation on receipt.
    const tabs=[];
    for(const tab of await chrome.tabs.query({url:"https://chatgpt.com/*"})){
      if(!Number.isSafeInteger(tab.id)||tab.id<=afterTabId)continue;
      const conversation=protocol.conversationId(tab.url);
      if(conversation&&(!knownGaps||knownGaps.has(conversation)))tabs.push({tab,conversation});
    }
    tabs.sort((a,b)=>a.tab.id-b.tab.id);
    const rows=[];
    let requested=0,attempted=0;
    const page=tabs.slice(0,mode==="gap-recheck"?maxResumeTabs:16);
    const inspected=new Map();
    if(mode==="inspect"){
      let cursor=0;
      async function probe(){
        while(epoch===approvalEpoch&&!revocationBusy&&cursor<page.length){
          const {tab,conversation}=page[cursor++];
          if(loadedTabState(tab)==="unknown")inspected.set(tab.id,await loadedCollectorState(tab.id,conversation));
        }
      }
      await Promise.all(Array.from({length:Math.min(4,page.length)},probe));
    }
    for(const {tab,conversation} of page){
      if(revocationBusy||epoch!==approvalEpoch)return {error:"Capture approvals changed; inspect again."};
      const row={conversation,approved:allowedBy(snapshot,conversation),
        state:loadedTabState(tab)};
      if(row.state==="unknown"){
        const status=mode==="inspect"?inspected.get(tab.id):await loadedCollectorState(tab.id,conversation);
        if(status===statusTimedOut)row.state="unresponsive";
        if(status&&Object.hasOwn(states,status.state)){
          row.state=status.state;
          row.active=status.active===true;
          if(status.paused===true)row.paused=true;
          for(const key of ["completedSweeps","limitedSweeps","committed","buffered","unconfirmed"]){
            const count=status.diagnostics?.[key];
            if(Number.isSafeInteger(count)&&count>=0)row[key]=count;
          }
          if(status.diagnostics?.coverageUnacknowledged===true)row.coverageUnacknowledged=true;
          if(status.diagnostics?.deliveryUnacknowledged===true)row.deliveryUnacknowledged=true;
          if(status.diagnostics?.largeUnavailable===true)row.largeUnavailable=true;
          if(status.diagnostics?.extendedUnavailable===true)row.extendedUnavailable=true;
          if((mode==="recheck"||mode==="gap-recheck")&&row.approved&&row.active&&!row.paused&&attempted<maxResumeTabs){
            if(!await permitted())return {error:"Capture approvals changed; some rechecks may already have been requested."};
            attempted++;
            const acknowledged=await boundedCollectorMessage(tab.id,{type:"recheckCapture",conversation});
            row.recheckRequested=acknowledged===true;
            if(acknowledged===statusTimedOut)row.recheckTimedOut=true;
            if(row.recheckRequested)requested++;
          }
        }
        if(mode==="resume"&&row.approved&&!row.active&&!row.paused&&row.state!=="retired"&&row.state!=="unresponsive"&&attempted<maxResumeTabs){
          if(!await permitted())return {error:"Capture approvals changed; some resumes may already have been requested."};
          const fresh=await chrome.tabs.get(tab.id).catch(()=>null);
          if(fresh&&fresh.id===tab.id&&!fresh.discarded&&!fresh.frozen&&
            (fresh.status===undefined||fresh.status==="complete")&&protocol.conversationId(fresh.url)===conversation){
            if(!await permitted())return {error:"Capture approvals changed; some resumes may already have been requested."};
            attempted++;
            await resume(tab.id,fresh.url).catch(()=>{});
            if(!await permitted())return {error:"Capture approvals changed; some resumes may already have been requested."};
            const resumed=await loadedCollectorState(tab.id,conversation);
            if(resumed===statusTimedOut)row.state="unresponsive";
            if(resumed?.active===true&&Object.hasOwn(states,resumed.state)){
              row.active=true;row.state=resumed.state;row.resumeRequested=true;requested++;
            }else row.resumeRequested=false;
          }
        }
      }
      rows.push(row);
    }
    if(!await permitted())return {error:"Capture approvals changed; inspect again."};
    const remaining=Math.max(0,tabs.length-rows.length);
    return {ok:true,permitted:true,rows,remaining,
      nextAfterTabId:remaining?tabs[rows.length-1].tab.id:null,...(mode!=="inspect"?{requested,attempted}: {})};
  }finally{loadedChecking=false;}
}
async function handleSettings(message){
  if(message.type==="capture-settings-state"){
    if(Object.keys(message).length!==1)return {error:"Invalid status request."};
    return settingsState();
  }
  if(message.type==="capture-settings-coverage"){
    if(Object.keys(message).some(key=>key!=="type"&&key!=="offset")||
      (Object.hasOwn(message,"offset")&&(!Number.isSafeInteger(message.offset)||message.offset<0||message.offset>=maxCoverage)))return {error:"Invalid coverage page."};
    return coverageStatus(message.offset??0);
  }
  if(message.type==="capture-settings-clear-coverage"){
    if(Object.keys(message).length!==1)return {error:"Invalid coverage reset."};
    return clearCoverage();
  }
  if(["capture-settings-loaded","capture-settings-recheck-loaded","capture-settings-resume-loaded","capture-settings-recheck-gaps"].includes(message.type)){
    if(Object.keys(message).some(key=>key!=="type"&&key!=="afterTabId")||
      (Object.hasOwn(message,"afterTabId")&&(!Number.isSafeInteger(message.afterTabId)||message.afterTabId<0))){
      return {error:"Invalid loaded-conversation request."};
    }
    return loadedConversationStatus(message.type==="capture-settings-recheck-loaded"?"recheck":
      message.type==="capture-settings-resume-loaded"?"resume":message.type==="capture-settings-recheck-gaps"?"gap-recheck":"inspect",message.afterTabId??-1);
  }
  if(message.type==="capture-settings-preferences")return savePreferences(message.preferences);
  if(["capture-settings-archive","capture-settings-reveal","capture-settings-health"].includes(message.type))return settingsArchive(message);
  if(message.type==="capture-settings-retry"){
    if(importBusy||stageBusy||selectionChange)return {error:"Recovery is already running or settings are changing."};
    await recoverPending();
    return settingsState();
  }
  if(message.type==="capture-settings-mode"){
    if(!selectionActions.includes(message.action))return {error:"Unsupported setting."};
    let conversation;
    if(!["opened-capture","stop-all-capture","disable-opened"].includes(message.action)){
      if(!protocol.isCanonicalConversationId(message.conversation))return {error:"Invalid conversation."};
      // Settings may manage a saved ID, but cannot inject into a tab
      // or initiate capture outside an approved conversation visit.
      conversation=message.conversation;
    }
    const changed=await changeSelection(message.action, undefined, {conversation});
    if(!changed)return {error:"Capture setting was not changed."};
    const state=await settingsState();
    if(message.action==="stop-all-capture")state.stopUnacknowledged=changed.stopUnacknowledged??0;
    return state;
  }
  return {error:"Unknown setting."};
}

chrome.runtime.onMessage.addListener((message, sender, reply) => {
  if (["capture-settings-state","capture-settings-mode","capture-settings-retry",
    "capture-settings-archive","capture-settings-reveal","capture-settings-health","capture-settings-preferences","capture-settings-loaded","capture-settings-recheck-loaded","capture-settings-resume-loaded","capture-settings-coverage","capture-settings-clear-coverage","capture-settings-recheck-gaps"].includes(message?.type)) {
    if(sender.id!==chrome.runtime.id||sender.url!==chrome.runtime.getURL("options.html"))return;
    void handleSettings(message).then(reply,()=>reply({error:"Settings are unavailable."}));
    return true;
  }
  if (["capture-popup-state", "capture-popup-toggle", "capture-popup-check","capture-popup-mode","capture-popup-rescan","capture-popup-history","capture-popup-inventory"].includes(message?.type)) {
    if (sender.id !== chrome.runtime.id || sender.url !== chrome.runtime.getURL("popup.html")
        || !Number.isSafeInteger(message.tabId) || message.tabId < 0) return;
    void handlePopup(message).then(reply, () => reply({error: "Chat Capture could not access this tab."}));
    return true;
  }
  const conversation = protocol.conversationId(sender.url);
  if (sender.id !== chrome.runtime.id || sender.frameId !== 0 || sender.tab?.id === undefined || !conversation) return;
  if (sender.documentLifecycle !== undefined && sender.documentLifecycle !== "active") return;
  if(message?.type==="captureCoverage"){
    if(message.conversation!==conversation||Object.keys(message).length!==3||typeof message.gap!=="boolean"||
      (sender.tab.url!==undefined&&protocol.conversationId(sender.tab.url)!==conversation))return;
    void recordCoverage(conversation,message.gap).then(reply,()=>reply(false));
    return true;
  }
  if(message?.type==="restoreCapture"){
    if(message.conversation!==conversation||Object.keys(message).length!==2||
      (sender.tab.url!==undefined&&protocol.conversationId(sender.tab.url)!==conversation)||
      !loadedForResume(sender.tab)||selectionChange||revocationBusy)return;
    void resume(sender.tab.id,sender.url).then(()=>reply(true),()=>reply(false));
    return true;
  }
  if (message?.type === "status" && Object.hasOwn(states, message.state)) {
    void showStatus(sender.tab.id, message.state).catch(() => {});
    return;
  }
  if (message?.type !== "capture" || message.conversation !== conversation
      || (sender.tab.url !== undefined && protocol.conversationId(sender.tab.url) !== conversation)) return;
  // Serialize disk admission separately from the single native writer.
  // Reject busy arrivals before allocating a potentially large encoded
  // frame. A rejected request never crosses the archive boundary.
  if (stageBusy) { reply(false); return; }
  const request = {conversation, messages: message.messages};
  const metadata=requestMetadata(request);
  if (!metadata) return;
  stageBusy = true;
  void (async () => {
    let ownsStage=true,ownsImport=false,followUp=false;
    try {
      const epoch = approvalEpoch;
      if(retiringConversation===conversation){reply("retired");return;}
      const automatic = message.remembered === true;
      const mode = automatic ? await captureApproval(conversation) : "memory";
      if (mode === "off" || (automatic && (selectionChange || epoch !== approvalEpoch))) { reply(false); return; }
      const {wireBytes,large,extended}=metadata;
      const needsCapability=large||request.messages.some(m=>Object.hasOwn(m,"text_b64"));
      const verifyCapability=async()=>{
        const capability=await packedCaptureCapability(large,extended);
        return automatic&&(selectionChange||epoch!==approvalEpoch)?false:capability;
      };
      if (mode === "disk") {
        await trustedStorage();
        // Append to a bounded FIFO without attempting a native import
        // for every incoming batch during a known outage.
        const queued = await queueState();
        if(await alreadyQueued(queued.ordered,request)){
          await armRetry();
          if(selectionChange||epoch!==approvalEpoch||!await durableApproved(conversation)||
            selectionChange||epoch!==approvalEpoch){reply(false);return;}
          reply("buffered");
          return;
        }
        const sequence=Math.max(lastSequence,queued.newest)+1;
        const units=Math.ceil(wireBytes/protocol.maxFrameBytes);
        if (!queued.free || queued.ordered.reduce((sum,entry)=>sum+entry.units,units)>pendingKeys.length || !Number.isSafeInteger(sequence)) { await armRetry(); reply(false); return; }
        // Already durable retries and capacity rejections need no native
        // subprocess. Verify compatibility only before a new admission.
        if(needsCapability){const capability=await verifyCapability();if(capability!==true){reply(capability);return;}}
        // Arm before staging, so a worker suspension between the two
        // operations cannot leave a durable batch without a retry event.
        await armRetry();
        if (selectionChange || epoch !== approvalEpoch || !await durableApproved(conversation)
            || selectionChange || epoch !== approvalEpoch) { reply(false); return; }
        lastSequence=sequence;
        const item = {...request, sequence};
        await chrome.storage.local.set({[queued.free]: item});
        const slot = indexPending(queued.free, item,wireBytes);
        if (selectionChange || epoch !== approvalEpoch) {
          // Do not acknowledge after a concurrent permission change.
          // Recovery rechecks approval and removes disallowed content.
          // stageBusy prevents slot reuse by another enqueue. Never
          // retain a batch admitted under a superseded approval epoch.
          await removePending(queued.free);
          reply(false);
          await armRetry().catch(() => {});
          return;
        }
        // Once staged, allow the collector to release its copy; this
        // acknowledgment does not claim the native archive has committed.
        if(importBusy)stagedDuringImport=true;
        stageBusy=false;ownsStage=false;
        reply("buffered");
        if (!queued.oldest && !importBusy) await recoverPending({slot, item, epoch});
        return;
      }
      if(importBusy){reply(false);return;}
      if(needsCapability){const capability=await verifyCapability();if(capability!==true){reply(capability);return;}}
      if(importBusy){reply(false);return;}
      importBusy=true;ownsImport=true;
      stagedDuringImport=false;
      stageBusy=false;ownsStage=false;
      const receipt = await nativeImport(request);
      if (receipt?.ok === false && receipt.retired === true) {
        reply("retired");
        await retireCapture(conversation).catch(() => {});
      } else {
        followUp=receipt?.ok===true;
        reply(receipt?.ok === true);
      }
    } catch { reply(false); }
    finally {
      if(ownsStage)stageBusy=false;
      if(ownsImport){
        importBusy=false;
        if(followUp&&stagedDuringImport)await recoverPending();
      }
    }
  })();
  return true;
});

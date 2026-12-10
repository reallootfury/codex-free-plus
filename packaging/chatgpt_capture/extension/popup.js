(() => {
  const version = document.getElementById("version");
  if (version && chrome.runtime.getManifest) version.textContent = "v" + chrome.runtime.getManifest().version;
  const title = document.getElementById("state-title");
  const detail = document.getElementById("state-detail");
  const mode = document.getElementById("mode");
  const toggle = document.getElementById("toggle");
  const check = document.getElementById("check");
  const archive = document.getElementById("archive-detail");
  const error = document.getElementById("error");
  const captureModeSelect = document.getElementById("capture-mode");
  const settings = document.getElementById("settings");
  const rescan = document.getElementById("rescan");
  const historyButton = document.getElementById("capture-history");
  const extendedHistory = document.getElementById("capture-history-extended");
  const historyDetail = document.getElementById("history-detail");
  const inventoryButton=document.getElementById("inventory"),inventoryDetail=document.getElementById("inventory-detail");
  const states = {
    off: ["Capture off", "Start capture for the conversation in this tab.", "neutral"],
    watching: ["Capture on", "Watching for supported rendered messages.", "active"],
    waiting: ["Capture on", "Waiting for a supported rendered message.", "active"],
    buffered: ["Capture on", "The latest batch entered the local retry buffer.", "active"],
    retry: ["Waiting for the local archive", "Capture will retry. Check the native host setup if this persists.", "attention"],
    limited: ["Some messages were skipped", "The page contains unsupported formatting or a message exceeded the capture limits.", "attention"],
    retired: ["Conversation retired", "Allow capture again in the local bridge before resuming.", "attention"],
    unsupported: ["Open a ChatGPT conversation", "Capture is available on supported conversation pages.", "neutral"],
  };
  const historyMessages = {
    top: "Reached a quiet top of the current view. Earlier host history may still exist.",
    "step-limit": "Reached the scroll limit. Start again here to continue.",
    "time-limit": "Stopped at the time limit. Check archive delivery before continuing.",
    stopped: "Older-message capture stopped at the current position.",
    interrupted: "Older-message capture stopped when the page, tab, or response changed.",
    blocked: "The conversation did not scroll farther.",
    "no-scroll": "Loaded-page capture sweep finished. No scrollable conversation area found; earlier host history may still exist."
  };

  let tabId;
  let state;
  let refreshing = false;
  let updating = false;
  let checking = false;
  let inspectingInventory=false;
  let revision = 0;
  let page = 0;

  // Compare the live property, not a cached snapshot: an action or route
  // change may have temporarily changed the DOM since the previous poll.
  function setChanged(target, key, value) {
    if (target && target[key] !== value) target[key] = value;
  }

  function render(result) {
    state = result;
    const key = result.eligible
      ? (Object.hasOwn(states, result.state) ? result.state : (result.active ? "watching" : "off"))
      : "unsupported";
    const [heading, description, tone] = states[key];
    // Avoid repeating live-region announcements during idle polls.
    if (title.textContent !== heading) title.textContent = heading;
    const counts = result.diagnostics;
    let diagnostic = "";
    if (result.active && Number.isSafeInteger(counts?.scanned)) {
      diagnostic = ` Scanned ${counts.scanned.toLocaleString()} elements; ${counts.candidates ?? 0} candidate observations; ${counts.committed ?? 0} committed, ${counts.buffered ?? 0} buffered acknowledgements.`;
      if (Number.isSafeInteger(counts.roleElements)) diagnostic += ` Role markers: ${counts.roleElements}; with IDs: ${counts.identifiedElements ?? 0}; submitted: ${counts.submitted ?? 0}.`;
      if (Number.isSafeInteger(counts.timelineUnits)) diagnostic += ` Timeline units: ${counts.timelineUnits}; with IDs: ${counts.timelineIds ?? 0}; transcript items: ${counts.transcriptItems ?? 0}.`;
      if (Number.isSafeInteger(counts.fingerprintHits)) diagnostic += ` Reused fingerprints: ${counts.fingerprintHits}; computed: ${counts.fingerprintMisses ?? 0}.`;
      if (Number.isSafeInteger(counts.completedSweeps)) diagnostic += ` Loaded-page sweeps: ${counts.completedSweeps}; with skipped content: ${counts.limitedSweeps ?? 0}. Host history completeness unknown.`;
      if (Number.isSafeInteger(counts.unconfirmed) && counts.unconfirmed > 0) diagnostic += ` Unconfirmed observations: ${counts.unconfirmed}. Revisit earlier content to retry.`;
      if (counts.coverageUnacknowledged===true) diagnostic += " Coverage ledger update not acknowledged after bounded retries. Recheck this chat.";
      if (counts.deliveryUnacknowledged===true) diagnostic += " Archive delivery acknowledgement timed out. Pending text is retained in this tab; recheck to retry.";
      if(counts.packedWireAcknowledgements>0)diagnostic += ` Escape-heavy message acknowledgements: ${counts.packedWireAcknowledgements}.`;
      if(counts.encodingUnavailable===true)diagnostic += " Update the installed native helper and rescan to recover escape-heavy text.";
      if(counts.largeUnavailable===true)diagnostic += " Large-message support could not be verified. Update the native helper and bridge, then recheck this chat.";
      if(counts.extendedUnavailable===true)diagnostic += " Messages above 1 MiB require the updated native helper and bridge. Recheck this chat after upgrading.";
      if (counts.failure) diagnostic += counts.failure === "scan" ? " Last failure: page scan." : " Last failure: archive delivery.";
      else if (counts.scanned > 0 && counts.candidates === 0) diagnostic += " No supported message elements detected yet.";
    }
    if (detail.textContent !== description + diagnostic) detail.textContent = description + diagnostic;
    setChanged(title.parentElement.dataset, "tone", tone);
    const captureMode = result.eligible && (result.opened && result.durable
      ? "Opened chats · local retry buffer"
      : result.remembered && (result.durable ? "Remembered chat · local retry buffer" : "Remembered chat"));
    if (captureMode && mode.textContent !== captureMode) mode.textContent = captureMode;
    setChanged(mode,"hidden",!captureMode);
    setChanged(toggle.dataset,"action",result.active ? "stop" : "start");
    setChanged(toggle,"textContent",result.active ? "Stop capture" : "Start capture");
    setChanged(toggle,"disabled",!result.eligible);
    setChanged(check,"disabled",!result.eligible || checking);
    setChanged(inventoryButton,"disabled",!result.eligible||!result.active||inspectingInventory||updating);
    const olderRunning = result.history?.phase === "running";
    setChanged(extendedHistory,"disabled",!result.eligible||!result.active||!result.conversation||updating||olderRunning);
    setChanged(rescan,"disabled",!result.eligible||!result.active||updating||olderRunning);
    if (historyButton && historyDetail) {
      setChanged(historyButton,"disabled",!result.eligible || !result.active || !result.conversation || updating);
      setChanged(historyButton,"textContent",olderRunning ? "Stop scrolling" : "Capture earlier by scrolling");
      const phase = result.history?.phase;
      const steps = result.history?.steps;
      let message = olderRunning
        ? (steps === 0 ? "Checking messages at the current position before scrolling." : `Checking earlier messages after ${steps} scroll ${steps === 1 ? "step" : "steps"}.`)
        : (Object.hasOwn(historyMessages, phase) ? historyMessages[phase] : "");
      if (message && result.history?.limited) message += " Coverage is limited; some content may be skipped or unconfirmed.";
      if (message !== historyDetail.textContent) historyDetail.textContent = message;
      setChanged(historyDetail,"hidden",!message);
    }
    if(captureModeSelect){
      setChanged(captureModeSelect,"disabled",!result.eligible||updating);
      setChanged(captureModeSelect,"value",result.excluded?"forget-capture":result.opened?"opened-capture":
        result.remembered?(result.durable?"durable-capture":"remember-capture"):"forget-capture");
    }
  }

  async function request(type) {
    const result = await chrome.runtime.sendMessage({type, tabId});
    if (typeof result?.eligible !== "boolean" || typeof result.active !== "boolean") {
      throw Object.assign(new Error(result?.error||"Capture status unavailable"),{statusUnknown:result?.statusUnknown===true});
    }
    return result;
  }

  function unavailable(message){
    state=undefined;
    title.textContent="Capture status unavailable";
    detail.textContent=message;
    title.parentElement.dataset.tone="attention";
    mode.hidden=true;
    if(historyDetail)historyDetail.hidden=true;
    if(inventoryDetail)inventoryDetail.hidden=true;
    archive.hidden=true;
    for(const control of [toggle,check,rescan,historyButton,extendedHistory,captureModeSelect,inventoryButton])if(control)control.disabled=true;
  }

  async function refresh() {
    if (tabId === undefined || refreshing || updating || document.hidden) return;
    const expected = revision;
    const expectedPage = page;
    refreshing = true;
    try {
      const result = await request("capture-popup-state");
      if (expected !== revision) return;
      render(result);
      setChanged(error,"hidden",true);
    } catch (failure) {
      if (expected !== revision) return;
      unavailable(failure?.message||"Check that the extension is loaded in this browser.");
    } finally {
      refreshing = false;
      if(expectedPage!==page)void refresh();
    }
  }

  toggle.addEventListener("click", async () => {
    if (!state?.eligible || updating || toggle.disabled) return;
    updating = true;
    revision++;
    const expectedPage = page;
    toggle.disabled = true;
    toggle.textContent = state.active ? "Stopping…" : "Starting…";
    error.hidden = true;
    try {
      const result = await request("capture-popup-toggle");
      if (page === expectedPage) render(result);
    } catch (failure) {
      if (page === expectedPage) {
        if(failure.statusUnknown)unavailable(failure.message);
        else if(state)render(state);
        error.textContent = failure.message||"Could not change capture. Try again or reload the tab.";
        error.hidden = false;
      }
    } finally {
      updating = false;
      if(page!==expectedPage)void refresh();
    }
  });

  settings?.addEventListener("click",()=>chrome.runtime.openOptionsPage());
  async function changeHistory(extended=false) {
    if (!state?.active || updating || historyButton.disabled || (extended&&extendedHistory.disabled)) return;
    const action = state.history?.phase === "running" ? "stop" : extended?"start-extended":"start";
    if(action==="start-extended"&&!confirm("Scan earlier rendered messages in this visible chat for up to 48 scroll steps or 3 minutes? Scroll or click in the page to stop. Complete history is not guaranteed."))return;
    updating = true;
    revision++;
    const expected = page;
    historyButton.disabled = true;
    if(extendedHistory)extendedHistory.disabled=true;
    error.hidden = true;
    try {
      const result = await chrome.runtime.sendMessage({type: "capture-popup-history", tabId, action, conversation: state.conversation});
      if (expected !== page) return;
      if (result?.error || !result?.eligible) throw Object.assign(new Error(result?.error || "Could not scroll this conversation."),{statusUnknown:result?.statusUnknown===true});
      render(result);
    } catch (failure) {
      if (expected === page) {
        if(failure.statusUnknown)unavailable(failure.message);
        error.textContent = failure.message || "Could not scroll this conversation.";
        error.hidden = false;
      }
    } finally {
      updating = false;
      if (expected === page && state) render(state);
      else if(expected!==page)void refresh();
    }
  }
  historyButton?.addEventListener("click",()=>changeHistory());
  extendedHistory?.addEventListener("click",()=>changeHistory(true));
  rescan?.addEventListener("click",async()=>{
    if(!state?.active||updating)return;
    updating=true;revision++;
    const expected=page;
    rescan.disabled=true;
    try{
      const result=await request("capture-popup-rescan");
      if(expected===page){render(result);archive.textContent="Rescan requested. Existing saved revisions will be deduplicated.";archive.hidden=false;}
    }catch(failure){
      if(expected===page){if(failure.statusUnknown)unavailable(failure.message);error.textContent=failure.message||"Could not rescan loaded messages.";error.hidden=false;}
    }finally{updating=false;if(expected===page&&state)render(state);else if(expected!==page)void refresh();}
  });
  captureModeSelect?.addEventListener("change",async()=>{
    if(!state?.eligible||updating)return;
    const action=state.opened&&state.excluded&&captureModeSelect.value==="opened-capture"?"include-capture":captureModeSelect.value;
    if(state.opened&&["remember-capture","durable-capture"].includes(action)){
      render(state);error.textContent="Disable all-opened mode in Settings before selecting a narrower mode.";error.hidden=false;return;
    }
    updating=true;revision++;
    const expectedPage=page;
    captureModeSelect.disabled=true;
    try{
      if(action==="opened-capture"&&!confirm("Capture supported messages in currently loaded and subsequently opened ChatGPT conversations in this browser profile, including other accounts? Pending text is stored locally on disk."))return;
      if(action==="forget-capture"&&!confirm("Stop automatic capture for this chat and discard its pending batches?"))return;
      if(action==="remember-capture"&&state.durable&&!confirm("Switch to memory-only retry and discard pending disk batches for this conversation?"))return;
      if(action!=="forget-capture"&&!await chrome.permissions.request({origins:["https://chatgpt.com/*"]}))return;
      if(page!==expectedPage)return;
      const result=await chrome.runtime.sendMessage({type:"capture-popup-mode",tabId,action});
      if(result?.error||!result?.eligible)throw Error("mode");
      if(page===expectedPage)render(result);
    }catch{
      if(page===expectedPage){error.textContent="Could not change capture mode.";error.hidden=false;}
    }finally{
      updating=false;
      if(page===expectedPage&&state)render(state);
      else if(page!==expectedPage)void refresh();
    }
  });

  inventoryButton?.addEventListener("click",async()=>{
    if(!state?.active||inventoryButton.disabled||inspectingInventory)return;
    inspectingInventory=true;inventoryButton.disabled=true;
    const expected=page,conversation=state.conversation;
    inventoryDetail.textContent="Checking mounted navigation links against the local archive…";inventoryDetail.hidden=false;
    try{
      const result=await chrome.runtime.sendMessage({type:"capture-popup-inventory",tabId,conversation});
      if(expected!==page)return;
      if(result?.ok!==true)throw Error(result?.error||"Inspection unavailable.");
      inventoryDetail.textContent=`${result.discovered} distinct chat links observed${result.limited?" (inspection limit reached)":""}. ${result.archiveUnavailable?"Archive counts unavailable.":`${result.committed} with committed messages; ${result.empty} with no committed IDs; ${result.retired} retired.`} Not an account-wide inventory; no chats opened.`;
    }catch(e){if(expected===page)inventoryDetail.textContent=e.message||"Inspection unavailable.";}
    finally{inspectingInventory=false;if(state)render(state);}
  });

  check.addEventListener("click", async () => {
    if (!state?.eligible || checking || check.disabled) return;
    checking = true;
    const expectedPage = page;
    check.disabled = true;
    archive.textContent = "Checking the local archive…";
    archive.hidden = false;
    try {
      const result = await chrome.runtime.sendMessage({type: "capture-popup-check", tabId});
      if (page !== expectedPage) return;
      switch (result?.archive) {
        case "ready": {
          const count = result.savedMessages;
          const saved = Number.isSafeInteger(count) && count >= 0
            ? `${new Intl.NumberFormat().format(count)} saved ${count === 1 ? "message" : "messages"}.`
            : "The local archive is reachable.";
          archive.textContent = result.retired ? `${saved} Capture is retired for this conversation.` :
            count === 0 ? `${saved} Archive reachable; ${result.rescanUnacknowledged?"rescan acknowledgement timed out; outcome unknown.":"rescan requested if capture is active."}` :
            saved;
          break;
        }
        case "missing_helper":
          archive.textContent = "The local native host is missing. See Setup and privacy.";
          break;
        case "unsupported":
          archive.textContent = "Open a supported ChatGPT conversation to check the archive.";
          break;
        default:
          archive.textContent = "The local archive is unavailable. Check the project settings.";
      }
    } catch {
      if (page === expectedPage) archive.textContent = "Could not check the local archive.";
    } finally {
      checking = false;
      check.disabled = !state?.eligible;
    }
  });

  chrome.tabs.onUpdated.addListener((changedTab, change) => {
    if (changedTab !== tabId || (!change.url && change.status !== "loading")) return;
    page++;
    revision++;
    state = undefined;
    archive.hidden = true;
    if(inventoryDetail)inventoryDetail.hidden=true;
    if(inventoryButton)inventoryButton.disabled=true;
    error.hidden = true;
    mode.hidden = true;
    check.disabled = true;
    toggle.disabled = true;
    if(rescan)rescan.disabled=true;
    if(historyButton){historyButton.disabled=true;historyButton.textContent="Capture earlier by scrolling";}
    if(extendedHistory)extendedHistory.disabled=true;
    if(historyDetail){historyDetail.hidden=true;historyDetail.textContent="";}
    if(captureModeSelect)captureModeSelect.disabled=true;
    toggle.textContent = "Start capture";
    title.textContent = "Checking this tab";
    detail.textContent = "Reading capture status.";
    title.parentElement.dataset.tone = "neutral";
    void refresh();
  });

  void (async () => {
    try {
      const [tab] = await chrome.tabs.query({active: true, currentWindow: true});
      if (!Number.isInteger(tab?.id)) {
        render({eligible: false, active: false});
        return;
      }
      tabId = tab.id;
      await refresh();
      setInterval(() => void refresh(), 2500);
      document.addEventListener("visibilitychange", () => void refresh());
    } catch {
      title.textContent = "Could not read the active tab";
      detail.textContent = "Close and reopen Chat Capture to try again.";
    }
  })();
})();

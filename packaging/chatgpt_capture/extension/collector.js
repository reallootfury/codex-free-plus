(() => {
  if (globalThis.codexFreeCollectorInstalled) return;
  globalThis.codexFreeCollectorInstalled = true;
  const protocol = globalThis.codexFreeCaptureProtocol;
  const steadyMs = 1500;
  const sliceMs = 16;
  const profiles = {
    balanced: {walked: 512, candidates: 64},
    "low-impact": {walked: 128, candidates: 16}
  };
  const maxFocusedRoots = 32;
  const maxMutationRecords = 64;
  const visibilityAttributes = new Set(["hidden", "aria-hidden", "inert"]);
  const maxSavedRevisions = 4096;
  // A full balanced walk can contain hundreds of short messages. Keep
  // up to one walk of exact fingerprints without raising the text budget.
  const maxFingerprintEntries=512;
  const maxFingerprintUnits=64*1024;
  const maxCachedTextUnits=8192;
  const emptySweepRetries = 3;
  const streaming = () => !!document.querySelector('[data-testid="stop-button"],button[aria-label="Stop generating"],button[aria-label="Stop streaming"],form[data-chatgpt-composer] button[aria-label="Stop"]');
  let current;
  let retiredConversation;
  let pausedConversation;
  let routeHref;
  let routeConversation;

  function conversationAtLocation() {
    const href = location.href;
    if (href !== routeHref) {
      routeHref = href;
      routeConversation = protocol.conversationId(href);
    }
    return routeConversation;
  }

  function canObserve(state) {
    return state.preferences.background || document.visibilityState !== "hidden";
  }

  function captureRoot() {
    return protocol.firstUnmaskedElement(document,'[data-app-action-timeline-scroll][role="region"]') ??
      protocol.firstUnmaskedElement(document,"ol[data-conversation-transcript]") ??
      protocol.firstUnmaskedElement(document,"main") ??
      protocol.firstUnmaskedElement(document,'[role="main"]') ?? document.body;
  }

  function increment(state, key, amount = 1) {
    state.diagnostics[key] = Math.min(Number.MAX_SAFE_INTEGER, state.diagnostics[key] + amount);
  }

  function runtimeAvailable() {
    try {
      return !!chrome.runtime?.id;
    } catch {
      return false;
    }
  }

  function handleInvalidation(state, error) {
    if (runtimeAvailable() && error?.message !== "Extension context invalidated.") return false;
    if (state === current) stop(null);
    return true;
  }

  function checkRoute(state) {
    if (state !== current || handleInvalidation(state)) return false;
    if (conversationAtLocation() === state.conversation) return true;
    stop();
    return false;
  }

  function watchNavigation(state) {
    const navigation = globalThis.navigation;
    const modern = typeof navigation?.addEventListener === "function" && "oncurrententrychange" in navigation;
    const check = () => { checkRoute(state); };
    const recoverDeparture = (resumable = false) => {
      if(state!==current)return;
      // Navigation/close may remove the only rendered copy of an
      // unconfirmed observation. Report possible loss before releasing
      // the document. Coverage reports contain no body or DOM reference;
      // the worker still requires the current route and capture approval. This is
      // best effort because browsers may suspend the departing document.
      if(state.remembered&&runtimeAvailable()&&conversationAtLocation()===state.conversation){
        // Give an already-confirmed, previously rejected batch one last
        // opportunity to reach its approved delivery path. Never accelerate an
        // unconfirmed observation, duplicate an in-flight send, or resume
        // a blocked delivery. The worker revalidates permission and digest.
        if(state.pending&&!state.inFlight&&!state.deliveryBlocked){
          try{void chrome.runtime.sendMessage({type:"capture",conversation:state.conversation,remembered:true,messages:state.pending}).catch(()=>{});}catch{}
        }
        // A message may not have reached the candidate window yet: an
        // unfinished sweep, queued mutation, or ongoing assistant stream
        // can also disappear with the old page. Report a possible gap
        // without capturing unstable text. Only a potentially cancelled
        // same-document transition needs local recovery scheduling.
        if(state.coverageReported!==true&&(state.window.size||state.pending||state.sweep?.limited||
          state.coverageGap||state.dirty||state.focus.size||state.focusWalk||
          (state.sweep&&!state.sweep.done)||state.streaming||
          (canObserve(state)&&streaming())||(state.observing&&state.observer.takeRecords?.().length))){
          // A same-document navigation may be cancelled. Draining the
          // observer queue must therefore leave a recovery scan pending.
          let bestEffort=true;
          if(resumable){
            state.dirty=true;
            if(state.sweep)state.sweep.limited=true;
            else state.interruptedLimited=true;
            // If the navigation is cancelled, retain the uncertainty
            // through the ordinary acknowledged coverage/retry path.
            // When an earlier write blocks that path, also give the
            // departing document its existing best-effort opportunity.
            bestEffort=!!(state.coveragePending||state.coverageRetryTimer||
              (state.coverageGap&&state.coverageAttempts>=4));
            reportCoverage(state,true);
            if(canObserve(state))schedule(state,0);
          }
          if(bestEffort){
            try{void chrome.runtime.sendMessage({type:"captureCoverage",conversation:state.conversation,gap:true}).catch(()=>{});}catch{}
          }
        }
      }
    };
    const beforeNavigate = event => {
      // Same-document transitions do not fire pagehide. Only attempt
      // recovery while the old, approved conversation is still current.
      // Do not intercept or stop a navigation that may be cancelled.
      if(event?.destination?.sameDocument===true&&
        protocol.conversationId(event.destination.url)!==state.conversation)recoverDeparture(true);
    };
    const leave = event => {
      if(state!==current)return;
      recoverDeparture();
      if(event?.persisted===true&&state.remembered){
        // BFCache keeps this document alive but unloads its active
        // observer. Retain only the ID, never the state or message text.
        const conversation=state.conversation;
        const restored=show=>{
          globalThis.removeEventListener?.("pageshow",restored);
          if(show?.persisted!==true||current||!runtimeAvailable()||
            pausedConversation===conversation||retiredConversation===conversation||conversationAtLocation()!==conversation)return;
          // The worker revalidates current approval, including changes
          // made while this page was frozen. No manual capture resumes.
          try{void chrome.runtime.sendMessage({type:"restoreCapture",conversation}).catch(()=>{});}catch{}
        };
        globalThis.addEventListener?.("pageshow",restored);
      }
      stop(null);
    };
    let timer;
    if (modern) {
      navigation.addEventListener("currententrychange", check);
      navigation.addEventListener("navigate", beforeNavigate);
    } else {
      globalThis.addEventListener?.("popstate", check);
      globalThis.addEventListener?.("hashchange", check);
      // The legacy events omit calls to history.pushState/replaceState.
      timer = setInterval(check, 500);
    }
    globalThis.addEventListener?.("pagehide", leave);
    return () => {
      globalThis.removeEventListener?.("pagehide", leave);
      if (modern) {
        navigation.removeEventListener("currententrychange", check);
        navigation.removeEventListener("navigate", beforeNavigate);
      }
      else {
        globalThis.removeEventListener?.("popstate", check);
        globalThis.removeEventListener?.("hashchange", check);
        clearInterval(timer);
      }
    };
  }

  function status(state, value) {
    if (state.status === value) return;
    state.status = value;
    try {
      if (!runtimeAvailable()) {
        handleInvalidation(state);
        return;
      }
      void chrome.runtime.sendMessage({type: "status", state: value}).catch((error) => handleInvalidation(state, error));
    } catch (error) {
      handleInvalidation(state, error);
    }
  }

  function reportCoverage(state, gap) {
    if(state!==current||!state.remembered)return;
    if(gap&&!state.coverageGap){state.coverageAttempts=0;state.diagnostics.coverageUnacknowledged=false;}
    state.coverageGap ||= gap;
    gap=state.coverageGap;
    if(state.coveragePending||state.coverageRetryTimer||state.coverageReported===true||
      (state.coverageReported===false&&!gap)||state.coverageAttempts>=4)return;
    state.coveragePending=true;
    state.coverageAttempts=(state.coverageAttempts??0)+1;
    let settled=false;
    const finish=(ack,error)=>{
      if(settled)return;
      settled=true;
      clearTimeout(state.coverageDeadlineTimer);state.coverageDeadlineTimer=undefined;
      if(ack!==true){retry(error);return;}
      state.coverageReported=gap;
      state.coveragePending=false;
      state.coverageAttempts=0;
      state.diagnostics.coverageUnacknowledged=false;
      // A late success from a timed-out attempt cannot clear a newer gap.
      if(!gap&&current===state&&(state.coverageGap||state.diagnostics.limitedSweeps>0))reportCoverage(state,true);
    };
    const retry=error=>{
      state.coveragePending=false;
      if(state!==current||handleInvalidation(state,error))return;
      if(state.coverageAttempts>=4){state.diagnostics.coverageUnacknowledged=true;return;}
      state.coverageRetryTimer=setTimeout(()=>{
        state.coverageRetryTimer=undefined;
        if(checkRoute(state))reportCoverage(state,state.coverageGap);
      },500*2**(state.coverageAttempts-1));
    };
    try{
      void chrome.runtime.sendMessage({type:"captureCoverage",conversation:state.conversation,gap}).then(ack=>finish(ack),error=>finish(false,error));
      // Immediate acknowledgements need no timer. An unresponsive worker
      // must not leave coveragePending set forever. Retried writes are
      // idempotent and the underlying browser request is not cancelled.
      void Promise.resolve().then(()=>{
        if(!settled&&state===current)state.coverageDeadlineTimer=setTimeout(()=>finish(false),5000);
      });
    }catch(error){finish(false,error);}
  }

  function stop(value = "off") {
    if (!current) return;
    const state = current;
    current = undefined;
    state.observer.disconnect();
    if(state.scrollListener)document.removeEventListener("scrollend",state.scrollListener,true);
    if(state.visibilityListener)document.removeEventListener("visibilitychange",state.visibilityListener);
    state.stopNavigation?.();
    clearTimeout(state.timer);
    clearTimeout(state.coverageRetryTimer);
    clearTimeout(state.coverageDeadlineTimer);
    state.cancelDelivery?.();
    state.pending = undefined;
    state.nextPending = undefined;
    state.window.clear();
    state.focus.clear();
    state.focusWalk = undefined;
    state.fingerprints.clear();
    state.fingerprintUnits=0;
    globalThis.codexFreeHistorySweep?.stop?.(state.conversation, "stopped");
    if (value) status(state, value);
  }

  function schedule(state, delay = steadyMs) {
    if (state !== current || state.inFlight || state.deliveryBlocked || (!state.pending && !canObserve(state))) return;
    const due = performance.now() + delay;
    // New virtual rows can wake a stabilization timer early. They must
    // not advance an outstanding native delivery retry.
    if (state.timer && (state.pending || state.timerDue <= due)) return;
    if (state.timer) clearTimeout(state.timer);
    state.timerDue = due;
    state.timer = setTimeout(() => {
      state.timer = undefined;
      void scan(state);
    }, delay);
  }

  // The worker's native import deadline is shorter than this one. This
  // outer deadline also covers a worker that never replies to the tab.
  // Retain the pending batch; replay uses identical revision IDs.
  function deliveryAcknowledgement(state,request){
    return new Promise((resolve,reject)=>{
      let timer,settled=false;
      const finish=(ack,error)=>{
        if(settled)return;
        settled=true;clearTimeout(timer);state.cancelDelivery=undefined;
        if(error)reject(error);else resolve(ack);
      };
      state.cancelDelivery=()=>finish(false);
      try{
        void chrome.runtime.sendMessage(request).then(ack=>finish(ack),error=>finish(false,error));
        void Promise.resolve().then(()=>{
          if(settled||state!==current)return;
          timer=setTimeout(()=>{
            if(settled||state!==current)return;
            state.deliveryTimeouts=(state.deliveryTimeouts??0)+1;
            state.deliveryBlocked=state.deliveryTimeouts>=4;
            state.diagnostics.deliveryUnacknowledged=true;
            finish(false);
          },65000);
        });
      }catch(error){finish(false,error);}
    });
  }

  function advancePending(state) {
    state.pending = state.nextPending;
    state.nextPending = undefined;
  }

  async function deliver(state) {
    if (!checkRoute(state)) return;
    const messages = state.pending;
    const recheck = state.recheck;
    state.stage = "delivery";
    increment(state, "submitted", messages.length);
    const ok = await deliveryAcknowledgement(state,{
      type: "capture",
      conversation: state.conversation,
      ...(state.remembered ? {remembered: true} : {}),
      messages
    });
    if (ok === "retired") {
      if (state === current) {
        retiredConversation = state.conversation;
        stop("retired");
      }
      return;
    }
    if(ok==="large-unavailable"||ok==="extended-unavailable"){
      if(state!==current)return;
      state.diagnostics[ok==="extended-unavailable"?"extendedUnavailable":"largeUnavailable"]=true;
      advancePending(state);
      markGap(state);status(state,"limited");
      return;
    }
    if(ok==="encoding-unavailable"){
      if(state!==current)return;
      state.diagnostics.encodingUnavailable=true;
      const ordinary=messages.filter(m=>!Object.hasOwn(m,"text_b64"));
      if(ordinary.length)state.pending=ordinary;
      else advancePending(state);
      markGap(state);status(state,"limited");
      return;
    }
    if (ok !== true && ok !== "buffered") throw new Error("Local capture was not acknowledged");
    if (state !== current) return;
    state.deliveryTimeouts=0;
    state.deliveryBlocked=false;
    state.diagnostics.deliveryUnacknowledged=false;
    increment(state, ok === "buffered" ? "buffered" : "committed", messages.length);
    increment(state,"packedWireAcknowledgements",messages.filter(m=>Object.hasOwn(m,"text_b64")).length);
    state.diagnostics.failure = null;
    state.buffered = ok === "buffered";
    status(state, state.buffered ? "buffered" : "watching");
    // An explicit recheck can signal that buffered acknowledgements were
    // cleared while the worker was responding. Only a commit is then final.
    if (ok === true || recheck === state.recheck) {
      for (const {message_id} of messages) {
        state.saved.add(message_id);
        if (state.saved.size > maxSavedRevisions) state.saved.delete(state.saved.values().next().value);
      }
    }
    advancePending(state);
    state.retryDelay = steadyMs;
  }

  function acceptedSample(state, sample) {
    if (!sample) return null;
    if (sample.limited) {
      markGap(state);
      return null;
    }
    // The wire digest covers role and text. A retained fingerprint
    // validates that exact pair, while the current row supplies its ID.
    const {role,text,id} = sample;
    const key = typeof text === "string" && text.length <= maxCachedTextUnits ? `${role}\0${text}` : undefined;
    const cached = state.fingerprints.get(key);
    sample.fingerprintKey = key;
    sample.cachedRevision = cached === undefined ? undefined : protocol.revisionFromHash(id,cached);
    if (sample.cachedRevision===undefined&&!protocol.validText(sample.text)) {
      markGap(state);
      return null;
    }
    state.sweep.sawMessage = true;
    return sample;
  }

  // A known skipped sample must not depend on the rest of a long sweep
  // finishing. Keep the historical flag sticky and use existing bounded
  // acknowledgement/retry logic (no extra per-message storage or polling).
  function markGap(state) {
    if(state.sweep)state.sweep.limited=true;
    else state.interruptedLimited=true;
    if(!state.coverageGap)reportCoverage(state,true);
  }

  function focusOn(state, element, subtree) {
    if (state.focus.has(element)) {
      if (subtree) state.focus.set(element, true);
    } else if (state.focus.size < maxFocusedRoots) {
      state.focus.set(element, subtree);
    } else {
      markGap(state);
      state.dirty = true;
    }
  }

  function trackMutations(state, root, records, streamingNow) {
    let nodeBudget = maxMutationRecords;
    // MutationObserver delivers a synchronous snapshot of notifications.
    // Streaming text often emits interleaved records for the same elements.
    // Reuse current owners/markers for this bounded batch only, never across an
    // asynchronous observation or a later callback.
    let lastElement, lastOwner, lastMarker, haveOwner = false;
    let owners, cssChecked;
    for (const record of records) {
      const {target} = record;
      const element = target.nodeType === 1 ? target : target.parentElement;
      if (!root.contains(target)) {
        if (record.type === "attributes" && element?.contains?.(root)) state.dirty = true;
        // A transient container can detach before the observer delivers
        // its child-list notifications. Marker metadata can establish
        // uncertainty even though its prose is no longer observable.
        if (record.type === "childList" && target.isConnected === false) {
          if (element?.matches?.(protocol.messageSelector)) {
            markGap(state);
            state.dirty = true;
          }
          for (const nodes of [record.addedNodes ?? [], record.removedNodes ?? []]) {
            for (const node of nodes) {
              if (nodeBudget-- <= 0) {
                markGap(state);
                state.dirty = true;
                return;
              }
              if (node.nodeType === 1 && (node.matches?.(protocol.messageSelector) || node.firstElementChild != null)) {
                markGap(state);
                state.dirty = true;
              }
            }
          }
        }
        continue;
      }
      let owner, marker;
      if (haveOwner && element === lastElement) {
        owner = lastOwner;
        marker = lastMarker;
      } else if (owners?.has(element)) {
        [owner, marker] = owners.get(element);
      } else {
        owner = protocol.containingMessage(element);
        if (owner && !root.contains(owner)) owner = null;
        marker = owner ? protocol.messageMarker(owner) : null;
        if (marker?.layout==="timeline" && marker.id) {
          // Mutations inside a duplicate timeline wrapper belong to
          // the outer unit: the inner wrapper is intentionally skipped
          // by visibleMessage. Match the identity before ascending.
          for (let depth=0;depth<16;depth++) {
            const parent=protocol.containingMessage(owner.parentElement);
            if(!parent||parent===owner||!root.contains(parent))break;
            const outer=protocol.messageMarker(parent);
            if(outer?.layout!==marker.layout||outer.id!==marker.id||outer.role!==marker.role)break;
            owner=parent;
            if(depth===15)state.dirty=true;
          }
        }
        if (haveOwner) {
          owners ??= new Map([[lastElement, [lastOwner, lastMarker]]]);
          owners.set(element, [owner, marker]);
        }
      }
      lastElement = element;
      lastOwner = owner;
      lastMarker = marker;
      haveOwner = true;
      if (owner && (!streamingNow || marker?.role !== "assistant")) {
        focusOn(state, owner, false);
      }
      if (record.type === "childList") {
        // A pending full/focused traversal may never see a removed row,
        // even if its current walker node remains attached. Inspect only
        // detached marker metadata, not the removed subtree or its prose.
        const unresolved = state.dirty || state.focus.size || state.focusWalk ||
          (state.sweep && !state.sweep.done) || state.window.size;
        if (unresolved) {
          for (const node of record.removedNodes ?? []) {
            if (nodeBudget-- <= 0) {
              markGap(state);
              state.dirty = true;
              return;
            }
            if (node.nodeType === 1 && !root.contains(node) &&
                (node.matches?.(protocol.messageSelector) || (!owner && node.firstElementChild != null))) {
              markGap(state);
              state.dirty = true;
            }
          }
        }
        for (const node of record.addedNodes) {
          if (nodeBudget-- <= 0) {
            markGap(state);
            state.dirty = true;
            return;
          }
          if (node.nodeType !== 1) continue;
          if (!root.contains(node)) {
            // Mutation delivery is asynchronous: a message may have
            // mounted and detached before this callback ever ran.
            // Only inspect its marker (never its detached prose). A
            // container with descendants is also uncertain, so rescan
            // the currently rendered root rather than traverse it.
            if (node.matches?.(protocol.messageSelector) ||
                (!owner && node.firstElementChild != null)) {
              markGap(state);
              state.dirty = true;
            }
            continue;
          }
          // An added row can contain a separate message, or appear inside
          // an existing owner. Its text is outside that owner's extraction.
          // Queue only the new region and use the bounded observation walk.
          const marked = protocol.containingMessage(node) === node;
          const subtree = (!owner && !marked) ||
            (node.firstElementChild !== null && !!node.querySelector?.(protocol.messageSelector));
          if (marked || subtree) focusOn(state, node, subtree);
        }
      } else if (record.type === "attributes" && element && element !== root) {
        // Revealing a mounted subtree can expose an independent row
        // outside its enclosing message's prose. Explicit unmasking
        // needs no descendant query. For frequent CSS changes, check
        // for a nested message anchor before queuing a bounded walk.
        const explicit = visibilityAttributes.has(record.attributeName);
        const css = record.attributeName === "class" || record.attributeName === "style";
        if (!owner) {
          focusOn(state, element, true);
        } else if ((explicit || css) && element.firstElementChild && !state.focus.get(element) &&
          !protocol.hasVisibilityMask(element)) {
          if (explicit) {
            focusOn(state, element, true);
          } else if (!cssChecked?.has(element)) {
            // The callback observes the current DOM, not intermediate
            // attribute values. Coalesce negative anchor checks too.
            if (records.length > 1) (cssChecked ??= new Set()).add(element);
            if (element.querySelector?.(protocol.messageSelector)) focusOn(state, element, true);
          }
        }
      } else if (!owner && record.type !== "characterData") {
        state.dirty = true;
      }
    }
  }

  // Each row still requires independent rendered stability observations.
  // Equal content can share its digest while row IDs stay distinct.
  function fingerprint(state,sample){
    if(sample.cachedRevision!==undefined){
      increment(state,"fingerprintHits");
      return sample.cachedRevision;
    }
    return freshFingerprint(state,sample);
  }

  async function freshFingerprint(state,sample){
    const {id,role,text,fingerprintKey:key}=sample;
    const hash=await protocol.revisionHash(role,text);
    const revision=protocol.revisionFromHash(id,hash);
    if(state!==current||!canObserve(state))return revision;
    increment(state,"fingerprintMisses");
    if(key===undefined)return revision;
    // A sequential rescan larger than the cache must not replace every
    // hot entry with already-acknowledged revisions. New/edited text is
    // still admitted, and every miss still hashes the rendered sample.
    if(state.saved.has(revision)&&
      (state.fingerprints.size>=maxFingerprintEntries||
       state.fingerprintUnits+key.length>maxFingerprintUnits))return revision;
    while(state.fingerprints.size>=maxFingerprintEntries||state.fingerprintUnits+key.length>maxFingerprintUnits){
      const oldest=state.fingerprints.keys().next().value;
      state.fingerprintUnits-=oldest.length;
      state.fingerprints.delete(oldest);
    }
    state.fingerprints.set(key,hash);
    state.fingerprintUnits+=key.length;
    return revision;
  }

  function nextWalkNode(walk) {
    const {walker} = walk;
    if (walk.skipSubtree) {
      walk.skipSubtree = false;
      if (walker.currentNode.matches?.(protocol.hiddenSelector)) return protocol.nextAfterSubtree(walker);
    }
    return walker.nextNode();
  }

  function nextFocused(state) {
    const {root} = state.sweep;
    while (state.focusWalk || state.focus.size) {
      if (state.focusWalk) {
        const {scope, walker} = state.focusWalk;
        if (root.contains(scope) && scope.contains(walker.currentNode)) {
          const node = nextWalkNode(state.focusWalk);
          if (node) return node;
        } else {
          // A queued visible region can be recycled before the focused
          // traversal finishes. Reinspect only the current root and
          // record uncertainty; never read the detached subtree's text.
          markGap(state);
          state.dirty = true;
        }
        state.focusWalk = undefined;
      }
      if (!state.focus.size) break;
      const [scope, subtree] = state.focus.entries().next().value;
      state.focus.delete(scope);
      if (!root.contains(scope)) {
        markGap(state);
        state.dirty = true;
        continue;
      }
      if (protocol.hasVisibilityMask(scope)) continue;
      if (subtree) {
        state.focusWalk = {scope, walker: document.createTreeWalker(scope, NodeFilter.SHOW_ELEMENT)};
      }
      return scope;
    }
    return null;
  }

  function nextFull(sweep) {
    if (sweep.done) return null;
    const node = nextWalkNode(sweep);
    if (!node) {
      sweep.done = true;
      sweep.traversed = true;
    }
    return node;
  }

  function queueCandidate(state, element, sample, revision) {
    if (state.saved.has(revision)) return;
    const existing = state.window.get(revision);
    if (existing) {
      // Keep a bounded fallback for another visible copy of this row.
      // It can confirm the revision if the first copy later detaches.
      if (existing.element !== element) existing.alternate = element;
      return;
    }
    if (state.window.size >= profiles[state.preferences.profile].candidates) {
      state.dirty = true;
      return;
    }
    const candidate = {element, id: sample.id.toLowerCase(), role: sample.role,
      readyAt: performance.now() + steadyMs};
    state.window.set(revision, candidate);
    return candidate;
  }

  // Hashing yields to the browser. A previously attached traversal can
  // become obsolete before the next visibleMessage() call, even before
  // a mutation callback is dispatched. Revalidate the live source at
  // that asynchronous boundary, not only at the start of a scan.
  function currentObservation(state, root, element) {
    if (!checkRoute(state) || !canObserve(state)) return false;
    if (captureRoot() === root && root.contains(element)) return true;
    markGap(state);
    state.dirty = true;
    return false;
  }

  async function observeWindow(state) {
    const focusFirst = state.preferFocus;
    state.preferFocus = !focusFirst;
    const observed = [];
    // Focused scopes can overlap each other or the full traversal.
    // Reuse a successful read of the same element within one synchronous
    // segment. Separate copies and reads after a yield remain independent.
    const focused = state.focus.size;
    const seen = state.focusWalk || focused > 1 || (focused && !state.sweep.done) ? new Set() : null;
    let samples = 0;
    for (let n = 0; n < profiles[state.preferences.profile].walked && samples < protocol.maxMessages
        && state.window.size < profiles[state.preferences.profile].candidates && canObserve(state); n++) {
      if (state !== current) return;
      const element = focusFirst
        ? nextFocused(state) ?? nextFull(state.sweep)
        : nextFull(state.sweep) ?? nextFocused(state);
      if (!element) break;
      increment(state, "scanned");
      // Extraction rejects explicit masks for both the element and all
      // descendants. Advance each matching cursor past a parked subtree
      // without spending later slices on the excluded transcript. An
      // attribute change can enqueue the subtree when it becomes visible.
      if (element.matches?.(protocol.hiddenSelector)) {
        if (state.sweep.walker?.currentNode === element) state.sweep.skipSubtree = true;
        if (state.focusWalk?.walker.currentNode === element) state.focusWalk.skipSubtree = true;
        continue;
      }
      if (seen?.has(element)) continue;
      // Classify once per walked node; the extraction path reuses the
      // same marker rather than repeating selectors and ID parsing.
      const marker=protocol.messageMarker(element);
      if (marker?.layout==="legacy") {
        increment(state,"roleElements");
        if (marker.id) increment(state,"identifiedElements");
      } else if (marker?.layout==="timeline") {
        increment(state,"timelineUnits");
        if (marker.id) increment(state,"timelineIds");
      } else if (marker?.layout==="transcript") increment(state,"transcriptItems");
      const visible = protocol.visibleMessage(element, state.streaming,marker);
      if (!visible) continue;
      seen?.add(element);
      increment(state, "candidates");
      samples++;
      const sample = acceptedSample(state, visible);
      if (!sample) continue;
      let revision = fingerprint(state,sample);
      if (typeof revision !== "string") {
        seen?.clear();
        revision = await revision;
        if (!currentObservation(state,state.sweep?.root,element)) return;
      }
      const candidate = queueCandidate(state, element, sample, revision);
      if (candidate) observed.push(candidate);
    }
    // Candidates found in a slice can confirm together and share one
    // delivery, while the next slice observes more rows during the wait.
    const readyAt = performance.now() + steadyMs;
    for (const candidate of observed) candidate.readyAt = readyAt;
  }

  function* confirmationSamples(state, candidate, replacementBudget) {
    const {root} = state.sweep;
    const matches = (sample) => sample?.role === candidate.role && sample.id.toLowerCase() === candidate.id;
    for (const element of [candidate.element, candidate.alternate]) {
      if (element && root.contains(element)) {
        const sample = acceptedSample(state, protocol.visibleMessage(element, state.streaming));
        if (matches(sample)) yield sample;
      }
    }
    // The consumer stops on a matching revision. An attached element
    // with an edited body still leaves the original eligible for confirmation.
    for (const element of protocol.replacementMessageElements(root, candidate.id, candidate.role, candidate.element, replacementBudget)) {
      if (element === candidate.alternate) continue;
      const sample = acceptedSample(state, protocol.visibleMessage(element, state.streaming));
      if (matches(sample)) yield sample;
    }
  }

  async function stabilizeWindow(state) {
    const {root} = state.sweep;
    const emptyRequest = protocol.emptyRequestWireSize(state.conversation);
    let size = emptyRequest;
    const next = new Map();
    const confirmed = [];
    const changed = [];
    let overflow;
    const replacementBudget = {remaining:profiles[state.preferences.profile].walked};
    const cutoff = performance.now();
    for (const [revision, candidate] of state.window) {
      if (confirmed.length >= protocol.maxMessages || candidate.readyAt > cutoff) break;
      if (!canObserve(state)) return false;
      let sample;
      let edit;
      for (const visible of confirmationSamples(state, candidate, replacementBudget)) {
        let messageId = fingerprint(state,visible);
        if (typeof messageId !== "string") {
          messageId = await messageId;
          if (!currentObservation(state,root,visible.element)) return false;
        }
        if (messageId === revision) {
          sample = visible;
          break;
        }
        // One visible copy can change while another still displays the
        // original revision. Try the tracked alternate before discarding
        // that revision. The edit starts its own full stability period.
        edit ??= {element: visible.element, id: visible.id, role: visible.role, messageId};
      }
      if (sample) {
        if (!state.saved.has(revision) && !next.has(revision)) {
          const original={message_id:revision,role:sample.role,text:sample.text};
          const originalBytes=protocol.messageWireSize(original);
          const tier=protocol.messageTier(original,originalBytes);
          const large=tier!=="ordinary";
          const message = (large&&state.diagnostics.largeUnavailable)||
            (tier==="extended"&&state.diagnostics.extendedUnavailable)||
            (!large&&state.diagnostics.encodingUnavailable&&emptyRequest+originalBytes>protocol.maxFrameBytes)?null:
            protocol.fitValidatedMessage(state.conversation,original,originalBytes,tier);
          if (!message) {
            markGap(state);
          } else {
            const bytes=message===original?originalBytes:protocol.messageWireSize(message);
            const additional = bytes + Number(next.size > 0);
            const limit = large ? protocol.maxLargeFrameBytes : protocol.maxFrameBytes;
            if (emptyRequest + bytes > limit) {
              markGap(state);
            } else if (next.size && (large || size + additional > limit)) {
              // Keep only the first already-confirmed message that needs
              // a separate frame. Its DOM may disappear during delivery.
              overflow = message;
            } else {
              size += additional;
              next.set(revision, message);
              if(large){
                if(edit)changed.push(edit);
                confirmed.push(revision);
                break;
              }
            }
          }
        }
      } else if (!edit) {
        // Virtualization can remove a candidate before its required
        // second observation. Never report that sweep as complete.
        markGap(state);
        increment(state,"unconfirmed");
      }
      if (edit) changed.push(edit);
      confirmed.push(revision);
      if (overflow) break;
    }
    if (!checkRoute(state)) return false;
    if (captureRoot() !== root) {
      // The text was observed under a replaced DOM. Start a fresh sweep.
      return false;
    }
    // A new stream can begin while awaiting fingerprints.
    if (streaming()) {
      for (const [id, message] of next) {
        if (message.role === "assistant") {
          next.delete(id);
          // This confirmed revision is not submitted, and its row can
          // disappear before the rescan. Do not certify full coverage.
          markGap(state);
          state.dirty = true;
        }
      }
      if (overflow?.role === "assistant") {
        overflow = undefined;
        markGap(state);
        state.dirty = true;
      }
    }
    for (const revision of confirmed) state.window.delete(revision);
    for (const sample of changed) queueCandidate(state, sample.element, sample, sample.messageId);
    if (next.size) {
      state.pending = [...next.values()];
      if (overflow) state.nextPending = [overflow];
    } else if (overflow) state.pending = [overflow];
    if (state.pending) await deliver(state);
    return true;
  }

  function hasObservationWork(state) {
    return !state.sweep.done || state.focus.size > 0 || !!state.focusWalk;
  }

  function detachCandidates(state) {
    for(const candidate of state.window.values()){
      candidate.element=undefined;
      candidate.alternate=undefined;
    }
  }

  function releaseObservation(state) {
    // Pending delivery owns its text independently. Drop DOM references
    // and cached prose when observation is paused, keeping saved IDs.
    detachCandidates(state);
    state.interruptedLimited ||= state.sweep?.limited===true;
    state.sweep=undefined;
    state.root=undefined;
    state.lastFullSweepStartedAt=undefined;
    state.fingerprints.clear();
    state.fingerprintUnits=0;
    state.dirty=true;
  }

  function syncDomWatch(state) {
    const observing = canObserve(state);
    if (state.observing === observing) return;
    const wasObserving = state.observing === true;
    const unfinished = state.dirty || state.streaming || state.window.size ||
      (state.sweep && !state.sweep.done) || state.focus.size || state.focusWalk;
    state.observing = observing;
    state.dirty = true;
    if (observing) {
      state.observer.observe(document.body, {
        subtree: true, childList: true, characterData: true, attributes: true,
        attributeFilter: ["id", "role", "class", "style", ...visibilityAttributes,
          "data-message-id", "data-message-author-role", "data-testid", "data-app-action-timeline-scroll",
          "data-conversation-transcript", "data-user-message-bubble", "data-user-message-copy",
          "data-assistant-markdown", "data-response-body", "data-markdown-text-style",
          "data-chatgpt-search-unit-key", "data-content-search-unit-key", "data-chatgpt-search-message-ids",
          "data-message-role", "data-message-complete", "data-chatgpt-composer", "aria-label"]
      });
      state.emptyRetries = 0;
      schedule(state, 0);
    } else {
      // Foreground-only observation can stop mid-traversal when a tab
      // becomes hidden. The host may virtualize unread nodes while we
      // intentionally do not inspect the DOM. Preserve that uncertainty.
      // A mutation can be queued before visibilitychange but its callback
      // not yet delivered. Disconnect would silently discard it. Inspect
      // only the count, never any hidden node or mutation text.
      if (wasObserving && (unfinished || state.observer.takeRecords?.().length)) markGap(state);
      state.observer.disconnect();
      state.focus.clear();
      state.focusWalk = undefined;
      if(!state.inFlight)releaseObservation(state);
      if (state.timer && !state.pending) {
        clearTimeout(state.timer);
        state.timer = undefined;
      }
    }
  }

  function applyPreferences(state, preferences) {
    const next=protocol.capturePreferences(preferences);
    if(next.profile===state.preferences.profile&&next.background===state.preferences.background)return;
    state.preferences = next;
    const maximum = profiles[state.preferences.profile].candidates;
    if (state.window.size > maximum) {
      // The dropped observations have not passed stability confirmation.
      // A subsequent sweep may no longer have access to virtualized rows.
      increment(state,"unconfirmed",state.window.size-maximum);
      markGap(state);
      let retained = 0;
      for (const revision of state.window.keys()) {
        if (++retained > maximum) state.window.delete(revision);
      }
      state.dirty = true;
    }
    syncDomWatch(state);
    schedule(state, 0);
  }

  async function scan(state) {
    if (!checkRoute(state)) return;
    state.inFlight = true;
    state.stage = "scan";
    let delay;
    try {
      if (state.pending) {
        await deliver(state);
        if (state.pending||canObserve(state)) delay = sliceMs;
        return;
      }
      if (!canObserve(state)) return;
      const root = captureRoot();
      if (state.root !== root) {
        // Unvisited nodes in a retired root cannot be certified as captured.
        // Record a possible historical gap before dropping the traversal.
        if (state.root && ((state.sweep && !state.sweep.done) || state.focus.size || state.focusWalk)) markGap(state);
        state.lastFullSweepStartedAt = undefined;
        state.focusWalk = undefined;
        state.focus.clear();
        state.dirty = true;
      }
      state.root = root;
      state.streaming = streaming();
      if (!root) {
        state.interruptedLimited ||= state.sweep?.limited===true;
        state.sweep = undefined;
        detachCandidates(state);
        state.focus.clear();
        state.dirty = false;
        status(state, "waiting");
        return;
      }
      if (state.sweep?.root !== root) {
        // A renderer can replace the entire transcript root between
        // observations. Preserve only bounded candidate identities and
        // stability deadlines; drop all detached element references.
        // Confirmation must find fresh visible content in the new root.
        const limited=state.interruptedLimited===true||state.sweep?.limited===true;
        state.interruptedLimited=false;
        detachCandidates(state);
        const walker = state.dirty ? document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT) : null;
        state.sweep = {
          root,
          walker,
          startedAt: walker ? performance.now() : undefined,
          limited,
          sawMessage: false,
          done: !walker
        };
        state.dirty = false;
      }
      if (state.window.values().next().value?.readyAt <= performance.now()) {
        if (!await stabilizeWindow(state)) {
          if (canObserve(state)) delay = sliceMs;
          return;
        }
      } else if (hasObservationWork(state) && state.window.size < profiles[state.preferences.profile].candidates) {
        if (!state.sweep.done && !root.contains(state.sweep.walker.currentNode)) {
          // A live DOM walk cannot resume reliably from a detached node.
          // Finish any stable batch, then restart from the current root.
          state.sweep.done = true;
          markGap(state);
          state.dirty = true;
        }
        await observeWindow(state);
      }
      if (state !== current) return;
      if(state.pending){delay=sliceMs;return;}
      if(!canObserve(state))return;
      if (hasObservationWork(state) && state.window.size < profiles[state.preferences.profile].candidates) {
        delay = sliceMs;
      } else if (state.window.size) {
        delay = Math.max(sliceMs, Math.ceil(state.window.values().next().value.readyAt - performance.now()));
      } else {
        const {limited, sawMessage, walker, traversed, startedAt} = state.sweep;
        state.sweep = undefined;
        increment(state,"completedSweeps");
        if (limited) {
          increment(state,"limitedSweeps");
          state.lastFullSweepStartedAt = undefined;
        }
        // Publish only completed, nonempty full traversals without a
        // known capture gap, after pending delivery and candidates drain.
        if (traversed && sawMessage && !limited) state.lastFullSweepStartedAt = startedAt;
        if(sawMessage||limited)reportCoverage(state,state.diagnostics.limitedSweeps>0);
        if (limited || sawMessage || walker) {
          status(state, limited ? "limited" : (state.buffered ? "buffered" : (sawMessage ? "watching" : "waiting")));
        }
        if (sawMessage) state.emptyRetries = 0;
        if (state.dirty) delay = steadyMs;
        else if (!sawMessage && walker && state.emptyRetries < emptySweepRetries) {
          // Hydration and virtualized markup do not always trigger an
          // observed mutation. Retry only a few times, then go idle.
          state.dirty = true;
          delay = 2000 * (2 ** state.emptyRetries++);
        }
      }
    } catch (error) {
      if (handleInvalidation(state, error)) return;
      state.diagnostics.failure = state.stage;
      if (state === current) status(state, "retry");
      if (state.pending || canObserve(state)) {
        delay = state.retryDelay;
        state.retryDelay = Math.min(state.retryDelay * 2, 30_000);
      }
    } finally {
      state.inFlight = false;
      if(state===current&&!canObserve(state))releaseObservation(state);
      if (delay !== undefined) schedule(state, delay);
    }
  }

  function inspectHistory(conversation) {
    const state = current;
    if (!state || state.conversation !== conversation || retiredConversation === conversation
        || !runtimeAvailable() || conversationAtLocation() !== conversation
        || !canObserve(state) || document.visibilityState !== "visible" || streaming()) return null;
    const root = captureRoot();
    if (!root) return null;
    return {
      root,
      busy: !!(state.dirty || state.inFlight || state.sweep || state.window.size ||
        state.focus.size || state.focusWalk || state.pending || state.timer),
      completedSweeps: state.diagnostics.completedSweeps,
      limitedSweeps: state.diagnostics.limitedSweeps,
      lastFullSweepStartedAt: root === state.root ? state.lastFullSweepStartedAt : undefined
    };
  }

  globalThis.codexFreeHistoryAccess = Object.freeze({
    inspect: inspectHistory,
    rescan(conversation) {
      if (!inspectHistory(conversation)) return false;
      current.dirty = true;
      current.emptyRetries = 0;
      schedule(current, 0);
      return true;
    }
  });

  chrome.runtime.onMessage.addListener((message, sender, reply) => {
    if (!runtimeAvailable() || sender.id !== chrome.runtime.id || !["toggle", "startCapture", "pauseCapture", "captureState", "capturePreferences", "rescanCapture","recheckCapture",
      "startRemembered", "stopRemembered", "revokeRemembered", "retireCapture","visibleHistoryInventory"].includes(message?.type)) return;
    if (message.type === "revokeRemembered") {
      if (current?.remembered) stop();
      reply(true);
      return;
    }
    if (conversationAtLocation() !== message.conversation) return;
    if(message.type==="visibleHistoryInventory"){
      if(current?.conversation!==message.conversation||document.visibilityState!=="visible"){reply(null);return;}
      reply(protocol.visibleHistoryInventory(document));return;
    }
    if (message.type === "capturePreferences") {
      const active = current?.conversation === message.conversation;
      if (active) applyPreferences(current, message.preferences);
      reply(active);
      return;
    }
    if (message.type === "captureState") {
      const active = current?.conversation === message.conversation;
      const history = globalThis.codexFreeHistorySweep?.status?.(message.conversation);
      reply({active, state: active ? current.status ?? "waiting" :
        retiredConversation === message.conversation ? "retired" : "off",
        ...(pausedConversation === message.conversation ? {paused:true} : {}),
        ...(active ? {diagnostics: {...current.diagnostics}} : {}),
        ...(history ? {history} : {})});
      return;
    }
    if (message.type === "rescanCapture" || message.type==="recheckCapture") {
      // Check archive may request a fresh sweep, but must not enable
      // an inactive or retired collector. Preserve pending retries.
      if (current?.conversation !== message.conversation) { reply(false); return; }
      // A forced recheck can recover a discarded buffered acknowledgement.
      // Never cancel a native request in flight; the next sweep will
      // revisit earlier rows and the archive deduplicates exact revisions.
      if(message.type==="recheckCapture"){
        current.recheck = Symbol();
        current.deliveryTimeouts=0;
        current.deliveryBlocked=false;
        current.diagnostics.deliveryUnacknowledged=false;
        current.saved.clear();
        current.coverageReported=undefined;
        current.coverageAttempts=0;
        current.diagnostics.coverageUnacknowledged=false;
        current.diagnostics.encodingUnavailable=false;
        current.diagnostics.largeUnavailable=false;
        current.diagnostics.extendedUnavailable=false;
        clearTimeout(current.coverageRetryTimer);current.coverageRetryTimer=undefined;
      }
      current.dirty = true;
      current.emptyRetries = 0;
      schedule(current, 0);
      reply(true);
      return;
    }
    if (message.type === "pauseCapture") {
      pausedConversation = message.conversation;
      if (current?.conversation === message.conversation) stop();
      reply(true);
      return;
    }
    if (pausedConversation === message.conversation && message.type === "startRemembered" && message.reenable !== true) {
      reply(true);
      return;
    }
    if (message.type === "retireCapture") {
      retiredConversation = message.conversation;
      if (current?.conversation === message.conversation) stop("retired");
      reply(true);
      return;
    }
    if (message.type === "stopRemembered") {
      if (current?.remembered) stop();
      reply(true);
      return;
    }
    pausedConversation = undefined;
    if (retiredConversation === message.conversation) {
      if (message.type === "startRemembered" && message.reenable !== true) {
        reply(true);
        return;
      }
      retiredConversation = undefined;
    }
    if (current) {
      if (current.conversation === message.conversation &&
            (message.type === "startCapture" || (message.type === "startRemembered" && current.remembered))) {
        if (message.preferences) applyPreferences(current, message.preferences);
        reply(true);
        return;
      }
      stop();
      if (message.type === "toggle") { reply(true); return; }
    }
    const state = {
      conversation: message.conversation,
      remembered: message.type === "startRemembered",
      preferences: protocol.capturePreferences(message.preferences),
      saved: new Set(),
      fingerprints:new Map(),
      fingerprintUnits:0,
      focus: new Map(),
      preferFocus: true,
      window: new Map(),
      diagnostics: {scanned:0,roleElements:0,identifiedElements:0,timelineUnits:0,timelineIds:0,transcriptItems:0,candidates:0,submitted:0,committed:0,buffered:0,fingerprintHits:0,fingerprintMisses:0,completedSweeps:0,limitedSweeps:0,unconfirmed:0,packedWireAcknowledgements:0,encodingUnavailable:false,coverageUnacknowledged:false,deliveryUnacknowledged:false,failure:null},
      emptyRetries: 0,
      retryDelay: steadyMs
    };
    current = state;
    state.observer = new MutationObserver((records) => {
      if (!checkRoute(state)) return;
      if (!canObserve(state)) {
        // Visibility may change before its event is dispatched. The
        // observer callback has already drained its pending records,
        // so takeRecords() in syncDomWatch cannot detect this interval.
        // Preserve uncertainty without inspecting any hidden node.
        if (state.observing && records.length) markGap(state);
        return;
      }
      // The root and stop-button selectors depend on elements and their
      // attributes. A bounded batch of character-data-only changes cannot
      // change either match, and any preceding structural change already
      // scheduled a full check. Scan and async delivery still revalidate.
      const textOnly = state.root?.isConnected === true && records.length <= maxMutationRecords &&
        records.every(record => record.type === "characterData");
      const root = textOnly ? state.root : captureRoot();
      const active = textOnly ? state.streaming : streaming();
      // A bounded callback can skip transient rows in an oversized
      // mutation burst. A later full scan cannot certify that history.
      if (root && records.length > maxMutationRecords) markGap(state);
      if (root !== state.root || active !== state.streaming || records.length > maxMutationRecords) {
        state.dirty = true;
      } else if (root) {
        trackMutations(state, root, records, active);
      }
      if (state.dirty || state.focus.size) schedule(state, sliceMs);
    });
    // CSS content-visibility and viewport-dependent rendering can expose
    // text after a user scroll without mutating the observed DOM. Schedule
    // a normal bounded sweep after scrolling settles, never scroll or
    // navigate automatically. Older browsers simply retain mutation scans.
    if(typeof document.addEventListener==="function"){
      state.scrollListener=event=>{
        if (!checkRoute(state) || !canObserve(state)) return;
        const root=captureRoot();
        if(!root)return;
        const {target}=event;
        const inside=target!==document&&target!==root&&root.contains(target);
        if(!inside&&target!==document&&target!==root&&!target?.contains?.(root))return;
        const owner=inside?protocol.containingMessage(target):null;
        const marker=owner&&protocol.messageMarker(owner);
        // A code block or another scroller inside an identified message
        // can change its rendered text without changing the transcript's
        // viewport. Revisit that owner and any independent nested rows.
        // Keep the full sweep for ambiguous ownership and page scrolling.
        if(marker?.id&&(marker.role==="user"||marker.role==="assistant")&&
            owner!==root&&root.contains(owner)&&!protocol.containingMessage(owner.parentElement)){
          focusOn(state,owner,false);
          if(target.firstElementChild&&target.querySelector?.(protocol.messageSelector))focusOn(state,target,true);
        }else state.dirty=true;
        state.emptyRetries=0;
        schedule(state);
      };
      document.addEventListener("scrollend",state.scrollListener,{capture:true,passive:true});
      state.visibilityListener = () => {
        if (checkRoute(state)) syncDomWatch(state);
      };
      document.addEventListener("visibilitychange", state.visibilityListener);
    }
    state.stopNavigation = watchNavigation(state);
    status(state, "waiting");
    syncDomWatch(state);
    reply(true);
  });
})();

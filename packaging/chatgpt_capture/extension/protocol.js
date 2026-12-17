(() => {
  const uuidPattern = "[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}";
  const canonicalConversationPattern = new RegExp(`^${uuidPattern}$`);
  const conversationPattern = new RegExp(`^/(?:g/[a-z0-9_-]{1,160}/)?c/(${uuidPattern})/?$`, "i");
  const messagePattern = new RegExp(`^${uuidPattern}$`, "i");
  const revisionPattern = new RegExp(`^${uuidPattern}-[0-9a-f]{64}$`);
  // ChatGPT's newer signed-in timeline has separate user/assistant units
  // within a shared turn wrapper. Never treat the shared wrapper as a message.
  const unitSelector = '[data-chatgpt-search-unit-key],[data-content-search-unit-key][data-chatgpt-search-message-ids]';
  const transcriptSelector = 'li[data-message-role][id]';
  const messageSelector = `[data-message-author-role],${unitSelector},${transcriptSelector}`;
  const hiddenSelector = '[hidden],[aria-hidden="true"],[inert]';
  const unmaskedSuffix = `:not(${hiddenSelector},:is(${hiddenSelector}) *)`;
  const encoding = new TextEncoder();
  const normalTextBytes = 512 * 1024;
  const legacyTextBytes = 1024 * 1024;
  const maxTextBytes = 2 * legacyTextBytes;
  const maxFrameBytes = 768 * 1024;
  const legacyLargeFrameBytes = 1536 * 1024;
  const maxLargeFrameBytes = 2 * legacyLargeFrameBytes;
  const maxMessages = 16;

  function capturePreferences(value) {
    return {
      profile: value?.profile === "low-impact" ? "low-impact" : "balanced",
      background: value?.background !== false
    };
  }

  function conversationId(value) {
    if (!value) return null;
    let url;
    try {
      url = new URL(value);
    } catch {
      return null;
    }
    if (url.origin !== "https://chatgpt.com" || url.username || url.password) return null;
    return conversationPattern.exec(url.pathname)?.[1].toLowerCase() ?? null;
  }

  // For IDs already supplied by local storage or an extension message.
  // Actual page and sender URLs still go through conversationId.
  function isCanonicalConversationId(value) {
    return typeof value === "string" && value.length === 36 && canonicalConversationPattern.test(value);
  }

  function encodedSize(value) {
    return encoding.encode(JSON.stringify(value)).byteLength;
  }

  // Exact JSON UTF-8 size for the fixed, validated wire schema.
  // Count escaping without materializing another serialized message
  // and its encoded byte buffer merely to enforce a size limit.
  function jsonStringContentBytes(text) {
    let bytes = 0;
    let start = 0;
    // Long source lines and prose often have very few escaped or
    // non-ASCII units. Skip safe ASCII spans in the regex engine.
    // Cap the sparse path so dense Unicode/escape input uses the
    // original linear, allocation-free scalar loop.
    if (text.length >= 4096) {
      const special = /[^\x20-\x21\x23-\x5b\x5d-\x7e]/g;
      for (let n = 0; n < 128; n++) {
        if (!special.test(text)) return bytes + text.length - start;
        const i = special.lastIndex - 1;
        bytes += i - start;
        const c = text.charCodeAt(i);
        if (c < 32) bytes += c === 8 || c === 9 || c === 10 || c === 12 || c === 13 ? 2 : 6;
        else if (c === 34 || c === 92) bytes += 2;
        else if (c < 128) bytes++;
        else if (c < 2048) bytes += 2;
        else if (c >= 0xd800 && c <= 0xdfff) {
          const next = text.charCodeAt(i + 1);
          if (c <= 0xdbff && next >= 0xdc00 && next <= 0xdfff) {
            bytes += 4;
            special.lastIndex++;
          } else bytes += 6;
        } else bytes += 3;
        start = special.lastIndex;
      }
    } else if (!/[^\x20-\x21\x23-\x5b\x5d-\x7e]/.test(text)) return text.length;
    for (let i = start; i < text.length; i++) {
      const c = text.charCodeAt(i);
      if (c < 32) bytes += c === 8 || c === 9 || c === 10 || c === 12 || c === 13 ? 2 : 6;
      else if (c === 34 || c === 92) bytes += 2;
      else if (c < 128) bytes++;
      else if (c < 2048) bytes += 2;
      else if (c >= 0xd800 && c <= 0xdfff) {
        const next = text.charCodeAt(i + 1);
        if (c <= 0xdbff && next >= 0xdc00 && next <= 0xdfff) {
          bytes += 4;
          i++;
        } else bytes += 6; // JSON.stringify escapes unmatched surrogates.
      } else bytes += 3;
    }
    return bytes;
  }
  function messageWireSize(message) {
    if (Object.hasOwn(message,"text_b64")) return '{"message_id":"","role":"","text_b64":""}'.length +
      message.message_id.length + message.role.length + message.text_b64.length;
    return '{"message_id":"","role":"","text":""}'.length +
      message.message_id.length + message.role.length + jsonStringContentBytes(message.text);
  }
  function emptyRequestWireSize(conversation) {
    return '{"conversation":"","messages":[]}'.length + conversation.length;
  }
  function requestWireSize(request) {
    let bytes = emptyRequestWireSize(request.conversation);
    for (let i = 0; i < request.messages.length; i++)
      bytes += messageWireSize(request.messages[i]) + Number(i > 0);
    return bytes;
  }

  function validText(value, limit=maxTextBytes) {
    if(typeof value !== "string" || value.length > limit || !/\S/.test(value) ||
      value.includes("\0") || !value.isWellFormed())return false;
    return fitsUtf8(value,limit);
  }

  // Call only with already validated, well-formed UTF-16.
  function fitsUtf8(value,limit) {
    if(value.length>limit)return false;
    // A well-formed UTF-16 string needs at most three UTF-8 bytes per
    // code unit (surrogate pairs use four bytes for two units).
    // Large ASCII and multilingual messages also avoid an encoded copy.
    if (value.length <= Math.floor(limit/3)) return true;
    let bytes = value.length;
    // Long source and log messages are often nearly all ASCII. Skip
    // those runs in the regex engine, then use the scalar loop for dense
    // multilingual text. A high surrogate always has a low one here.
    const nonAscii = /[^\x00-\x7f]/g;
    for (let n = 0; n < 128; n++) {
      if (!nonAscii.test(value)) return true;
      const c = value.charCodeAt(nonAscii.lastIndex - 1);
      bytes += c < 2048 ? 1 : 2;
      if (c >= 0xd800 && c <= 0xdbff) nonAscii.lastIndex++;
      if (bytes > limit) return false;
    }
    for(let i=nonAscii.lastIndex;i<value.length;i++){
      const c=value.charCodeAt(i);
      if(c<128)continue;
      if(c<2048)bytes++;
      else if(c>=0xd800&&c<=0xdbff){bytes+=2;i++;}
      else bytes+=2;
      if(bytes>limit)return false;
    }
    return true;
  }

  function validMessage(message) {
    return message && Object.keys(message).length === 3
      && typeof message.message_id === "string" && revisionPattern.test(message.message_id)
      && (message.role === "user" || message.role === "assistant") &&
      (Object.hasOwn(message,"text") ? validText(message.text) : validPackedText(message.text_b64));
  }

  function validPackedText(value) {
    if(typeof value!=="string"||!value.length||value.length>4*Math.ceil(maxTextBytes/3)||value.length%4)return false;
    try{
      let bytes;
      if (typeof Uint8Array.fromBase64 === "function") {
        // The native decoder validates the alphabet itself, but accepts
        // ASCII whitespace. Reject it to preserve our canonical wire form.
        if (/[\t\n\f\r ]/.test(value)) return false;
        // Strict padding and zero overflow bits enforce the same
        // canonical form as the legacy binary-string round trip.
        bytes = Uint8Array.fromBase64(value, {lastChunkHandling: "strict"});
      } else {
        if (/[^A-Za-z0-9+/=]/.test(value)) return false;
        // With a complete four-character final group, only the unused
        // bits of its last data sextet need an explicit canonical check.
        // atob still rejects misplaced or excessive padding.
        if (value.endsWith("=") && (value.endsWith("==")
          ? !"AQgw".includes(value[value.length-3])
          : !"AEIMQUYcgkosw048".includes(value[value.length-2]))) return false;
        const binary = atob(value);
        if (binary.length > maxTextBytes) return false;
        // atob returns one code unit per byte. Fill the final buffer
        // directly instead of invoking a mapping callback per byte.
        bytes = new Uint8Array(binary.length);
        for (let i=0;i<binary.length;i++) bytes[i]=binary.charCodeAt(i);
      }
      if(bytes.length>maxTextBytes)return false;
      // Fatal UTF-8 decoding guarantees well-formed UTF-16 and the
      // decoded byte length is already known. Only content checks remain.
      const text=new TextDecoder("utf-8",{fatal:true,ignoreBOM:true}).decode(bytes);
      return /\S/.test(text)&&!text.includes("\0");
    }catch{return false;}
  }

  // Ordinary text stays unchanged. JSON escaping can otherwise make a
  // valid message exceed its bounded native wire frame.
  // Encode only that rare case, preserving the original revision digest.
  function fitMessage(conversation,message,wireBytes=messageWireSize(message)) {
    if(emptyRequestWireSize(conversation)+wireBytes<=maxFrameBytes)return message;
    if(!validText(message.text))return null;
    return fitValidatedMessage(conversation,message,wireBytes,messageTier(message,wireBytes));
  }

  // Use only after validating the exact observed body and classifying it.
  // The worker and native host still validate the delivered frame.
  function fitValidatedMessage(conversation,message,wireBytes,tier) {
    const overhead=emptyRequestWireSize(conversation);
    if(overhead+wireBytes<=maxFrameBytes)return message;
    const frameLimit=tier==="extended"?maxLargeFrameBytes:legacyLargeFrameBytes;
    if(tier!=="ordinary"&&overhead+wireBytes<=frameLimit)return message;
    const bytes=encoding.encode(message.text);
    let text_b64;
    if (typeof bytes.toBase64 === "function") {
      text_b64 = bytes.toBase64();
    } else {
      const pieces=[];
      for(let offset=0;offset<bytes.length;offset+=8192)pieces.push(String.fromCharCode(...bytes.subarray(offset,offset+8192)));
      text_b64 = btoa(pieces.join(""));
    }
    const packed={message_id:message.message_id,role:message.role,text_b64};
    return overhead+messageWireSize(packed)<=frameLimit?packed:null;
  }

  // Only already validated messages are passed here. Retain the legacy
  // 512 KiB text/768 KiB batch budget; larger records travel alone.
  function exceedsTextBytes(message,limit) {
    if(Object.hasOwn(message,"text_b64")){
      const s=message.text_b64;
      return (s.length/4)*3-(s.endsWith("==")?2:s.endsWith("=")?1:0)>limit;
    }
    // Callers have already validated the text. Short UTF-16 strings
    // provably fit the ordinary UTF-8 limit without another full scan.
    return !fitsUtf8(message.text,limit);
  }
  function largeMessage(message) {return exceedsTextBytes(message,normalTextBytes);}
  function extendedMessage(message) {return exceedsTextBytes(message,legacyTextBytes);}
  function messageTier(message,wireBytes) {
    // Exact wire bytes upper-bound the UTF-8 body length. Check the next
    // raw threshold only when that bound cannot already classify it.
    if(wireBytes<=normalTextBytes||!largeMessage(message))return "ordinary";
    return wireBytes>legacyTextBytes&&extendedMessage(message)?"extended":"large";
  }
  function largeRequest(request,bytes=requestWireSize(request)) {
    // Exact validated JSON wire size bounds each decoded message's UTF-8
    // size (JSON escaping and base64 can only increase it).
    return bytes>maxFrameBytes||(bytes>normalTextBytes&&request.messages.some(largeMessage));
  }
  function extendedRequest(request,bytes=requestWireSize(request)) {
    return bytes>legacyLargeFrameBytes||(bytes>legacyTextBytes&&request.messages.some(extendedMessage));
  }

  async function revisionHash(role, text) {
    const digest = await crypto.subtle.digest("SHA-256", encoding.encode(JSON.stringify([role, text])));
    return Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, "0")).join("");
  }

  function revisionFromHash(id, hash) {
    return `${id.toLowerCase()}-${hash}`;
  }

  async function revision(id, role, text) {
    return revisionFromHash(id, await revisionHash(role, text));
  }

  function hasVisibilityMask(element) {
    return !!element.closest?.(hiddenSelector);
  }

  function rendered(element) {
    return !hasVisibilityMask(element)
      && element.checkVisibility({checkOpacity: true, checkVisibilityCSS: true});
  }

  function firstUnmaskedElement(doc, selector) {
    const first = doc.querySelector?.(selector);
    if (!first || !hasVisibilityMask(first)) return first;
    // A masked stale copy can precede the active transcript root or row.
    // Exclude masks and their descendants without loading all matches or
    // requiring a CSS box on a wrapper.
    return doc.querySelector(selector + unmaskedSuffix);
  }

  function nextAfterSubtree(walker, maxParents = Infinity) {
    for (let depth = 0; depth < maxParents && walker.currentNode !== walker.root; depth++) {
      const sibling = walker.nextSibling();
      if (sibling) return sibling;
      if (!walker.parentNode()) break;
    }
    return null;
  }

  // Explicit local inspection of already-mounted navigation links only.
  // Never read titles, chat text, hidden DOM, or fetch additional pages.
  function visibleHistoryInventory(doc) {
    const ids=new Set();
    if(!doc.body)return {ids:[],limited:false};
    const walker=doc.createTreeWalker(doc.body,NodeFilter.SHOW_ELEMENT);
    const excluded = `main,[role=main],${messageSelector}`;
    let skipSubtree = false;
    for(let n=0;n<4096;n++){
      const node = skipSubtree ? nextAfterSubtree(walker) : walker.nextNode();
      if(!node)return {ids:[...ids],limited:false};
      // Descendants of these nodes can never supply eligible links.
      // Prune them without spending the inspection budget on conversation DOM.
      skipSubtree = node.matches?.(excluded);
      if(skipSubtree||!node.matches?.("a[href]")||!node.closest("nav,aside,[role=navigation]")||node.closest(excluded)||!rendered(node))continue;
      const id=conversationId(node.href);
      if(id)ids.add(id);
      if(ids.size===32)return {ids:[...ids],limited:true};
    }
    return {ids:[...ids],limited:true};
  }

  // A display:contents message wrapper has no CSS box, even when its
  // actual message prose is visible. Check the wrapper's explicit
  // visibility constraints, then require a rendered prose container.
  // Do not use innerText on a boxless wrapper (it can fall back to
  // textContent and include hidden or auxiliary text).
  function wrapperVisibility(element) {
    if (rendered(element)) return "rendered";
    if (hasVisibilityMask(element) ||
        typeof getComputedStyle !== "function") return null;
    if (getComputedStyle(element).display !== "contents") return null;
    for (let node = element; node; node = node.parentElement) {
      const style = getComputedStyle(node);
      if (style.display === "none" || style.visibility !== "visible" ||
          Number(style.opacity) === 0 || style.contentVisibility === "hidden") return null;
    }
    return "contents";
  }

  function singleSourceId(raw) {
    if (typeof raw !== "string" || raw.length > 2048) return null;
    const normalized = raw.trim().toLowerCase();
    if (normalized.length === 36) return messagePattern.test(normalized) ? normalized : null;
    if (normalized.length === 73) {
      // Two UUIDs can fit this length only with a single separator.
      const first = normalized.slice(0, 36);
      return (normalized[36] === " " || /\s/.test(normalized[36])) &&
        normalized.startsWith(first, 37) && messagePattern.test(first) ? first : null;
    }
    const tokens = normalized.split(/\s+/);
    const id = tokens[0];
    // Distinct IDs are ambiguous. Once the first ID is valid, matching
    // tokens need no separate validation.
    return tokens.length <= 32 && messagePattern.test(id) && tokens.every(token => token === id) ? id : null;
  }

  function messageMarker(element) {
    if (!element.matches) return null;
    if (element.matches("[data-message-author-role]")) {
      const {messageAuthorRole:role,messageId:id}=element.dataset;
      return {layout:"legacy",role,id};
    }
    if (element.matches(unitSelector)) {
      const key=element.getAttribute("data-chatgpt-search-unit-key") ??
        element.getAttribute("data-content-search-unit-key") ?? "";
      const role=key.endsWith(":user")?"user":key.endsWith(":assistant")?"assistant":null;
      return role ? {layout:"timeline",role,id:singleSourceId(element.getAttribute("data-chatgpt-search-message-ids"))} : null;
    }
    if (element.matches(transcriptSelector) && element.closest("ol[data-conversation-transcript]")) {
      return {layout:"transcript",role:element.getAttribute("data-message-role"),id:element.id};
    }
    return null;
  }

  function containingMessage(element) {
    return element?.closest?.(messageSelector) ?? null;
  }

  function* replacementMessageElements(root, id, role, previous, budget) {
    if (!messagePattern.test(id) || (role !== "user" && role !== "assistant")) return;
    const selectors = [
      `[data-message-author-role="${role}"][data-message-id="${id}" i]`,
      `[data-chatgpt-search-unit-key$=":${role}"][data-chatgpt-search-message-ids~="${id}" i]`,
      `[data-content-search-unit-key$=":${role}"][data-chatgpt-search-message-ids~="${id}" i]`,
      `li[data-message-role="${role}"][id="${id}" i]`
    ];
    const anchors = new Set();
    for (const selector of selectors) {
      const element = firstUnmaskedElement(root, selector);
      if (!element || anchors.has(element)) continue;
      anchors.add(element);
      if (element !== previous) yield element;
    }
    // A first match can be a hidden placeholder or a stale copy. Keep
    // the targeted lookups above, then look locally for another matching
    // element without materializing every match or walking the prefix.
    if (!anchors.size || !budget.remaining || !root.ownerDocument) return;
    const walker = root.ownerDocument.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
    const selector = selectors.join(",");
    const seen = new Set(anchors);
    let copies = 0;
    for (const anchor of anchors) {
      if (!root.contains(anchor)) continue;
      const hidden = anchor.closest?.(hiddenSelector);
      let skip = !!hidden && root.contains(hidden);
      walker.currentNode = skip ? hidden : anchor;
      for (let near = 0; near < 32 && budget.remaining > 0; near++) {
        const element = skip ? nextAfterSubtree(walker,16) : walker.nextNode();
        skip = false;
        if (!element) break;
        budget.remaining--;
        if (element === previous || seen.has(element) || !element.matches?.(selector)) continue;
        seen.add(element);
        yield element;
        if (++copies === 4) return;
        if (!root.contains(element)) break;
      }
    }
  }

  function modernContent(element, role, layout, id) {
    const belongsToUnit = node => {
      let owner = containingMessage(node);
      if (!owner || owner === element) return true;
      // A duplicate timeline wrapper can own the actual prose. Follow
      // only matching wrappers back to the enclosing unit, never cross
      // a different message identity. The nested unit is skipped by
      // visibleMessage, so its content must be retained here.
      for (let depth = 0; owner && depth < 16; depth++) {
        const marker = messageMarker(owner);
        if (layout !== "timeline" || marker?.layout !== layout ||
            marker.role !== role || marker.id !== id) return false;
        owner = containingMessage(owner.parentElement);
        if (owner === element) return true;
      }
      return false;
    };
    const topLevel = (selector, scope=element) => Array.from(scope.querySelectorAll(selector)).filter(node =>
      belongsToUnit(node) && !node.parentElement?.closest(selector + ",details"));
    if (role === "user") {
      // A prompt can have multiple scoped text containers. Do not let
      // a hidden first copy suppress the visible sections, or include
      // text belonging to a different message.
      return topLevel("[data-user-message-bubble]").flatMap(bubble => {
        const copies=topLevel("[data-user-message-copy],.whitespace-pre-wrap",bubble);
        if(copies.length)return copies;
        // Preserve the existing bubble-only fallback, but never read
        // an entire role unit or a bubble containing another role.
        return bubble.querySelector(messageSelector)?[]:[bubble];
      });
    }
    if (layout === "transcript") return topLevel("[data-assistant-markdown]");
    // Prefer a body scoped to the answer, including rendered rich replies.
    // Older variants of the same timeline use a markdown style marker.
    const bodies=topLevel("[data-response-body]");
    // A hidden placeholder must not suppress an otherwise eligible
    // rendered markdown response during a host layout transition.
    if (bodies.some(rendered)) return bodies;
    return topLevel('[data-markdown-text-style="assistant-message"],.markdown');
  }

  function proseCandidates(element, {role, id, layout}) {
    // Select the supported rendered prose containers and exclude details
    // and nested message roles. The host can change these selectors.
    let content;
    if (layout !== "legacy") content = modernContent(element,role,layout,id);
    else if (role === "assistant") content = element.querySelectorAll(".markdown");
    else {
      const copies = element.querySelectorAll(".whitespace-pre-wrap");
      // A legacy prompt may also have separate visible text sections.
      // Reject nested copies and prose owned by another message; a
      // whole-wrapper fallback is safe only with no nested role unit.
      if (copies.length === 1) {
        const node = copies[0];
        return containingMessage(node) === element && !node.parentElement?.closest(".whitespace-pre-wrap,details")
          ? copies : [];
      }
      content = copies.length ? Array.from(copies).filter(node =>
        containingMessage(node) === element && !node.parentElement?.closest(".whitespace-pre-wrap,details"))
        : element.querySelector(messageSelector) ? [] : [element];
    }
    return content;
  }

  function eligibleProse(element, node, role, layout, wrapperRendered) {
    return !(layout === "legacy" && role === "assistant" && (node.closest("[data-message-author-role]") !== element
          || node.parentElement.closest(".markdown,details"))) &&
      ((wrapperRendered && node === element) || rendered(node));
  }

  // A history control needs a visibly rendered, attributable anchor,
  // but it does not need to allocate or inspect the message text.
  function hasVisibleMessageAnchor(element) {
    const marker = messageMarker(element);
    if ((marker?.role !== "user" && marker?.role !== "assistant") ||
        typeof marker.id !== "string" || !messagePattern.test(marker.id)) return false;
    const visibility = wrapperVisibility(element);
    if (!visibility) return false;
    for (const node of proseCandidates(element, marker)) {
      if (eligibleProse(element, node, marker.role, marker.layout, visibility === "rendered")) return true;
    }
    return false;
  }

  function singleTextDescendant(element) {
    // Short prompts and simple Markdown paragraphs often have exactly
    // one text node. Bound the shortcut and let the walker handle branches.
    for (let depth = 0; depth < 4; depth++) {
      const child = element.firstChild;
      if (!child || child.nextSibling !== null) return null;
      if (child.nodeType === 3) return child;
      if (child.nodeType !== 1) return null;
      element = child;
    }
    return null;
  }

  function visibleMessage(element, skipAssistant = false, marker=messageMarker(element)) {
    if (!marker) return null;
    const {role,id,layout}=marker;
    if ((role !== "user" && role !== "assistant") || (skipAssistant && role === "assistant")) return null;
    const visibility = wrapperVisibility(element);
    if (!visibility) return null;
    if (typeof id !== "string" || !messagePattern.test(id)) return {limited: true};
    if (layout === "timeline") {
      const parent=element.parentElement?.closest(unitSelector);
      const outer=parent && messageMarker(parent);
      if (outer?.layout==="timeline" && outer.role===role && outer.id===id) return null;
    }
    let text = "";
    let sourceUnits = 0;
    let sourceNodes = 0;
    let parts = 0;
    for (const node of proseCandidates(element, marker)) {
      // Reuse a rendered wrapper check only within this synchronous call.
      // Boxless wrappers and separate prose nodes still need their own check.
      if (!eligibleProse(element, node, role, layout, visibility === "rendered")) continue;
      // Guard innerText's allocation for pathological source messages.
      // This conservative preflight can reject a message whose rendered
      // text would be smaller after Chrome hides or collapses source text.
      const single = singleTextDescendant(node);
      if (single) {
        sourceUnits += single.length;
        if (sourceUnits > maxTextBytes || ++sourceNodes > 8192) return {limited: true};
      } else {
        const walker = node.ownerDocument.createTreeWalker(node, NodeFilter.SHOW_TEXT);
        for (let child = walker.nextNode(); child; child = walker.nextNode()) {
          sourceUnits += child.length;
          if (sourceUnits > maxTextBytes || ++sourceNodes > 8192) return {limited: true};
        }
      }
      const part = node.innerText;
      if (typeof part !== "string") return {limited: true};
      const separator = parts ? "\n\n" : "";
      if (text.length + separator.length + part.length > maxTextBytes) return {limited: true};
      text += separator + part;
      parts++;
    }
    if (!parts) return {limited: true};
    return text.trim() ? {element, id, role, text} : null;
  }

  globalThis.codexFreeCaptureProtocol = Object.freeze({
    conversationId, isCanonicalConversationId, capturePreferences, encodedSize, messageWireSize, emptyRequestWireSize, requestWireSize,
    maxFrameBytes, maxLargeFrameBytes, legacyLargeFrameBytes, normalTextBytes, legacyTextBytes, maxTextBytes, maxMessages, validText, validMessage,
    revision, revisionHash, revisionFromHash, fitMessage,fitValidatedMessage,messageTier,largeMessage,largeRequest,extendedMessage,extendedRequest,
    visibleMessage, hasVisibleMessageAnchor, messageSelector, messageMarker, containingMessage,
    replacementMessageElements,visibleHistoryInventory,firstUnmaskedElement,hasVisibilityMask,
    hiddenSelector,nextAfterSubtree
  });
})();

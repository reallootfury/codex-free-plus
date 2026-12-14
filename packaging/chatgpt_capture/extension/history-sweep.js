(() => {
  if (globalThis.codexFreeHistorySweep) return;

  const limits = Object.freeze({standard:{steps:12,ms:60_000},extended:{steps:48,ms:180_000}});
  const pollMs = 300;
  const settleMs = 600;
  const topWaitMs = 1_800;
  const userInput = ["wheel", "touchstart", "pointerdown", "keydown"];
  let current;
  let last;

  const canScroll = node => typeof node?.scrollTo === "function" && node.clientHeight >= 32
    && node.scrollHeight > node.clientHeight + 1;
  const hasScroll = node => canScroll(node) &&
    ["auto", "scroll", "overlay"].includes(getComputedStyle(node).overflowY);

  function renderedScroller(root, outer) {
    // A page shell and its transcript can both scroll. Use a rendered
    // message marker to select the nearest container in the transcript.
    // Hidden copies or incomplete markers may precede the rendered row.
    const protocol = globalThis.codexFreeCaptureProtocol;
    const scrollerForRow = row => {
      if (!protocol.hasVisibleMessageAnchor(row)) return null;
      for (let node = row.parentElement, depth = 0; node && node !== root && depth < 16;
           node = node.parentElement, depth++) {
        if (hasScroll(node)) return node;
      }
      return outer;
    };
    const first = protocol.firstUnmaskedElement(root, `:is(${protocol.messageSelector})`);
    if (first) {
      const match = scrollerForRow(first);
      if (match) return match;
      const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
      walker.currentNode = first;
      let markers = 0;
      for (let n = 0; n < 512 && markers < 16; n++) {
        const row = walker.nextNode();
        if (!row) break;
        if (!row.matches(protocol.messageSelector)) continue;
        markers++;
        const later = scrollerForRow(row);
        if (later) return later;
      }
    }
    return null;
  }

  function scrollerFor(root) {
    let outer = null;
    for (let node = root, depth = 0; node && node !== document.body && depth < 16;
         node = node.parentElement, depth++) {
      if (hasScroll(node)) {
        outer = node;
        break;
      }
    }
    const match = renderedScroller(root, outer) ?? outer;
    if (match) return match;
    const page = document.scrollingElement;
    if (root !== document.body && canScroll(page) && page.contains(root)) return page;
    return null;
  }

  function status(conversation) {
    if (current?.conversation === conversation) {
      return {phase: "running", steps: current.steps, limited: current.limited};
    }
    return last?.conversation === conversation ? last.result : undefined;
  }

  function stop(conversation, phase = "stopped") {
    if (current?.conversation !== conversation) return false;
    const run = current;
    current = undefined;
    clearTimeout(run.timer);
    for (const type of userInput) document.removeEventListener(type, run.interrupt, true);
    document.removeEventListener("visibilitychange", run.visibility);
    last = {conversation, result: {phase, steps: run.steps, limited: run.limited}};
    return true;
  }

  function requestViewport(run, snapshot, now, access) {
    const scroller = run.scroller;
    run.viewportGeometry = scroller
      ? [scroller.scrollTop, scroller.scrollHeight, scroller.clientHeight] : undefined;
    run.sweepBefore = snapshot.completedSweeps;
    run.viewportRequiredAt = now;
    run.viewportLimitedBefore = snapshot.limitedSweeps;
    run.viewportRetries = 1;
    if (!access.rescan(run.conversation)) stop(run.conversation, "interrupted");
  }

  function advance(run) {
    const {conversation} = run;
    const access = globalThis.codexFreeHistoryAccess;
    const snapshot = access.inspect(conversation);
    if (!snapshot) return stop(conversation, "interrupted");
    const {root}=snapshot;
    const now = performance.now();
    if (snapshot.limitedSweeps > run.initialLimited) run.limited = true;
    if (now >= run.deadline) return stop(conversation, "time-limit");
    if (root !== run.root || (run.scroller && !run.scroller.contains(root) && !root.contains(run.scroller))) {
      // Lazy loading can remount the transcript on an approved route.
      // The old viewport may have been lost. Reacquire and capture the
      // settled viewport before another move, within the original budget.
      run.root = root;
      run.scroller = undefined;
      run.outerChecked = false;
      run.sweepBefore = undefined;
      run.viewportRequiredAt = undefined;
      run.viewportGeometry = undefined;
      run.postScrollGeometry = undefined;
      run.postScrollGeometryChangedAt = undefined;
      run.settleUntil = now + settleMs;
      run.topSince = undefined;
      run.topHeight = undefined;
      run.topViewport = undefined;
      run.topRequiredAt = undefined;
      run.noScrollSince = undefined;
      run.noScrollHeight = undefined;
      run.noScrollViewport = undefined;
      run.waitingScroller = false;
      run.previousTop = undefined;
      run.previousHeight = undefined;
      run.unchanged = 0;
      run.limited = true;
      return;
    }
    // A collector-driven full sweep may have started before lazy loading
    // changed the post-scroll viewport. Observe geometry even while that
    // sweep is busy; only reuse a traversal started after the last change.
    if (run.sweepBefore === undefined && run.postScrollGeometry && run.scroller) {
      const [top, height, viewport] = run.postScrollGeometry;
      const scroller = run.scroller;
      if (top !== scroller.scrollTop || height !== scroller.scrollHeight || viewport !== scroller.clientHeight) {
        run.postScrollGeometry = [scroller.scrollTop, scroller.scrollHeight, scroller.clientHeight];
        run.postScrollGeometryChangedAt = now;
      }
    }
    if (now < run.settleUntil) return;
    if (snapshot.busy) {
      run.topSince = undefined;
      run.noScrollSince = undefined;
      return;
    }

    if (run.sweepBefore === undefined) {
      // The scroll-end observer may already have finished a whole
      // traversal and delivered its visible text after motion settled.
      // A targeted, stale, interrupted or limited pass cannot substitute.
      const freshTraversal = run.steps > 0 && Number.isFinite(snapshot.lastFullSweepStartedAt)
        && snapshot.lastFullSweepStartedAt >= Math.max(run.settleUntil, run.postScrollGeometryChangedAt ?? 0);
      if (!freshTraversal) {
        requestViewport(run, snapshot, now, access);
        return;
      }
    } else if (snapshot.completedSweeps <= run.sweepBefore) {
      run.topSince = undefined;
      return;
    }
    // A targeted completion can race any explicit viewport rescan, not
    // just the final top geometry rescan. Don't scroll away on that receipt.
    if (run.viewportRequiredAt !== undefined) {
      const geometry = run.viewportGeometry;
      const scroller = run.scroller;
      if (geometry && scroller && (geometry[0] !== scroller.scrollTop
          || geometry[1] !== scroller.scrollHeight || geometry[2] !== scroller.clientHeight)) {
        // Layout changes during an explicit scan may expose content that
        // traversal did not see. Stay at this viewport and request a
        // fresh traversal; the original overall deadline still applies.
        requestViewport(run, snapshot, now, access);
        return;
      }
      const full = Number.isFinite(snapshot.lastFullSweepStartedAt)
        && snapshot.lastFullSweepStartedAt >= run.viewportRequiredAt;
      const limited = snapshot.limitedSweeps > run.viewportLimitedBefore;
      if (!full && !limited && run.viewportRetries < 2) {
        run.viewportRetries++;
        run.sweepBefore = snapshot.completedSweeps;
        if (!access.rescan(conversation)) stop(conversation, "interrupted");
        return;
      }
      if (!full) run.limited = true;
      run.viewportRequiredAt = undefined;
      run.viewportGeometry = undefined;
    }

    // A short chat or a layout still hydrating may have no scroll
    // container. Allow the same bounded quiet window as at the top.
    // A newly hydrated viewport must be captured before scrolling.
    // A still-mounted container can change overflow without resizing.
    // Revalidate the actual scroll policy at a settled viewport, keeping
    // the document scrolling-element fallback separate.
    if (run.scroller && !(run.scroller === document.scrollingElement
        ? canScroll(run.scroller) : hasScroll(run.scroller))) {
      run.scroller = undefined;
      run.outerChecked = false;
      run.waitingScroller = true;
      run.noScrollSince = undefined;
      run.previousTop = undefined;
      run.previousHeight = undefined;
      run.unchanged = 0;
    }
    const scroller = run.scroller ??= scrollerFor(root);
    if (!scroller) {
      run.waitingScroller = true;
      const height = root.scrollHeight, viewport = root.clientHeight;
      const changed = run.noScrollHeight !== undefined &&
        (height !== run.noScrollHeight || viewport !== run.noScrollViewport);
      run.noScrollHeight = height;
      run.noScrollViewport = viewport;
      // A short, non-scrollable transcript can still change layout or
      // reveal viewport-dependent content after its original sweep.
      if (changed) {
        run.noScrollSince = undefined;
        requestViewport(run, snapshot, now, access);
        return;
      }
      if (run.noScrollSweep !== snapshot.completedSweeps) {
        run.noScrollSweep = snapshot.completedSweeps;
        run.noScrollSince = undefined;
      }
      run.noScrollSince ??= now;
      if (now - run.noScrollSince >= topWaitMs) stop(conversation, "no-scroll");
      return;
    }
    if (run.waitingScroller) {
      run.waitingScroller = false;
      run.noScrollSince = undefined;
      run.noScrollHeight = undefined;
      run.noScrollViewport = undefined;
      run.sweepBefore = undefined;
      run.viewportRequiredAt = undefined;
      run.viewportGeometry = undefined;
      run.topHeight = undefined;
      run.topViewport = undefined;
      run.topRequiredAt = undefined;
      run.settleUntil = now + settleMs;
      return;
    }
    if (!run.outerChecked) {
      run.outerChecked = true;
      if (scroller === root || !root.contains(scroller)) {
        // A nested transcript can become eligible during the first
        // capture. Recheck once before using the fallback shell, and
        // capture the newly selected viewport before moving it.
        const nested = renderedScroller(root, scroller);
        if (nested && nested !== scroller) {
          run.scroller = nested;
          requestViewport(run, snapshot, now, access);
          return;
        }
      }
    }
    const top = scroller.scrollTop;
    if (top <= 1) {
      // Lazy-loaded earlier pages can arrive while scrollTop remains zero.
      // Count quiet time only after the last completed capture and layout change.
      const height = scroller.scrollHeight, viewport = scroller.clientHeight;
      const changed = run.topHeight !== height || run.topViewport !== viewport;
      // A resize can occur during a full traversal, too. A newer start
      // timestamp alone does not certify the newly observed geometry.
      // Demand a traversal begun at or after this observation.
      const fullStartedAt = snapshot.lastFullSweepStartedAt;
      const needsSweep = run.topHeight !== undefined && changed;
      if (changed || run.topSweep !== snapshot.completedSweeps) {
        run.topHeight = height;
        run.topViewport = viewport;
        run.topSweep = snapshot.completedSweeps;
        run.topSince = undefined;
      }
      if (needsSweep) {
        run.topRequiredAt = now;
        run.topRetries = 1;
        run.sweepBefore = snapshot.completedSweeps;
        if (!access.rescan(conversation)) stop(conversation, "interrupted");
        return;
      }
      // A completed targeted sweep may race an explicitly requested full
      // scan. A completion counter alone does not certify changed geometry.
      // Retry once, then mark the outcome limited instead of waiting forever.
      if (run.topRequiredAt !== undefined) {
        if (Number.isFinite(fullStartedAt) && fullStartedAt >= run.topRequiredAt) {
          run.topRequiredAt = undefined;
        } else if (run.topRetries < 2) {
          run.topRetries++;
          run.sweepBefore = snapshot.completedSweeps;
          if (!access.rescan(conversation)) stop(conversation, "interrupted");
          return;
        } else {
          run.limited = true;
          run.topRequiredAt = undefined;
        }
      }
      run.topSince ??= now;
      if (now - run.topSince >= topWaitMs) stop(conversation, "top");
      return;
    }
    run.topSince = undefined;
    run.topHeight = undefined;
    run.topViewport = undefined;
    run.topRequiredAt = undefined;
    if (run.steps >= run.maxSteps) return stop(conversation, "step-limit");
    if (top === run.previousTop && scroller.scrollHeight === run.previousHeight) {
      if (++run.unchanged >= 2) return stop(conversation, "blocked");
    } else {
      run.unchanged = 0;
    }
    run.previousTop = top;
    run.previousHeight = scroller.scrollHeight;
    scroller.scrollTo({top: Math.max(0, top - Math.max(1, Math.floor(scroller.clientHeight * 0.75))), behavior: "instant"});
    run.postScrollGeometry = [scroller.scrollTop, scroller.scrollHeight, scroller.clientHeight];
    run.postScrollGeometryChangedAt = undefined;
    run.steps++;
    run.sweepBefore = undefined;
    run.viewportRequiredAt = undefined;
    run.viewportGeometry = undefined;
    run.settleUntil = now + settleMs;
  }

  function schedule(run) {
    run.timer = setTimeout(() => {
      if (current !== run) return;
      try { advance(run); }
      catch { stop(run.conversation, "interrupted"); }
      if (current === run) schedule(run);
    }, pollMs);
  }

  function start(conversation, mode="standard") {
    if(!Object.hasOwn(limits,mode))return false;
    if (current) return current.conversation === conversation;
    const snapshot = globalThis.codexFreeHistoryAccess?.inspect(conversation);
    if (!snapshot) return false;
    const scroller = scrollerFor(snapshot.root);
    const now = performance.now();
    const run = {
      conversation, root: snapshot.root, scroller, deadline: now + limits[mode].ms, maxSteps:limits[mode].steps, settleUntil: now,
      steps: 0, unchanged: 0, initialLimited: snapshot.limitedSweeps, limited: false,
      interrupt(event) { if (event.isTrusted) stop(conversation, "stopped"); },
      visibility() { if (document.visibilityState === "hidden") stop(conversation, "interrupted"); }
    };
    current = run;
    for (const type of userInput) document.addEventListener(type, run.interrupt, {capture: true, passive: true});
    document.addEventListener("visibilitychange", run.visibility);
    schedule(run);
    return true;
  }

  globalThis.codexFreeHistorySweep = Object.freeze({status, stop});
  chrome.runtime.onMessage.addListener((message, sender, reply) => {
    if (sender.id !== chrome.runtime.id || !["startCaptureHistory", "stopCaptureHistory"].includes(message?.type)) return;
    if (globalThis.codexFreeCaptureProtocol?.conversationId(location.href) !== message.conversation) return;
    reply(message.type === "startCaptureHistory" ? start(message.conversation,message.mode) : stop(message.conversation));
  });
})();

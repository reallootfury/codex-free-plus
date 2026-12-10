(() => {
  const el=id=>document.getElementById(id);
  const update=(node,property,value)=>{
    if(node[property]!==value)node[property]=value;
  };
  const origin={origins:["https://chatgpt.com/*"]};
  let state,busy=false;
  let folder, archiveBusy = false;
  const directory = el("archive-directory");
  const archiveStatus = el("archive-status");
  const reveal = el("archive-reveal");
  const refreshFolder = el("archive-refresh");
  const profile = el("capture-profile");
  const background = el("capture-background");
  const resetPreferences = el("reset-preferences");
  const loadedRefresh=el("loaded-refresh"), loadedStatus=el("loaded-status"), loadedRows=el("loaded-rows");
  const loadedRecheck=el("loaded-recheck");
  const loadedResume=el("loaded-resume"),loadedNext=el("loaded-next");
  let loadedCursor=null,loadedNextCursor=null;
  const healthRefresh=el("health-refresh");
  const recoveryStatus=el("recovery-status");
  let lastRecoveryCheck="";
  const defaults = {profile:"balanced",background:true};
  const approvalViews={remembered:{},excluded:{}};
  el("version").textContent="v"+chrome.runtime.getManifest().version;
  const say=text=>{el("notice").textContent=text;};
  function button(text,action){
    const b=document.createElement("button");b.className="secondary";b.textContent=text;b.disabled=busy;
    b.addEventListener("click",action);return b;
  }
  function row(container,id,detail,actions){
    const item=document.createElement("div");item.className="record";
    const info=document.createElement("div"),code=document.createElement("code"),label=document.createElement("p");
    code.textContent=id;label.textContent=detail;label.className="fine";
    info.append(code,label);const controls=document.createElement("div");controls.className="actions";
    controls.append(...actions);item.append(info,controls);
    if(container)container.append(item);
    return item;
  }
  // Status-only updates must not detach hundreds of unchanged rows.
  // Each response is an immutable local snapshot; preserve the existing
  // action closures until their relevant IDs, recovery mode or policy change.
  function approvalList(name,items,keyOf,sameItem,renderRow,empty,mode){
    const view=approvalViews[name];
    const same=view.mode===mode&&view.items?.length===items.length&&
      (view.items===items||items.every((item,index)=>sameItem(item,view.items[index])));
    if(!same){
      const container=el(name);
      // Reuse unchanged rows even when an adjacent approval changes or
      // the server reorders the list. Remove only obsolete entries.
      const old=view.entries??new Map();
      const next=new Map();
      for(const item of items){
        const key=keyOf(item), prior=old.get(key);
        const entry=view.mode===mode&&prior&&sameItem(item,prior.item)
          ?prior:{item,...renderRow(item)};
        next.set(key,entry);
      }
      if(!items.length){
        container.replaceChildren();
        container.textContent=empty;
      }else{
        if(!old.size)container.replaceChildren();
        for(const [key,entry] of old){
          if(next.get(key)!==entry)container.removeChild(entry.node);
        }
        let index=0;
        for(const entry of next.values()){
          const anchor=container.children[index]??null;
          if(anchor!==entry.node)container.insertBefore(entry.node,anchor);
          if(view.busy!==busy)for(const control of entry.buttons)control.disabled=busy;
          index++;
        }
      }
      view.entries=next;
      view.items=items;
      view.mode=mode;
    }else if(view.busy!==busy){
      for(const entry of view.entries.values())for(const control of entry.buttons)control.disabled=busy;
    }
    view.busy=busy;
  }
  function render(){
    update(el("refresh"),"disabled",busy);
    if(!state)return;
    update(el("permission"),"textContent",state.permitted?"ChatGPT site permission granted.":"No persistent ChatGPT site permission.");
    update(el("global-mode"),"textContent",state.opened?"All opened chats: enabled":"All opened chats: disabled");
    update(el("queue"),"textContent",state.queued+" / "+state.capacity);
    update(el("bytes"),"textContent",(state.bytes/1024).toFixed(1)+" KiB");
    update(el("busy"),"textContent",state.busy?"Busy":"Idle");
    update(el("enable"),"disabled",busy||state.opened);
    update(el("disable-opened"),"disabled",busy||!state.opened);
    update(el("stop"),"disabled",busy||(!state.opened&&!state.remembered.length&&!state.queued));
    update(el("retry"),"disabled",busy||state.busy||!state.queued);
    update(el("refresh"),"disabled",busy);
    update(el("revoke"),"disabled",busy||!state.permitted);
    const preferences = state.preferences ?? defaults;
    update(profile,"value",preferences.profile);
    update(background,"checked",preferences.background);
    update(profile,"disabled",busy);
    update(background,"disabled",busy);
    update(resetPreferences,"disabled",busy || (preferences.profile === defaults.profile && preferences.background === defaults.background));
    update(el("remembered-count"),"textContent",String(state.remembered.length));
    update(el("excluded-count"),"textContent",String(state.excluded.length));
    approvalList("remembered",state.remembered,item=>item.id,(a,b)=>a.id===b.id&&a.durable===b.durable,({id,durable})=>{
      const actions=[button(durable?"Use memory-only retry":"Enable disk recovery",()=>select(durable?"remember-capture":"durable-capture",id)),
        button("Remove approval",()=>select("forget-capture",id))];
      return {node:row(null,id,durable?"Local disk recovery":"Memory-only retry",actions),buttons:actions};
    },"No individually remembered conversations.");
    approvalList("excluded",state.excluded,id=>id,(a,b)=>a===b,id=>{
      const actions=[button(state.opened?"Include in all-opened mode":"Reapprove with disk recovery",()=>select(state.opened?"include-capture":"durable-capture",id))];
      return {node:row(null,id,"Automatic capture blocked",actions),buttons:actions};
    },"No excluded conversations.",state.opened);
  }
  // Only read-only status requests can safely be abandoned and retried.
  // Mutating requests retain their original acknowledgement semantics.
  async function readStatus(type, fields={}){
    let timer;
    try{
      return await Promise.race([chrome.runtime.sendMessage({type,...fields}),
        new Promise((_,reject)=>{timer=setTimeout(()=>reject(Error("Status request timed out.")),8000);})]);
    }finally{clearTimeout(timer);}
  }
  async function perform(type,fields={}){
    if(busy)return;
    busy=true;render();say("Working…");
    const recoveryAction=type==="capture-settings-state"||type==="capture-settings-retry";
    if(recoveryAction)update(recoveryStatus,"textContent",type==="capture-settings-retry"?"Retrying pending delivery…":"Checking local recovery…");
    try{
      const result=type==="capture-settings-state"?await readStatus(type):await chrome.runtime.sendMessage({type,...fields});
      if(!result?.ok)throw Error(result?.error||"Settings unavailable.");
      if(!Number.isSafeInteger(result.queued)||result.queued<0||!Number.isSafeInteger(result.capacity)||result.capacity<result.queued||
        !Number.isSafeInteger(result.bytes)||result.bytes<0||!Array.isArray(result.remembered)||!Array.isArray(result.excluded))
        throw Error("Invalid recovery status response.");
      state=result;
      lastRecoveryCheck=new Date().toLocaleTimeString();
      update(recoveryStatus,"textContent","Checked "+lastRecoveryCheck+". "+(result.busy?"Recovery is in progress.":result.queued?
        (type==="capture-settings-retry"?"Pending batches remain; delivery is not confirmed.":"Pending batches await delivery."):
        "No pending disk batches. Check archive health for committed records."));
      say(result.stopUnacknowledged>0?`Automatic approvals removed. ${result.stopUnacknowledged} collector(s) did not acknowledge; their local status is unknown.`:
        type === "capture-settings-preferences" ? (result.preferencesUnacknowledged>0?`Preferences saved. ${result.preferencesUnacknowledged} collector(s) did not acknowledge; their live settings are unknown.`:"Capture preferences saved.") : "Settings are up to date.");
    }catch(error){
      const message=error.message||"Settings unavailable.";
      say(message);
      update(recoveryStatus,"textContent",(lastRecoveryCheck?"Last checked "+lastRecoveryCheck+"; status stale. ":"Status unavailable. ")+message);
    }
    finally{busy=false;render();}
  }
  async function select(action,conversation){
    if(busy)return;
    if(action==="opened-capture"&&!confirm("Allow local capture of supported text from currently loaded and subsequently opened ChatGPT conversations in this browser profile, including other accounts?"))return;
    if(action==="stop-all-capture"&&!confirm("Stop all automatic capture and discard its pending batches? Committed history is retained."))return;
    if(action==="disable-opened"&&!confirm("Disable all-opened capture? Keep individually remembered approvals and discard pending batches no longer authorized."))return;
    if(action==="forget-capture"&&!confirm("Remove approval and discard pending batches for this conversation?"))return;
    if(action==="remember-capture"&&state?.opened){say("Disable all-opened mode before changing to memory-only retry.");return;}
    if(action==="remember-capture"&&!confirm("Switch to memory-only retry? This discards pending disk batches for this conversation."))return;
    try{
      if(["opened-capture","remember-capture","durable-capture"].includes(action)&&!await chrome.permissions.request(origin)){say("Permission was not granted.");return;}
      await perform("capture-settings-mode",{action,...(conversation?{conversation}:{})});
    }catch{say("Could not request permission.");}
  }
  function renderArchive() {
    directory.textContent = folder?.directory ?? "";
    directory.hidden = !folder;
    reveal.hidden = !folder?.revealSupported;
    reveal.disabled = archiveBusy || !folder?.exists || !folder?.revealSupported;
    refreshFolder.disabled = archiveBusy;
  }
  async function loadArchive() {
    if (archiveBusy) return;
    archiveBusy = true;
    renderArchive();
    archiveStatus.textContent = "Looking up the configured archive folder…";
    try {
      const result = await readStatus("capture-settings-archive");
      if (result?.ok !== true || typeof result.directory !== "string" || !result.directory
          || typeof result.exists !== "boolean" || typeof result.revealSupported !== "boolean") {
        throw new Error(result?.error || "Could not find the configured archive folder.");
      }
      folder = result;
      archiveStatus.textContent = result.exists
        ? (result.revealSupported ? "" : "Open this path in your file manager.")
        : "The configured folder has not been created yet.";
    } catch (error) {
      folder = undefined;
      archiveStatus.textContent = error.message || "Could not find the configured archive folder.";
    } finally {
      archiveBusy = false;
      renderArchive();
    }
  }
  async function revealArchive() {
    if (reveal.disabled) return;
    archiveBusy = true;
    renderArchive();
    archiveStatus.textContent = "Opening the archive folder…";
    try {
      const result = await chrome.runtime.sendMessage({type: "capture-settings-reveal"});
      if (result?.ok !== true) throw new Error(result?.error || "Could not open the archive folder.");
      archiveStatus.textContent = "Archive folder opened.";
    } catch (error) {
      archiveStatus.textContent = error.message || "Could not open the archive folder.";
    } finally {
      archiveBusy = false;
      renderArchive();
    }
  }
  reveal.textContent = "Show archive folder";
  void chrome.runtime.getPlatformInfo?.().then(({os}) => {
    if (os === "mac") reveal.textContent = "Reveal in Finder";
  }).catch(() => {});
  reveal.addEventListener("click", revealArchive);
  refreshFolder.addEventListener("click", loadArchive);
  const savePreferences = (preferences) => perform("capture-settings-preferences", {preferences});
  async function inspectLoaded(mode="inspect",cursor=null){
    if(loadedRefresh.disabled)return;
    if(mode==="recheck"&&!confirm("Request a fresh sweep of already-active approved chats? Previously saved revisions may be replayed and deduplicated locally."))return;
    if(mode==="resume"&&!confirm("Resume inactive already-approved collectors on this page? Manually paused and retired chats are not restarted."))return;
    loadedRefresh.disabled=loadedRecheck.disabled=loadedResume.disabled=loadedNext.disabled=true;
    loadedNextCursor=null;
    loadedStatus.textContent="Inspecting loaded tabs…";
    loadedRows.replaceChildren();
    try{
      const type=mode==="recheck"?"capture-settings-recheck-loaded":mode==="resume"?"capture-settings-resume-loaded":"capture-settings-loaded";
      const fields=cursor===null?{}:{afterTabId:cursor};
      const result=mode==="inspect"?await readStatus(type,fields):await chrome.runtime.sendMessage({type,...fields});
      if(result?.ok!==true||!Array.isArray(result.rows))throw Error(result?.error||"Inspection unavailable.");
      if(!result.permitted){loadedCursor=null;loadedStatus.textContent="Persistent site permission is required. No permission was requested.";return;}
      loadedCursor=cursor;
      if(Number.isSafeInteger(result.nextAfterTabId)&&result.nextAfterTabId>=0&&(cursor===null||result.nextAfterTabId>cursor))loadedNextCursor=result.nextAfterTabId;
      loadedStatus.textContent=result.rows.length+" tabs inspected"+(result.remaining?"; "+result.remaining+" beyond this page.":".")+" Host history completeness unknown.";
      if(mode==="recheck")loadedStatus.textContent+=" Recheck accepted by "+result.requested+" of "+result.attempted+" attempted collectors (maximum eight). Archive delivery not verified."+(result.rows.some(item=>item.recheckTimedOut)?" Some collectors did not acknowledge within one second; their outcome is unknown.":"");
      if(mode==="resume")loadedStatus.textContent+=" Active after resume: "+result.requested+" of "+result.attempted+" attempted collectors (maximum eight). Archive delivery not verified.";
      for(const item of result.rows){
        const counts=Number.isSafeInteger(item.completedSweeps)?
          " · "+item.completedSweeps+" sweeps, "+(item.limitedSweeps??0)+" limited"+(item.unconfirmed?", "+item.unconfirmed+" unconfirmed":"")+" · "+(item.committed??0)+" committed / "+(item.buffered??0)+" buffered acknowledgements"+(item.coverageUnacknowledged===true?" · coverage ledger not acknowledged; recheck chat":""):"";
        row(loadedRows,item.conversation,(item.paused?"paused":item.state)+" · "+(item.approved?"automatic approval":"no automatic approval")+counts+(item.deliveryUnacknowledged===true?" · archive delivery not acknowledged; recheck chat":"")+(item.largeUnavailable===true?" · large-message support not verified; update helper and bridge":"")+(item.extendedUnavailable===true?" · messages above 1 MiB require updated helper and bridge":""),[]);
      }
    }catch(error){loadedStatus.textContent=error.message||"Could not inspect loaded tabs.";}
    finally{loadedRefresh.disabled=loadedRecheck.disabled=loadedResume.disabled=false;loadedNext.disabled=loadedNextCursor===null;}
  }
  loadedRefresh.addEventListener("click",()=>inspectLoaded());
  loadedRecheck.addEventListener("click",()=>inspectLoaded("recheck",loadedCursor));
  loadedResume.addEventListener("click",()=>inspectLoaded("resume",loadedCursor));
  loadedNext.addEventListener("click",()=>{if(loadedNextCursor!==null)return inspectLoaded("inspect",loadedNextCursor);});
  const coverageRefresh=el("coverage-refresh"),coverageNext=el("coverage-next"),coverageClear=el("coverage-clear");
  const coverageRecheck=el("coverage-recheck");
  const coverageStatus=el("coverage-status"),coverageRows=el("coverage-rows");
  let coverageOffset=null,gapCursor=null;
  async function inspectCoverage(offset=0,clear=false){
    if(coverageRefresh.disabled)return;
    if(clear&&!confirm("Clear historical coverage metadata only? Committed transcripts are retained. Active collectors may report again on a fresh recheck or visit."))return;
    coverageRefresh.disabled=coverageNext.disabled=coverageClear.disabled=true;
    coverageOffset=null;
    coverageRows.replaceChildren();
    coverageStatus.textContent="Inspecting local observation metadata…";
    try{
      if(clear){const reset=await chrome.runtime.sendMessage({type:"capture-settings-clear-coverage"});if(reset?.ok!==true)throw Error(reset?.error||"Reset failed.");gapCursor=null;coverageRecheck.textContent="Recheck loaded gaps";}
      const result=await readStatus("capture-settings-coverage",{offset});
      if(result?.ok!==true||!Array.isArray(result.rows))throw Error(result?.error||"Coverage unavailable.");
      coverageStatus.textContent=`${result.observed} / ${result.capacity} observed conversations; ${result.gaps} with known gaps. ${result.atCapacity?"Ledger at capacity; new conversations may not be recorded. ":""}Host completeness unknown.${result.archiveAvailable===false?" Archive reconciliation unavailable; observation metadata retained.":""}`;
      if(Number.isSafeInteger(result.nextOffset)&&result.nextOffset>offset)coverageOffset=result.nextOffset;
      for(const item of result.rows){
        const saved=Number.isSafeInteger(item.savedMessages)&&item.savedMessages>=0?` · ${item.savedMessages} committed message IDs${item.savedMessages===0?"; no committed IDs found":""}${item.retired===true?" · retired":""}`:"";
        row(coverageRows,item.conversation,(item.gap?"Historical gap observed; revisit to investigate":"Rendered sweep observed; completeness unknown")+saved,[]);
      }
    }catch(error){coverageStatus.textContent=error.message||"Coverage unavailable.";}
    finally{coverageRefresh.disabled=coverageClear.disabled=false;coverageNext.disabled=coverageOffset===null;}
  }
  coverageRefresh.addEventListener("click",()=>inspectCoverage());
  coverageNext.addEventListener("click",()=>{if(coverageOffset!==null)return inspectCoverage(coverageOffset);});
  coverageClear.addEventListener("click",()=>inspectCoverage(0,true));
  coverageRecheck.addEventListener("click",async()=>{
    if(coverageRefresh.disabled||coverageRecheck.disabled||!confirm("Recheck already-active approved chats with recorded gaps? This will not open other conversations or clear historical flags."))return;
    coverageRecheck.disabled=coverageRefresh.disabled=coverageNext.disabled=coverageClear.disabled=true;
    try{
      const result=await chrome.runtime.sendMessage({type:"capture-settings-recheck-gaps",...(gapCursor===null?{}:{afterTabId:gapCursor})});
      if(result?.ok!==true)throw Error(result?.error||"Gap recheck unavailable.");
      gapCursor=Number.isSafeInteger(result.nextAfterTabId)&&result.nextAfterTabId>(gapCursor??-1)?result.nextAfterTabId:null;
      coverageRecheck.textContent=gapCursor===null?"Recheck loaded gaps":"Recheck next loaded gaps";
      coverageStatus.textContent=result.permitted?`Gap recheck accepted by ${result.requested??0} of ${result.attempted??0} attempted collectors (maximum eight). Delivery and completeness not verified.${Array.isArray(result.rows)&&result.rows.some(item=>item.recheckTimedOut)?" Some collectors did not acknowledge within one second; outcome unknown.":""}${gapCursor!==null?" More loaded gap tabs on the next page.":""}`:"Persistent site permission is required; no permission requested.";
    }catch(error){coverageStatus.textContent=error.message||"Gap recheck unavailable.";}
    finally{coverageRecheck.disabled=coverageRefresh.disabled=coverageClear.disabled=false;coverageNext.disabled=coverageOffset===null;}
  });
  healthRefresh.addEventListener("click",async()=>{
    if(healthRefresh.disabled)return;
    healthRefresh.disabled=true;
    const status=el("health-status");
    for(const key of ["health-records","health-chats","health-policy","health-ids","health-multiple","health-unrecognized"])el(key).textContent="—";
    const capacity=el("health-capacity"),utilization=el("health-utilization");
    capacity.textContent="Database capacity not inspected.";
    utilization.hidden=true;
    status.textContent="Inspecting committed archive metadata…";
    try{
      const result=await readStatus("capture-settings-health");
      if(result?.ok!==true)throw Error(result?.error||"Archive health unavailable.");
      const transcriptsAllowed=result.recall_allowed===true;
      const capacityAllowed=result.archive_recall_allowed===true||
        (result.archive_recall_allowed==null&&transcriptsAllowed);
      const transcriptMetric=key=>String(transcriptsAllowed?(result[key]??"—"):"—");
      el("health-records").textContent=transcriptMetric("browser_records");
      el("health-chats").textContent=transcriptMetric("browser_conversations");
      el("health-policy").textContent=result.recall_allowed===true?"Allowed":result.recall_allowed===false?"Disabled":"Unknown";
      el("health-ids").textContent=transcriptMetric("browser_message_ids");
      el("health-multiple").textContent=transcriptMetric("browser_edited_ids");
      el("health-unrecognized").textContent=transcriptMetric("browser_unrecognized_records");
      const mib=bytes=>(bytes/(1024*1024)).toFixed(2)+" MiB";
      if(Number.isSafeInteger(result.archive_quota_bytes)){
        capacity.textContent="Configured quota: "+mib(result.archive_quota_bytes);
        if(capacityAllowed&&Number.isSafeInteger(result.database_bytes)){
          capacity.textContent+=" · Main database: "+mib(result.database_bytes);
          if(Number.isSafeInteger(result.reusable_page_bytes))capacity.textContent+=" · Reusable pages: "+mib(result.reusable_page_bytes);
          if(result.over_quota)capacity.textContent+=" · Over quota";
          if(result.archive_quota_bytes>0){
            utilization.max=result.archive_quota_bytes;
            utilization.value=Math.min(result.database_bytes,result.archive_quota_bytes);
            utilization.hidden=false;
          }
        }
        capacity.textContent+=". Excludes other databases and journals; not remaining text capacity.";
      }
      if(typeof result.archive_recall_allowed==="boolean"){
        capacity.textContent+=" Archive access: "+(result.archive_recall_allowed?"Allowed":"Disabled")+".";
      }
      status.textContent=result.recall_allowed===true?
        "Committed records can include edits. Host history completeness is unknown. Main bridge policy is separate.":
        result.recall_allowed===false?"The capture-helper configuration does not allow transcript access. Counts were not inspected.":
        "Transcript policy unavailable. Inspect the configured helper before relying on capture.";
    }catch(error){status.textContent=error.message||"Archive health unavailable.";}
    finally{healthRefresh.disabled=false;}
  });
  const updatePreferences = () => savePreferences({profile:profile.value,background:background.checked});
  profile.addEventListener("change", updatePreferences);
  background.addEventListener("change", updatePreferences);
  resetPreferences.addEventListener("click", () => savePreferences(defaults));
  el("enable").addEventListener("click",()=>select("opened-capture"));
  el("disable-opened").addEventListener("click",()=>select("disable-opened"));
  el("stop").addEventListener("click",()=>select("stop-all-capture"));
  el("retry").addEventListener("click",()=>perform("capture-settings-retry"));
  el("refresh").addEventListener("click",()=>perform("capture-settings-state"));
  el("revoke").addEventListener("click",async()=>{
    if(busy||!confirm("Revoke persistent site permission? Automatic approvals and pending batches will be removed; committed history remains."))return;
    try {await chrome.permissions.remove(origin);await perform("capture-settings-state");}
    catch{say("Could not revoke permission.");}
  });
  void perform("capture-settings-state");
  void loadArchive();
})();

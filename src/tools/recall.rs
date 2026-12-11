use async_trait::async_trait;
use serde_json::{Value, json};

use crate::exec_sessions::SessionState;
use crate::memory::{load_memory, memory_enabled, render_recall_memory, render_plan_within_json_budget};
use crate::tool::Tool;
use crate::types::{AppConfig, ToolResult};

pub const NOTHING_REMEMBERED: &str =
    "Nothing remembered for this project yet. This is a fresh start, not a lost history.";

pub struct Recall;

// Preserve Rust Unicode lowercase semantics for non-ASCII input. Avoid
// allocating lowercase copies of every note in the common ASCII case.
fn contains_folded(text:&str,query:&str)->bool{
    if query.is_empty(){return true;}
    if !query.is_ascii()||!text.is_ascii(){return text.to_lowercase().contains(query);}
    let needle=query.as_bytes();
    let mut hay=text.as_bytes();
    let first=needle[0];
    if needle.len()>64{return text.to_ascii_lowercase().contains(query);}
    while hay.len()>=needle.len(){
        let Some(pos)=memchr::memchr2(first,first.to_ascii_uppercase(),&hay[..=hay.len()-needle.len()]) else{return false;};
        if hay[pos..pos+needle.len()].eq_ignore_ascii_case(needle){return true;}
        hay=&hay[pos+1..];
    }
    false
}

fn cached_working_memory(config: &AppConfig, cache: &std::sync::Mutex<crate::memory::WorkingReadCache>) -> std::sync::Arc<crate::memory::Memory> {
    match cache.lock() {
        Ok(mut cache) => cache.load(config),
        Err(_) => std::sync::Arc::new(load_memory(config)),
    }
}

fn working_value(config: &AppConfig, args: &Value, cache: &std::sync::Mutex<crate::memory::WorkingReadCache>) -> Result<(String, bool), String> {
    if args.as_object().is_none_or(|object| {
        object.keys().any(|key| !matches!(
            key.as_str(), "scope" | "key" | "plan_only" | "handoff_only" | "value_offset" | "value_sha256" | "output_tokens"
        ))
    }) {
        return Err("Working value paging requires key, plan_only=true or handoff_only=true without search or list filters".into());
    }
    if let Some(handoff_only) = args.get("handoff_only") {
        if handoff_only != true || args.get("key").is_some() || args.get("plan_only").is_some() {
            return Err("Use handoff_only=true without key or plan_only".into());
        }
        let memory = cached_working_memory(config, cache);
        let handoff = memory.handoff.as_ref().ok_or("No saved continuation checkpoint for this project")?;
        // Hash the entire recovery envelope, including the CAS revision and
        // linked keys, so changes to metadata cannot splice different versions.
        let value = json!({"value":handoff.value,"updated_at":handoff.updated_at,
            "archive_keys":handoff.archive_keys,"handoff_revision":crate::memory::handoff_revision(Some(handoff))}).to_string();
        return crate::memory_archive::value_chunk_in(config, "handoff", &value, "", args, None);
    }
    let memory = cached_working_memory(config, cache);
    if let Some(plan_only) = args.get("plan_only") {
        if plan_only != true || args.get("key").is_some() {
            return Err("Use plan_only=true without key".into());
        }
        let plan = memory.plan.as_ref().ok_or("No saved plan for this project")?;
        let value = serde_json::to_string(plan).map_err(|error| error.to_string())?;
        return crate::memory_archive::value_chunk_in(config, "plan", &value, "", args, None);
    }
    let key = args["key"].as_str().ok_or("Working value paging requires an exact key")?;
    let note = memory.notes.get(key).ok_or("Working note not found")?;
    let timestamp = if note.updated_at.len() <= 128 { &note.updated_at } else { "" };
    crate::memory_archive::value_chunk_in(config, key, &note.value, timestamp, args, None)
}

#[async_trait]
impl Tool for Recall {
    fn name(&self) -> &'static str {
        "recall"
    }

    fn description(&self) -> String {
        "Recover durable project context. Use scope=context with terms or a concise goal; include_working=true searches working notes, include_history=true finds older revisions, and include_transcripts=true searches operator-enabled conversation evidence. Use scope=hybrid with a short goal for exact and optional local meaning search over captured text. Quote exact identifiers. Scope=working accepts key, plan_only=true or handoff_only=true for lossless paging. Scope=transcript accepts exact conversation and message_id, or after_message_id to browse later captured messages in that conversation. Use queries for up to 16 supported searches sharing one snapshot. Use scope=checkpoints for historical revisions and frozen evidence, or scope=status for capacity. Verify stored evidence against current files and user intent.".into()
    }

    fn input_schema(&self) -> Value {
        let mut batch_schema=json!({"type":"array","minItems":1,"maxItems":16,"items":{"type":"object","properties":{"query":{"type":"string"},"key":{"type":"string"},"keys":{"type":"array","minItems":1,"maxItems":64,"items":{"type":"string"}},"terms":{"type":"array","minItems":1,"maxItems":8,"items":{"type":"string"}},"goal":{"type":"string"},"include_history":{"type":"boolean"},"include_transcripts":{"type":"boolean"},"offset":{"type":"integer","minimum":0},"after_key":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":64},"keys_only":{"type":"boolean"},"task":{"type":"string"},"checkpoint_id":{"type":"integer","minimum":1,"maximum":9007199254740991u64},"summary_only":{"type":"boolean"},"evidence_key":{"type":"string"},"value_offset":{"type":"integer","minimum":0},"value_sha256":{"type":"string"}},"additionalProperties":false},"description":"Archive, context, transcript or checkpoints scope: 1..16 queries in one read snapshot. Archive accepts page filters or exact key with value_offset and continuation hash. Context accepts goal or terms with optional include_history, include_transcripts, limit and keys_only. Checkpoints accepts exact summary/frozen evidence chunks or ranked terms with limit and paired before_score/before_id. Transcript accepts independent searches, exact conversation/message_id chunks or capture_status=true with conversation. Pages follow input order and share the output budget."});
        let properties=batch_schema["items"]["properties"].as_object_mut().expect("static batch properties");
        properties.insert("manifest".into(),json!({"type":"boolean","description":"Archive queries only: true requests a hash-only manifest page; optional exact keys, after_key and limit."}));
        properties.insert("known_values".into(),json!({"type":"object","minProperties":1,"maxProperties":64,"additionalProperties":{"type":"string"},"description":"Archive manifest=true only: exact normalized keys mapped to observed SHA-256 or none; returns only differences, all-or-error. No other page filters."}));
        properties.insert("before_score".into(),json!({"type":"integer","minimum":1,"maximum":40}));
        properties.insert("before_id".into(),json!({"type":"integer","minimum":1,"maximum":9007199254740991u64}));
        properties.insert("after_message_id".into(), json!({"type":"string"}));
        for key in ["include_working","current_only","concept_fallback","coverage_ranked","stem_fallback","transcript_current_only","transcript_concept_fallback","transcript_coverage_ranked","transcript_stem_fallback"]{
            properties.insert(key.into(),json!({"type":"boolean"}));
        }
        properties.extend(json!({"conversation":{"type":"string"},"message_id":{"type":"string"},"before_message":{"type":"integer","minimum":1,"maximum":9007199254740991u64},"capture_status":{"type":"boolean"},"ranked":{"type":"boolean"},"transcript_ranked":{"type":"boolean"},"source_order":{"type":"boolean"},"after_sequence":{"type":"integer","minimum":1,"maximum":9007199254740991u64},"after_ordinal":{"type":"integer","minimum":0,"maximum":63}}).as_object().unwrap().clone());
        let mut schema=json!({
            "type": "object",
            "properties": {
                "query":{"type":"string","description":"Filter note keys and values by a case-insensitive substring"},
                "offset":{"type":"integer","minimum":0,"description":"Offset in filtered notes sorted by key"},
                "limit":{"type":"integer","minimum":1,"maximum":256,"description":"Maximum notes in a page"},
                "keys_only":{"type":"boolean","description":"Return note keys and byte lengths, not values"},
                "include_plan":{"type":"boolean","description":"Include the saved plan (default true, working scope only)"},
                "scope":{"type":"string","enum":["working","archive","checkpoints","context","status","transcript","semantic","hybrid"],"description":"Default working; archive searches durable notes; checkpoints lists or searches history; context ranks task heads and notes; transcript searches opted-in conversation text; semantic uses an optional on-device Apple index; hybrid chooses exact lexical results first and tries that same local index when lexical evidence is weak."},
                "conversation":{"type":"string","description":"Transcript, semantic or hybrid scope: exact imported conversation identifier."},
                "capture_status":{"type":"boolean","description":"Transcript scope only: true with exact conversation returns committed capture sequence and observed hook coverage, not message bodies. Cannot prove completeness of host history."},
                "ranked":{"type":"boolean","description":"Transcript scope: BM25 top-k literal relevance for goal or terms, no before_message. Returns more_matches, not a cursor; default false keeps capture-order paging."},
                "current_only":{"type":"boolean","description":"Ranked transcript scope: omit explicitly superseded messages. Exact/original lookup is unchanged."},
                "concept_fallback":{"type":"boolean","description":"Ranked transcript scope: if no literal match exists, try bounded offline terminology aliases. Returned matches are labeled."},
                "source_order":{"type":"boolean","description":"Transcript scope: true with conversation lists verified sequenced-frame membership in sender order. Returns metadata and paired next_after_sequence/next_after_ordinal cursors. Not inferred host chronology."},
                "after_sequence":{"type":"integer","minimum":1,"maximum":9007199254740991u64,"description":"Source-order continuation sequence, paired with after_ordinal."},
                "after_ordinal":{"type":"integer","minimum":0,"maximum":63,"description":"Source-order continuation ordinal, paired with after_sequence."},
                "transcript_ranked":{"type":"boolean","description":"Context scope with include_transcripts=true: rank transcript matches by lexical BM25 instead of capture order. Default false."},
                "transcript_current_only":{"type":"boolean","description":"Context scope with transcript_ranked=true: omit operator-marked obsolete transcript messages."},
                "transcript_concept_fallback":{"type":"boolean","description":"Context scope with transcript_ranked=true: permit offline aliases after a literal miss."},
                "message_id":{"type":"string","description":"Transcript scope only: exact imported message identifier, with conversation. Returns lossless chunks."},
                "before_message":{"type":"integer","minimum":1,"maximum":9007199254740991u64,"description":"Transcript scope only: exclusive record cursor, from next_before_message."},
                "key":{"type":"string","description":"Exact case-sensitive working or archive note key. Working returns lossless value chunks. Do not combine with query or keys."},
                "keys":{"type":"array","minItems":1,"maxItems":64,"items":{"type":"string"},"description":"Batch exact archive keys in one read snapshot. Missing keys are omitted, duplicates collapse, results are sorted and paged. Do not combine with key or query."},
                "after_key":{"type":"string","description":"Archive-only indexed cursor. Use empty string for the first page, then next_after_key until null. Do not combine with query, key or offset; keys is allowed only with manifest=true."},
                "terms":{"type":"array","minItems":1,"maxItems":8,"items":{"type":"string"},"description":"Ranked lexical search in archive, checkpoints or context scope; 1..8 literal phrases, each >=3 Unicode characters and <=128 UTF-8 bytes. Checkpoints returns historical match metadata; context returns current heads and archive notes. Cannot combine with query, key, keys or after_key."},
                "goal":{"type":"string","description":"Context, transcript, semantic or hybrid scope: concise goal, up to 4096 UTF-8 bytes. Quote exact identifiers; cannot combine with terms."},
                "include_history":{"type":"boolean","description":"Context scope only: also return up to eight historical revision metadata matches under the shared output budget."},
                "include_transcripts":{"type":"boolean","description":"Context scope only: explicitly include up to eight imported transcript matches under the shared output budget; requires operator opt-in. Default false."},
                "task":{"type":"string","description":"Exact named task in checkpoints scope; default latest revision."},
                "before_id":{"type":"integer","minimum":1,"maximum":9007199254740991u64,"description":"Checkpoint history or task-head cursor; pass next_before_id until null. For ranked historical search use both fields of next_cursor."},
                "before_score":{"type":"integer","minimum":1,"maximum":40,"description":"Ranked historical search cursor, paired with before_id from next_cursor."},
                "checkpoint_id":{"type":"integer","minimum":1,"maximum":9007199254740991u64,"description":"Exact historical revision ID; requires task, without before_id."},
                "include_evidence":{"type":"boolean","description":"Checkpoints scope only: with task and limit=1, include linked evidence in the same read snapshot, within the output budget."},
                "queries":batch_schema,
                "evidence_key":{"type":"string","description":"Exact frozen evidence key with scope=checkpoints, task and checkpoint_id; read its value in lossless chunks."},
                "value_offset":{"type":"integer","minimum":0,"description":"UTF-8 byte offset for lossless paging of exact values such as a note key, plan_only, handoff_only, or frozen evidence. Start at 0 and follow next_value_offset."},
                "value_sha256":{"type":"string","description":"Required for nonzero value_offset; pass the value_sha256 from the first chunk to reject changed values."},
                "summary_only":{"type":"boolean","description":"Checkpoints scope: with exact task and checkpoint_id, return the summary in lossless value chunks."}
            },
            "additionalProperties": false
        });
        let properties=schema["properties"].as_object_mut().expect("static properties");
        properties.insert("manifest".into(),json!({"type":"boolean","description":"Archive only: true returns a metadata-only cursor page including value SHA-256. Optional keys selects 1..64 exact note keys; repeat the same keys with next_after_key for subsequent pages."}));
        properties.insert("known_values".into(),json!({"type":"object","minProperties":1,"maxProperties":64,"additionalProperties":{"type":"string"},"description":"Archive manifest=true only: map 1..64 exact normalized keys to a lowercase SHA-256 or none. Returns compared/unchanged counts and only differing local hashes (none for absent). All-or-error; no other page filters."}));
        properties.insert("after_message_id".into(), json!({"type":"string","description":"Transcript scope with exact conversation. Browse exclusively after this exact message ID in ascending archive capture order. Follow next_after_message_id until null. External chronology and reply relationships are unverified."}));
        properties.insert("include_working".into(), json!({"type":"boolean","description":"Context scope only: include matching working notes under the shared output budget. Default false."}));
        properties.insert("plan_only".into(), json!({"type":"boolean","description":"Working scope: true returns the saved plan as lossless UTF-8 chunks of JSON. Use without key or list filters."}));
        properties.insert("handoff_only".into(), json!({"type":"boolean","description":"Working scope: true returns the full continuation checkpoint as lossless UTF-8 chunks of JSON, including value, updated_at, archive_keys and handoff_revision. Use without key, plan_only or list filters."}));
        properties.insert("coverage_ranked".into(),json!({"type":"boolean","description":"Ranked transcript scope: bounded term-coverage ranking with exact anchor filtering and high-confidence cross-chat diversity."}));
        properties.insert("transcript_coverage_ranked".into(),json!({"type":"boolean","description":"Context scope with transcript_ranked=true: use bounded term coverage and exact anchors for transcript matches."}));
        properties.insert("stem_fallback".into(),json!({"type":"boolean","description":"Ranked transcript scope: use an enabled current offline English word-form index after an exact co-occurrence miss."}));
        properties.insert("transcript_stem_fallback".into(),json!({"type":"boolean","description":"Context scope with transcript_ranked=true: allow offline word-form fallback when the index is ready."}));
        properties.insert("minimum_similarity".into(),json!({"type":"number","minimum":0,"maximum":1,"description":"Semantic and hybrid scopes: minimum cosine similarity, default 0.45. It is not a probability."}));
        schema
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "content": { "type": "string", "description": "The stored plan and notes, or a line saying there are none." }
            }
        }))
    }

    async fn call(&self, args: Value, config: &AppConfig, session: &SessionState) -> ToolResult {
        if args.get("manifest").is_some()||args.get("known_values").is_some(){
            if args["scope"]!="archive"{return ToolResult::error("manifest requires scope=archive");}
            let config=config.clone();
            return match tokio::task::spawn_blocking(move || crate::memory_archive::manifest(&config,&args)).await{
                Ok(Ok((text,more)))=>ToolResult::text(text).with_truncation(more),
                Ok(Err(e))=>ToolResult::error(e),
                Err(e)=>ToolResult::error(e.to_string()),
            };
        }
        if args.get("handoff_only").is_some() && args.get("scope").is_some_and(|scope| scope != "working") {
            return ToolResult::error("handoff_only requires scope=working");
        }
        if args.get("plan_only").is_some() && args.get("scope").is_some_and(|scope| scope != "working") {
            return ToolResult::error("plan_only requires scope=working");
        }
        if args["scope"]=="status"{
            let config=config.clone();
            return match tokio::task::spawn_blocking(move || crate::memory_archive::status(&config,&args)).await{
                Ok(Ok((text,more)))=>ToolResult::text(text).with_truncation(more),
                Ok(Err(e))=>ToolResult::error(e),
                Err(e)=>ToolResult::error(e.to_string()),
            };
        }
        if args["scope"]=="context"{
            let config=config.clone();
            return match tokio::task::spawn_blocking(move || crate::memory_archive::recall_context(&config,&args)).await{
                Ok(Ok((text,more)))=>ToolResult::text(text).with_truncation(more),
                Ok(Err(e))=>ToolResult::error(e),
                Err(e)=>ToolResult::error(e.to_string()),
            };
        }
        if args["scope"]=="transcript"{
            let config=config.clone();
            return match tokio::task::spawn_blocking(move || crate::context_transcripts::recall(&config,&args)).await{
                Ok(Ok((text,more)))=>ToolResult::text(text).with_truncation(more),
                Ok(Err(e))=>ToolResult::error(e),
                Err(e)=>ToolResult::error(e.to_string()),
            };
        }
        if args["scope"]=="semantic"||args["scope"]=="hybrid"{
            let config=config.clone();
            return match tokio::task::spawn_blocking(move||if args["scope"]=="hybrid"{
                crate::context_transcripts::hybrid::recall(&config,&args)
            }else{crate::context_transcripts::semantic::recall(&config,&args)}).await{
                Ok(Ok((text,more)))=>ToolResult::text(text).with_truncation(more),
                Ok(Err(e))=>ToolResult::error(e),
                Err(e)=>ToolResult::error(e.to_string()),
            };
        }
        if ["conversation","message_id","before_message","after_message_id","capture_status","ranked","coverage_ranked","current_only","concept_fallback","stem_fallback","source_order","after_sequence","after_ordinal","minimum_similarity"].iter().any(|k|args.get(k).is_some()){
            return ToolResult::error("Transcript identifiers require scope=transcript");
        }
        if ["goal","include_working","include_history","include_transcripts","transcript_ranked","transcript_coverage_ranked","transcript_current_only","transcript_concept_fallback","transcript_stem_fallback"].iter().any(|k|args.get(k).is_some()){
            return ToolResult::error("Context search options require scope=context");
        }
        if args["scope"]=="checkpoints"{
            let config=config.clone();
            return match tokio::task::spawn_blocking(move || crate::context_checkpoints::recall(&config,&args)).await{
                Ok(Ok((text,more)))=>ToolResult::text(text).with_truncation(more),
                Ok(Err(e))=>ToolResult::error(e),
                Err(e)=>ToolResult::error(e.to_string()),
            };
        }
        if ["task","before_id","before_score","checkpoint_id","include_evidence","evidence_key","summary_only"].iter().any(|k|args.get(k).is_some()){
            return ToolResult::error("task, before_id, checkpoint_id and include_evidence require scope=checkpoints");
        }
        if !memory_enabled(config) {
            return ToolResult::text(
                "Persistent memory is disabled on this server (memory.enabled is false). Nothing is stored between conversations.",
            );
        }

        let archive=match args.get("scope"){
            None=>false,
            Some(v) if v=="working"=>false,
            Some(v) if v=="archive"=>true,
            _=>return ToolResult::error("scope must be working or archive"),
        };
        if archive{
            let config=config.clone();
            return match tokio::task::spawn_blocking(move || if args.get("queries").is_some(){crate::memory_archive::recall_batch(&config,&args)}else if args.get("value_offset").is_some()||args.get("value_sha256").is_some(){crate::memory_archive::recall_value(&config,&args)}else{crate::memory_archive::recall(&config,&args)}).await{
                Ok(Ok((text,more)))=>ToolResult::text(text).with_truncation(more),
                Ok(Err(e))=>ToolResult::error(e),
                Err(e)=>ToolResult::error(e.to_string()),
            };
        }
        if ["key", "plan_only", "handoff_only", "value_offset", "value_sha256"].iter().any(|key| args.get(key).is_some()) {
            let config = config.clone();
            let cache = session.working_read_cache.clone();
            return match tokio::task::spawn_blocking(move || working_value(&config, &args, &cache)).await {
                Ok(Ok((text, more))) => ToolResult::text(text).with_truncation(more),
                Ok(Err(error)) => ToolResult::error(error),
                Err(error) => ToolResult::error(error.to_string()),
            };
        }
        if ["keys","after_key","terms","queries"].iter().any(|k|args.get(k).is_some()){return ToolResult::error("Batch exact keys, cursor browsing, ranked terms and batch queries require scope=archive");}
        let ceiling=crate::memory_archive::page_budget(config);
        let config = config.clone();
        let paging=["query","offset","limit","keys_only","include_plan"].iter().any(|key|args.get(key).is_some());
        if paging{
            // A filtered/key-only request must not disclose the separate
            // continuation summary. Ordinary recall restores it.
            let query=args.get("query").and_then(Value::as_str).unwrap_or("").to_lowercase();
            let offset=args.get("offset").and_then(Value::as_u64).unwrap_or(0);
            let limit=args.get("limit").and_then(Value::as_u64).unwrap_or(32);
            if !(1..=256).contains(&limit){return ToolResult::error("limit must be 1..256")}
            let keys_only=args.get("keys_only").and_then(Value::as_bool)==Some(true);
            let start_requested=usize::try_from(offset).unwrap_or(usize::MAX);
            let include_plan=args.get("include_plan").and_then(Value::as_bool)!=Some(false);
            let cache = session.working_read_cache.clone();
            let memory = match tokio::task::spawn_blocking(move || {
                cached_working_memory(&config, &cache)
            }).await {
                Ok(m) => m,
                Err(e) => return ToolResult::error(e.to_string()),
            };
            return match render_working_page(&memory,&query,start_requested,limit as usize,keys_only,include_plan,ceiling){
                Ok((text,more))=>ToolResult::text(text).with_truncation(more),
                Err(error)=>ToolResult::error(error),
            };
        }
        let cache = session.working_read_cache.clone();
        let memory = match tokio::task::spawn_blocking(move || cached_working_memory(&config, &cache)).await {
            Ok(m) => m,
            Err(e) => return ToolResult::error(e.to_string()),
        };
        match render_recall_memory(&memory, ceiling) {
            Ok((text, more)) => ToolResult::text(if text.is_empty() { NOTHING_REMEMBERED.into() } else { text }).with_truncation(more),
            Err(error) => ToolResult::error(error),
        }
    }
}

/// Reserve the mirrored JSON string budget before emitting complete rows.
/// Never advance past an unrepresented match; oversized values get an exact
/// key locator instead of a silently clipped body. Offset paging is a live
/// snapshot per call, not a versioned multi-call snapshot.
fn render_working_page(memory:&crate::memory::Memory,query:&str,offset:usize,limit:usize,keys_only:bool,include_plan:bool,ceiling:u64)->Result<(String,bool),String>{
    use crate::output_accounting::json_payload_bytes as cost;
    const PLAN_LOCATOR:&str="[Plan omitted; recover with scope=working and plan_only=true.]";
    let notes=&memory.notes;
    let n=notes.len();
    let reserve=cost(&format!("\n\n(notes {n}..{n} of {n}; next_offset={})",n.max(1000)));
    let budget=ceiling.checked_sub(reserve).ok_or("Output budget too small for working page cursor")?;
    let plan_budget=if notes.is_empty(){budget}else{budget/2};
    let (mut text,mut omitted)=match memory.plan.as_ref().filter(|_| include_plan){
        None=>(String::new(),false),
        Some(plan)=>match render_plan_within_json_budget(plan,plan_budget){
            Some(rendered)=>(rendered,false),
            None=>(PLAN_LOCATOR.into(),true),
        },
    };
    let mut used=cost(&text);
    let mut total=0usize;
    let mut emitted=0usize;
    let mut full=false;
    for (key,note) in notes{
        if !contains_folded(key,query)&&!contains_folded(&note.value,query){continue;}
        let index=total;
        total+=1;
        if index<offset||emitted>=limit||full{continue;}
        let prefix=if emitted>0{"\n"}else if text.is_empty(){"Notes:\n"}else{"\n\nNotes:\n"};
        let framing=cost(prefix)+4+cost(key);
        let metadata;
        let value=if keys_only{metadata=format!("[{} bytes]",note.value.len());metadata.as_str()}else{note.value.as_str()};
        let mut locator=String::new();
        let value_cost=cost(value);
        // A full plan must not prevent progress through matching note keys.
        // Only defer it if neither the first complete row nor its recovery
        // locator fits alongside the rendered plan.
        if emitted==0&&used.saturating_add(framing).saturating_add(value_cost)>budget{
            if !keys_only{
                locator=format!("[{} bytes; value omitted; recover with scope=working and exact key]",note.value.len());
            }
            let minimum=if keys_only{value_cost}else{value_cost.min(cost(&locator))};
            let deferred=cost(PLAN_LOCATOR);
            if !omitted&&!text.is_empty()&&deferred<used&&
                used.saturating_add(framing).saturating_add(minimum)>budget&&
                deferred.saturating_add(framing).saturating_add(minimum)<=budget{
                text=PLAN_LOCATOR.into();
                used=deferred;
                omitted=true;
            }
        }
        let (value,row_cost)=if used.saturating_add(framing).saturating_add(value_cost)<=budget{
            (value,framing+value_cost)
        }else if emitted>0{
            full=true;
            continue;
        }else if !keys_only{
            omitted=true;
            (locator.as_str(),framing+cost(&locator))
        }else{return Err("Output budget too small for working note key; request a larger permitted budget".into());};
        if used.saturating_add(row_cost)>budget{return Err("Output budget too small for working note locator; request a larger permitted budget".into());}
        text.push_str(prefix);
        text.push_str("- ");
        text.push_str(key);
        text.push_str(": ");
        text.push_str(value);
        used+=row_cost;
        emitted+=1;
    }
    if text.is_empty(){text.push_str("No matching notes.");}
    let start=offset.min(total);
    let end=start+emitted;
    text.push_str(&format!("\n\n(notes {start}..{end} of {total}; next_offset={})",if end<total{end.to_string()}else{"none".into()}));
    if cost(&text)>ceiling{return Err("Output budget too small for working page; request a larger permitted budget".into());}
    Ok((text,end<total||omitted))
}

#[cfg(test)]
mod tests{
    use super::contains_folded;
    #[test]
    fn working_page_budget_preserves_cursor_and_locators(){
        use super::render_working_page;
        use crate::memory::{Memory,MemoryNote};
        let memory=Memory{work_dir:"fixture".into(),plan:None,handoff:None,notes:[
            ("a", "small".to_owned()),("b","🎮\"\\\n".repeat(300)),("c","last".into())
        ].into_iter().map(|(key,value)|(key.into(),MemoryNote{value,updated_at:String::new()})).collect()};
        let (first,more)=render_working_page(&memory,"",0,32,false,false,498).unwrap();
        assert!(more&&first.contains("- a: small")&&first.contains("next_offset=1")&&!first.contains("- b:"));
        let (second,more)=render_working_page(&memory,"",1,32,false,false,498).unwrap();
        assert!(more&&second.contains("- b: [")&&second.contains("value omitted")&&second.contains("- c: last")&&second.contains("next_offset=none"));
        for page in [&first,&second]{assert!(serde_json::to_vec(&serde_json::json!({"content":page})).unwrap().len()<=512);}
        let (empty,more)=render_working_page(&memory,"missing",0,32,false,false,498).unwrap();
        assert!(!more&&empty.contains("notes 0..0 of 0; next_offset=none"));
        let (past,more)=render_working_page(&memory,"",usize::MAX,32,true,false,498).unwrap();
        assert!(!more&&past.contains("notes 3..3 of 3; next_offset=none"));
    }
    #[test]
    fn working_page_defers_plan_to_make_first_note_recoverable(){
        use super::render_working_page;
        use crate::memory::{Memory,MemoryNote};
        use crate::types::{PlanItem,PlanState,PlanStepStatus};
        let key="k".repeat(256);
        let memory=Memory{work_dir:"fixture".into(),handoff:None,
            plan:Some(PlanState{explanation:None,plan:vec![PlanItem{
                step:"p".repeat(180),status:PlanStepStatus::InProgress}]}),
            notes:[(key.clone(),MemoryNote{value:"v".repeat(4096),updated_at:String::new()})].into_iter().collect()};
        for keys_only in [false,true] {
            let (page,more)=render_working_page(&memory,"",0,32,keys_only,true,498).unwrap();
            assert!(more&&page.contains("plan_only=true")&&page.contains(&format!("- {key}:"))&&page.contains("next_offset=none"),"{page}");
            assert!(keys_only||page.contains("value omitted"));
            assert!(serde_json::to_vec(&serde_json::json!({"content":page})).unwrap().len()<=512);
        }
        let mut small=memory;
        small.notes.get_mut(&key).unwrap().value="short".into();
        let (page,more)=render_working_page(&small,"",0,32,false,true,498).unwrap();
        assert!(more&&page.contains(&format!("- {key}: short"))&&page.contains("plan_only=true"),"{page}");
    }
    #[test]
    fn folded_filter_matches_unicode_reference(){
        for text in ["","ABCabc","aBcDe","éTÉ","İSTANBUL","ΟΣ","a\0b","AAAAAA","hello ß","漢字","@!ABC?"]{
            for query in ["","abc","BC","té","istanbul","Σ","ς","\0","aaa","longer than the input","漢","@!","ß"]{
                let q=query.to_lowercase();
                assert_eq!(contains_folded(text,&q),text.to_lowercase().contains(&q),"{text:?} {q:?}");
            }
        }
    }
}

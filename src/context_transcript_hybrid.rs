//! A conservative selector over project-local retrieval lanes.
//! Exact identifiers never fall back to an embedding guess.
use super::{R,archive,err,recall as literal,semantic,terminology,transcript_rank};
use crate::{context_goal,output_accounting::json_payload_bytes,types::AppConfig};
use serde_json::{Value,json};
use std::collections::{BTreeMap,BTreeSet};

fn identity(row: &Value) -> (String, String) {
    (row["conversation"].as_str().unwrap_or_default().to_owned(),
     row["message_id"].as_str().unwrap_or_default().to_owned())
}

fn lexical_supported(row: &Value, required: u64) -> bool {
    row["match_kind"] == "word_stem" || row["matched_terms"].as_u64().unwrap_or(0) >= required
}

fn label_lexical(row: &mut Value, supported: bool) {
    if row["match_kind"] != "word_stem" {
        row["match_kind"] = json!(if supported { "lexical_coverage" } else { "weak_lexical" });
    }
}

fn contains_whole_term(folded: &str, term: &str) -> bool {
    folded.match_indices(term).any(|(start, text)| {
        transcript_rank::anchor_boundary(folded, start, start + text.len())
    })
}

pub(super) fn complete_literal_page(rows: &[Value], terms: &[String], limit: usize, distinct: bool) -> bool {
    let Some(page) = rows.get(..limit) else { return false; };
    let mut conversations = BTreeSet::new();
    page.iter().all(|row| {
        if row["role"] != "assistant" || row["browser_revision_order_unverified"] == true
            || row["matched_terms"].as_u64() != Some(terms.len() as u64) {
            return false;
        }
        if distinct && !row["conversation"].as_str().is_some_and(|id| conversations.insert(id)) {
            return false;
        }
        let Some(excerpt) = row["excerpt"].as_str() else { return false; };
        let folded = excerpt.to_lowercase();
        terms.iter().all(|term| contains_whole_term(&folded, term))
    })
}

struct Candidate {
    row: Value,
    score: f64,
    lanes: u8,
    supporting_lanes: u8,
    best_rank: usize,
    word_form: bool,
}

// Merge bounded evidence lanes without treating model similarity as
// confidence. Keep semantic excerpts by default, but prefer a literal
// excerpt if it directly contains more of the query's required terms.
fn excerpt_coverage(row:&Value,terms:&[String])->usize{
    let Some(excerpt)=row["excerpt"].as_str() else{return 0;};
    let folded=transcript_rank::fold_excerpt(excerpt,excerpt.is_ascii());
    terms.iter().filter(|term|contains_whole_term(&folded,term)).count()
}

fn lexical_phrase_candidate(goal: &str, terms: &[String], ranked: &[(Value, u8)]) -> Option<usize> {
    let mut eligible = ranked.iter().enumerate().filter(|(_, (row, _))| {
        row["role"] == "assistant" && row["browser_revision_order_unverified"] != true
            && row["matched_terms"].as_u64().is_some_and(|n| n >= 3)
    }).peekable();
    eligible.peek()?;
    let goal = transcript_rank::fold_excerpt(goal, goal.is_ascii());
    let words = goal.split_whitespace();
    let is_term = |word: &str| terms.binary_search_by(|term| term.as_str().cmp(word)).is_ok();
    let phrases: BTreeSet<_> = words.clone().zip(words.skip(1)).filter_map(|(left, right)| {
        // Permit punctuation around a whole phrase, while punctuation
        // between the two words breaks adjacency.
        let left = left.trim_start_matches(|c: char| !c.is_alphanumeric());
        let right = right.trim_end_matches(|c: char| !c.is_alphanumeric());
        (left != right && is_term(left) && is_term(right)).then(|| format!("{left} {right}"))
    }).collect();
    if phrases.is_empty() { return None; }
    eligible.find_map(|(index, (row, _))| {
        let excerpt = row["excerpt"].as_str()?;
        let folded = transcript_rank::fold_excerpt(excerpt, excerpt.is_ascii());
        (phrases.iter().any(|phrase| contains_whole_term(&folded, phrase))
            && terms.iter().filter(|term| contains_whole_term(&folded, term)).take(3).count() == 3)
            .then_some(index)
    })
}

fn fuse(semantic:Vec<Value>,terminology:Vec<Value>,lexical:Vec<Value>,required:u64,terms:&[String])->Vec<(Value,u8)>{
    let mut candidates=BTreeMap::<(String,String),Candidate>::new();
    for (lane,rows) in [semantic,terminology,lexical].into_iter().enumerate(){
        for (rank,mut row) in rows.into_iter().enumerate(){
            let supported=lane!=2||lexical_supported(&row, required);
            let weight=match lane{0|1=>1.0,_ if supported=>0.85,_=>0.0};
            let word_form = lane == 2 && row["match_kind"] == "word_stem";
            if lane==2{label_lexical(&mut row, supported);}
            let key=identity(&row);
            let entry=match candidates.entry(key){
                std::collections::btree_map::Entry::Vacant(slot)=>slot.insert(Candidate{
                    row,score:0.0,lanes:0,supporting_lanes:0,best_rank:rank,word_form:false,
                }),
                std::collections::btree_map::Entry::Occupied(slot)=>{
                    let entry=slot.into_mut();
                    if lane==2&&supported&&!word_form&&entry.lanes&(1<<lane)==0{
                        let coverage=excerpt_coverage(&row,terms);
                        if coverage>=required as usize&&coverage>excerpt_coverage(&entry.row,terms){
                            // Replace the complete excerpt and its provenance;
                            // never attach a semantic chunk's score to a
                            // different literal window from that message.
                            entry.row=row;
                        }
                    }
                    entry
                }
            };
            if entry.lanes&(1<<lane)==0{
                entry.score+=weight/(60.0+rank as f64+1.0);
                entry.lanes|=1<<lane;
                entry.supporting_lanes += u8::from(supported);
                entry.best_rank=entry.best_rank.min(rank);
                entry.word_form |= word_form;
            }
        }
    }
    let mut ranked=candidates.into_values().collect::<Vec<_>>();
    ranked.sort_by(|a,b|b.score.total_cmp(&a.score).then_with(||a.best_rank.cmp(&b.best_rank)).then_with(||a.lanes.cmp(&b.lanes)));
    ranked.into_iter().map(|Candidate { mut row, lanes, supporting_lanes, word_form, .. }|{
        let lexical_lane = if word_form { "word_form" } else { "lexical" };
        row["evidence_lanes"]=json!([(0,"semantic"),(1,"terminology"),(2,lexical_lane)].into_iter()
            .filter_map(|(bit,name)|(lanes&(1<<bit)!=0).then_some(name)).collect::<Vec<_>>());
        (row, supporting_lanes)
    }).collect()
}

fn order_evidence(ranked: Vec<(Value, u8)>, diversify: bool) -> Vec<Value> {
    if !diversify { return ranked.into_iter().map(|(row, _)| row).collect(); }
    let mut result = Vec::with_capacity(ranked.len());
    let mut repeated = Vec::new();
    let mut conversations = BTreeSet::new();
    let mut tier = None;
    for (row, supporting_lanes) in ranked {
        if tier != Some(supporting_lanes) {
            result.append(&mut repeated);
            conversations.clear();
            tier = Some(supporting_lanes);
        }
        let conversation = row["conversation"].as_str().unwrap_or_default().to_owned();
        if conversations.insert(conversation) { result.push(row); }
        else { repeated.push(row); }
    }
    result.append(&mut repeated);
    result
}

pub(super) fn merge_automatic(semantic:Vec<Value>,lexical:Vec<Value>,terms:&[String])->(Vec<Value>,bool){
    let limit=lexical.len().max(2).min(4);
    let required=terms.len().div_ceil(2).max(2) as u64;
    // Only a page of historical questions qualifies. A rescued strong
    // assistant must survive a second ranking stage where a duplicated
    // question would otherwise gain both lexical and semantic votes.
    let rescue=lexical.iter().all(|row|row["role"]=="user").then(||
        semantic.iter().find(|row|row["assistant_candidate_rescue"]==true&&row["role"]=="assistant"&&
            row["browser_revision_order_unverified"]!=true).map(identity)).flatten();
    let mut rows=order_evidence(fuse(semantic,Vec::new(),lexical,required,terms),true);
    if let Some((conversation,message))=rescue{
        if let Some(at)=rows.iter().position(|row|row["conversation"].as_str()==Some(conversation.as_str())&&
            row["message_id"].as_str()==Some(message.as_str())){
            rows[..=at].rotate_right(1);
        }
    }
    let truncated=rows.len()>limit;
    rows.truncate(limit);
    (rows,truncated)
}

pub(crate) fn recall(cfg:&AppConfig,args:&Value)->R<(String,bool)>{
    if args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),
        "scope"|"goal"|"conversation"|"limit"|"minimum_similarity"|"output_tokens"))){
        return Err("Hybrid recall accepts only goal, exact optional conversation, threshold, limit and output budget".into());
    }
    let goal=args["goal"].as_str().ok_or("Hybrid recall requires goal")?;
    let terms=context_goal::terms(goal)?;
    let anchored=terms.iter().any(|term|transcript_rank::anchor(term,Some(goal)));
    let limit=args.get("limit").map(|v|v.as_u64().filter(|n|(1..=16).contains(n)).ok_or("Hybrid limit must be 1..16"))
        .transpose()?.unwrap_or(5);
    if args.get("minimum_similarity").is_some_and(|v|v.as_f64().is_none_or(|x|!(0.0..=1.0).contains(&x))){
        return Err("Minimum similarity must be between 0 and 1".into());
    }
    let diversify = !anchored && args.get("conversation").is_none() && limit > 1;
    let candidate_limit = if diversify { (limit * 3).min(16) } else { limit };
    let mut lexical=json!({"scope":"transcript","goal":goal,"ranked":true,"coverage_ranked":true,
        "keys_only":false,"current_only":true,"stem_fallback":!anchored,"limit":candidate_limit});
    if let Some(v)=args.get("conversation"){lexical["conversation"]=v.clone();}
    let (body,lexical_clipped)=match literal(cfg, &lexical) {
        Err(_) if !anchored => {
            // The word-form index is optional. A lookup failure there must
            // not block literal evidence from an otherwise readable archive.
            lexical["stem_fallback"] = json!(false);
            literal(cfg, &lexical)?
        }
        result => result?,
    };
    let mut parsed:Value=serde_json::from_str(&body).map_err(err)?;
    let Value::Array(mut lexical)=parsed["messages"].take() else{return Err("Missing lexical results".into());};
    // Require a majority for longer queries and two distinct terms for
    // multi-term queries. A one-word query can be a plain exact lookup.
    let required=terms.len().div_ceil(2).max(2).min(terms.len()) as u64;
    if diversify && terms.len() > 1 && lexical.first().is_some_and(|row|row["match_kind"]!="word_stem") {
        // Coverage ranking counts a whole message. Prefer candidates
        // whose returned excerpt actually contains the required terms
        // together. Preserve the prior order among equally supported
        // windows and keep distant matches as inspectable leads.
        lexical.sort_by_cached_key(|row| {
            let visible = if lexical_supported(row, required) { excerpt_coverage(row, &terms) } else { 0 };
            std::cmp::Reverse(if visible >= required as usize { visible } else { 0 })
        });
    }
    let strong=lexical.first().is_some_and(|row|anchored||lexical_supported(row, required));
    let mut report=json!({"scope":"hybrid","search_terms":terms,"semantic_status":"not_needed",
        "evidence_status":"retrieved_candidates_not_verified_answers"});
    if matches!(parsed["stem_status"].as_str(),Some("unavailable"|"pending_updates")){
        report["stem_status"]=parsed["stem_status"].clone();
    }
    // An exact assistant excerpt must support every term on the requested
    // page before avoiding the full semantic scan. A distinct source per
    // slot protects cross-chat recall from one repetitive conversation.
    let literal_sufficient = !anchored && strong && terms.len() > 1 && limit > 1
        && args.get("minimum_similarity").is_none()
        && complete_literal_page(&lexical, &terms, limit as usize, diversify);
    if literal_sufficient { report["semantic_skip_reason"] = json!("complete_literal_page"); }
    let explicit_semantic = !anchored && args.get("minimum_similarity").is_some();
    let expand = !literal_sufficient && (!strong || explicit_semantic || (!anchored && terms.len()>1 && limit>1));
    let mut semantic_clipped=false;
    let mut terminology=if !anchored&&expand{
        match terminology::search(cfg,goal,args["conversation"].as_str(),candidate_limit){
            Ok(rows)=>{report["terminology_status"]=json!("searched");rows}
            Err(_)=>{report["terminology_status"]=json!("unavailable");Vec::new()}
        }
    }else{report["terminology_status"]=json!("not_needed");Vec::new()};
    report["terminology_matches"]=json!(terminology.len().min(limit as usize));
    let mut ranked = None;
    if expand{
        if anchored{report["semantic_status"]=json!("exact_required");}
        else if limit==1&&terminology.len()==1&&!explicit_semantic{report["semantic_status"]=json!("terminology_sufficient");}
        else if let Ok(state)=semantic::status(cfg){
          if state["exists"]!=true{report["semantic_status"]=json!("not_indexed");}
          else{
            let mut query=args.clone();
            query["scope"]=json!("semantic");
            query["limit"]=json!(candidate_limit);
            match semantic::recall_for_hybrid(cfg,&query){
                Ok((body,clipped))=>{
                    let mut page:Value=serde_json::from_str(&body).map_err(err)?;
                    let Value::Array(semantic_rows)=page["messages"].take() else{return Err("Missing semantic results".into());};
                    ranked=Some(fuse(semantic_rows,std::mem::take(&mut terminology),std::mem::take(&mut lexical),required,&terms));
                    report["ranking"]=json!("reciprocal_rank_fusion");
                    semantic_clipped=clipped;
                    report["semantic_status"]=json!("searched");
                    for field in ["index_pending","chunk_coverage","vector_encoding","candidate_limit_reached","scanned_chunks","embedding_revision","minimum_similarity"]{
                        report[field]=page[field].clone();
                    }
                }
                Err(_)=>report["semantic_status"]=json!("unavailable"),
            }
          }
        }else{report["semantic_status"]=json!("unavailable");}
    }
    // Corroboration remains useful when no embedding index is ready.
    // Preserve the exact-anchor and pure literal ranking paths, but
    // combine independent lexical and terminology evidence when both
    // are available instead of always preferring terminology.
    if ranked.is_none()&&!terminology.is_empty()&&!lexical.is_empty(){
        ranked=Some(fuse(Vec::new(),std::mem::take(&mut terminology),
            std::mem::take(&mut lexical),required,&terms));
        report["ranking"]=json!("reciprocal_rank_fusion");
    }
    let ranked = ranked.unwrap_or_else(|| {
        // Mixed lanes were fused above. Each remaining lane already has
        // unique transcript IDs, so there is no overlap to deduplicate.
        let mut ranked: Vec<_> = terminology.into_iter().map(|row| (row, 1)).collect();
        ranked.extend(lexical.into_iter().map(|mut row| {
            let supported=anchored||lexical_supported(&row, required);
            if supported { label_lexical(&mut row, true); }
            (row, u8::from(supported))
        }));
        ranked
    });
    // A generic single-term hit is not sufficient evidence for a
    // multi-term goal. Keep weak lexical contributions when another
    // lane supports the same message; explicit literal search remains
    // available for exploratory one-term matches.
    let mut ranked=ranked;
    let before=ranked.len();
    // When question wording obscures a literal answer, an intact query
    // phrase plus a third whole term can preserve one inspectable lead.
    // Existing evidence and exact-identifier behavior take priority.
    let phrase = if !anchored && ranked.iter().all(|(_, support)| *support == 0) {
        lexical_phrase_candidate(goal, &terms, &ranked)
    } else { None };
    if let Some(index) = phrase {
        let (mut row, _) = ranked.swap_remove(index);
        row["match_kind"] = json!("lexical_phrase");
        ranked.clear();
        ranked.push((row, 1));
    } else {
        ranked.retain(|(_,support)|*support>0);
    }
    report["weak_candidates_omitted"]=json!(before-ranked.len());
    let mut rows = order_evidence(ranked, diversify);
    let mut clipped=lexical_clipped||semantic_clipped||rows.len()>limit as usize;
    rows.truncate(limit as usize);
    report["messages"]=Value::Array(rows);
    loop{
        report["more_matches"]=json!(clipped);
        let result=report.to_string();
        if json_payload_bytes(&result)<=archive::page_budget(cfg){return Ok((result,clipped));}
        if report["messages"].as_array_mut().expect("array assigned above").pop().is_none(){return Err("Hybrid response exceeds output budget".into());}
        clipped=true;
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    fn item(id:&str,terms:u64)->Value{json!({"conversation":"test","message_id":id,"matched_terms":terms})}

    #[test]
    fn shared_phrase_with_another_whole_term_recovers_an_otherwise_empty_page() {
        let (_root, cfg) = super::super::tests::fixture();
        let insert = |chat: &str, role: &str, text: &str| {
            super::super::import(&cfg, chat, &[super::super::Message {
                message_id: "record".into(), role: role.into(), text: text.into(),
            }], "now").unwrap();
        };
        insert("earlier", "assistant", "The checksum ledger records the packet header once for diagnostics.");
        insert("scattered", "assistant", "A ledger row names each checksum while the packet retains a marker.");
        insert("phrase-only", "assistant", "The checksum ledger kept its original color.");
        insert("substring", "assistant", "The checksum ledgerboard grouped each packet separately.");
        insert("questions", "user", "Does the checksum ledger save the packet header?");
        insert("obsolete", "assistant", "The checksum ledger duplicates packet headers before validation.");
        super::super::policy::declare(&cfg, ("obsolete", "record"), Some(("earlier", "record"))).unwrap();

        let search = |goal: &str, chat: Option<&str>| {
            let mut args = json!({"scope":"hybrid","goal":goal,"limit":3});
            if let Some(chat) = chat { args["conversation"] = json!(chat); }
            serde_json::from_str::<Value>(&recall(&cfg, &args).unwrap().0).unwrap()
        };
        let goal = "How did the checksum ledger preserve consistent packet audits during rebuilds?";
        for chat in [None, Some("earlier")] {
            let page = search(goal, chat);
            assert_eq!(page["messages"].as_array().unwrap().len(), 1);
            assert_eq!(page["messages"][0]["conversation"], "earlier");
            assert_eq!(page["messages"][0]["match_kind"], "lexical_phrase");
            assert_eq!(page["messages"][0]["matched_terms"], 3);
        }
        for foreign in ["scattered", "phrase-only", "substring", "questions", "obsolete"] {
            assert_eq!(search(goal, Some(foreign))["messages"], json!([]));
        }
        assert_eq!(search(&format!("{goal} PKT123"), None)["messages"], json!([]));

        insert("strong", "assistant", "The checksum ledger validates consistent packet audits during rebuilds.");
        let page = search(goal, None);
        assert_eq!(page["messages"].as_array().unwrap().len(), 1);
        assert_eq!(page["messages"][0]["conversation"], "strong");
        assert_eq!(page["messages"][0]["match_kind"], "lexical_coverage");
    }

    #[test]
    fn coherent_lexical_excerpt_precedes_scattered_full_message_matches() {
        let (_root,cfg)=super::super::tests::fixture();
        let message=|id:&str,text:String|super::super::Message{
            message_id:id.into(),role:"assistant".into(),text,
        };
        let answer="The staging buffer retained output across device reset.";
        super::super::import(&cfg,"earlier",&[message("answer",answer.into())],"earlier").unwrap();
        let filler="Routine notes record irrelevant process details. ".repeat(20);
        let scattered=format!("Renderer review. {filler} Staging review. {filler} Buffer review.");
        for i in 0..6 {
            super::super::import(&cfg,&format!("noise-{i}"),&[message("log",scattered.clone())],"later").unwrap();
        }
        let goal="renderer staging buffer";
        let render=|(body,_):(String,bool)|serde_json::from_str::<Value>(&body).unwrap();
        let hybrid=render(recall(&cfg,&json!({"scope":"hybrid","goal":goal,"limit":3})).unwrap());
        let sources=|page:&Value|page["messages"].as_array().unwrap().iter()
            .map(|row|row["conversation"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        assert_eq!(sources(&hybrid),["earlier","noise-5","noise-4"]);
        assert_eq!(hybrid["messages"][0]["excerpt"],answer);
        assert_eq!(hybrid["messages"][0]["matched_terms"],2);
        assert_eq!(hybrid["messages"][1]["matched_terms"],3);
        assert_eq!(hybrid["messages"][0]["match_kind"],"lexical_coverage");
        assert_eq!(hybrid["semantic_status"],"not_indexed");

        let direct=render(literal(&cfg,&json!({"scope":"transcript","goal":goal,"limit":3,
            "ranked":true,"coverage_ranked":true,"keys_only":false})).unwrap());
        assert_eq!(sources(&direct),["noise-5","noise-4","noise-3"]);
        let scoped=render(recall(&cfg,&json!({"scope":"hybrid","goal":goal,"limit":3,"conversation":"noise-5"})).unwrap());
        assert_eq!(sources(&scoped),["noise-5"]);
    }

    #[test]
    fn complete_literal_page_skips_derived_retrieval_but_explicit_threshold_does_not() {
        let (_root, cfg) = super::super::tests::fixture();
        for chat in ["prior", "other", "recent"] {
            let m = super::super::Message { message_id: "answer".into(), role: "assistant".into(),
                text: format!("The renderer staging buffer isolated this {chat} measurement.") };
            super::super::import(&cfg, chat, &[m], "now").unwrap();
        }
        let run = |extra: Value| {
            let mut args = json!({"scope":"hybrid","goal":"renderer staging buffer","limit":3});
            args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let (body, _) = recall(&cfg, &args).unwrap();
            serde_json::from_str::<Value>(&body).unwrap()
        };
        let exact = run(json!({}));
        assert_eq!(exact["semantic_status"], "not_needed");
        assert_eq!(exact["semantic_skip_reason"], "complete_literal_page");
        assert_eq!(exact["messages"].as_array().unwrap().len(), 3);
        assert_eq!(run(json!({"minimum_similarity":0.6}))["semantic_status"], "not_indexed");
        assert_eq!(run(json!({"minimum_similarity":0.6,"limit":1}))["semantic_status"], "not_indexed");
        assert_eq!(run(json!({"goal":"renderer staging compressor"}))["semantic_status"], "not_indexed");
        assert_eq!(run(json!({"limit":4}))["semantic_status"], "not_indexed");
    }

    #[test]
    fn literal_fast_path_requires_clear_assistant_excerpts_and_distinct_sources() {
        let terms = ["frame".to_owned(), "buffer".to_owned()];
        let valid = |chat:&str| json!({"conversation":chat,"role":"assistant","matched_terms":2,
            "excerpt":"Keep the frame buffer available."});
        assert!(complete_literal_page(&[valid("one"), valid("two")], &terms, 2, true));
        assert!(!complete_literal_page(&[valid("one"), valid("one")], &terms, 2, true));
        assert!(complete_literal_page(&[valid("one"), valid("one")], &terms, 2, false));
        for (field, value) in [("role", json!("user")), ("excerpt", json!("The framework buffers data.")),
            ("browser_revision_order_unverified", json!(true)), ("matched_terms", json!(1))] {
            let mut insufficient = valid("two");
            insufficient[field] = value;
            assert!(!complete_literal_page(&[valid("one"), insufficient], &terms, 2, true));
        }
    }

    #[test]
    fn corroborated_literal_excerpt_keeps_joint_evidence_instead_of_unrelated_semantic_excerpt(){
        let mut semantic=item("joint",0);
        semantic["excerpt"]=json!("Earlier setup discussion.");
        semantic["excerpt_offset"]=json!(0);
        semantic["score"]=json!(0.72);
        let mut lexical=item("joint",3);
        lexical["excerpt"]=json!("The renderer atlas and shader are verified.");
        lexical["excerpt_offset"]=json!(512);
        let terms=["renderer","atlas","shader"].map(str::to_owned);
        let rows=fuse(vec![semantic],vec![],vec![lexical],2,&terms);
        let row=&rows[0].0;
        assert_eq!(row["excerpt_offset"],512);
        assert_eq!(row["excerpt"],"The renderer atlas and shader are verified.");
        assert!(row.get("score").is_none(),"score belongs to the original semantic excerpt");
        assert_eq!(row["evidence_lanes"],json!(["semantic","lexical"]));
        let mut semantic=item("joint",0);
        semantic["excerpt"]=json!("The renderer atlas and shader are verified.");
        semantic["score"]=json!(0.72);
        let mut lexical=item("joint",3);
        lexical["excerpt"]=json!("The renderer is mentioned here.");
        let rows=fuse(vec![semantic],vec![],vec![lexical],2,&terms);
        assert_eq!(rows[0].0["score"],0.72,"weaker excerpts must not displace semantic evidence");
        let mut semantic=item("joint",0);
        semantic["excerpt"]=json!("The frame buffer is the source of the measured cost.");
        semantic["score"]=json!(0.72);
        let mut lexical=item("joint",3);
        lexical["excerpt"]=json!("The framework buffers shaders.");
        let terms=["frame","buffer","shader"].map(str::to_owned);
        let rows=fuse(vec![semantic],vec![],vec![lexical],2,&terms);
        assert_eq!(rows[0].0["score"],0.72,"substring collisions must not displace exact supporting evidence");
    }
    #[test]
    fn ready_word_forms_recover_an_older_answer_without_an_embedding_index() {
        let (_root, cfg) = super::super::tests::fixture();
        let prior = super::super::Message { message_id: "old-answer".into(), role: "assistant".into(),
            text: "The libraries compiled successfully.".into() };
        super::super::import(&cfg, "older", &[prior], "earlier").unwrap();
        let distractor = super::super::Message { message_id: "recent".into(), role: "assistant".into(),
            text: "The library was listed in the manifest.".into() };
        super::super::import(&cfg, "newer", &[distractor], "later").unwrap();
        assert_eq!(super::super::stem::build_pages(&cfg, 16, 4).unwrap()["ready"], true);
        let query = |goal: &str| {
            let (body, _) = recall(&cfg, &json!({"scope": "hybrid", "goal": goal, "limit": 1})).unwrap();
            serde_json::from_str::<Value>(&body).unwrap()
        };
        let result = query("compiling library");
        assert_eq!(result["messages"][0]["message_id"], "old-answer");
        assert_eq!(result["messages"][0]["match_kind"], "word_stem");
        assert_eq!(result["semantic_status"], "not_needed");
        let anchored = query("Find `compiling library`");
        assert_eq!(anchored["messages"], json!([]));
        assert_eq!(anchored["semantic_status"], "exact_required");
    }

    #[test]
    fn cross_chat_results_preserve_primary_and_admit_other_supported_evidence() {
        let (_root, cfg) = super::super::tests::fixture();
        let record = |id: &str, text: &str| super::super::Message {
            message_id: id.into(), role: "assistant".into(), text: text.into(),
        };
        super::super::import(&cfg, "older", &[record("prior", "The compressor pressure dropped.")], "earlier").unwrap();
        let repeated: Vec<_> = (0..6).map(|i| {
            record(&format!("repeat-{i}"), "The compressor regulator lowers pressure.")
        }).collect();
        super::super::import(&cfg, "newer", &repeated, "later").unwrap();
        let mut args = json!({"scope": "hybrid", "goal": "compressor regulator pressure", "limit": 3});
        let (page, more) = recall(&cfg, &args).unwrap();
        let page: Value = serde_json::from_str(&page).unwrap();
        assert!(more);
        assert_eq!(page["messages"][0]["conversation"], "newer");
        assert_eq!(page["messages"][1]["message_id"], "prior");
        assert_eq!(page["messages"][1]["match_kind"], "lexical_coverage");
        args["conversation"] = json!("newer");
        let (scoped, _) = recall(&cfg, &args).unwrap();
        let scoped: Value = serde_json::from_str(&scoped).unwrap();
        assert!(scoped["messages"].as_array().unwrap().iter().all(|row| row["conversation"] == "newer"));
    }
    #[test]
    fn fusion_promotes_corroboration_and_demotes_weak_lexical(){
        let rows=order_evidence(fuse(vec![item("semantic",0),item("agreed",0)],vec![],vec![item("weak",1),item("agreed",3)],2,&[]),false);
        assert_eq!(rows.iter().map(|v|v["message_id"].as_str().unwrap()).collect::<Vec<_>>(),vec!["agreed","semantic","weak"]);
        assert_eq!(rows[0]["evidence_lanes"],json!(["semantic","lexical"]));
        assert_eq!(rows[2]["match_kind"],"weak_lexical");
    }
    #[test]
    fn fusion_keeps_conversations_distinct_and_does_not_count_duplicate_lane(){
        let mut other=item("same",3);other["conversation"]=json!("other");
        let rows=order_evidence(fuse(vec![item("same",0),item("same",0)],vec![],vec![other],2,&[]),false);
        assert_eq!(rows.len(),2);
        assert_eq!(rows[0]["conversation"],"test");
        assert_eq!(rows[0]["evidence_lanes"],json!(["semantic"]));
    }
    #[test]
    fn diversity_preserves_support_tiers_and_word_form_provenance() {
        let mut stemmed = item("agreed", 0);
        stemmed["match_kind"] = json!("word_stem");
        let mut weak_elsewhere = item("weak", 1);
        weak_elsewhere["conversation"] = json!("other");
        let rows = order_evidence(fuse(vec![item("agreed", 0), item("some", 0), item("more", 0)],
            vec![], vec![stemmed, weak_elsewhere], 2,&[]), true);
        assert_eq!(rows[0]["evidence_lanes"], json!(["semantic", "word_form"]));
        assert_eq!(rows[1]["message_id"], "some");
        assert_eq!(rows[2]["message_id"], "more");
        assert_eq!(rows[3]["message_id"], "weak");
    }
    #[test]
    fn corrupt_semantic_metadata_does_not_discard_literal_evidence(){
        let (_root,cfg)=super::super::tests::fixture();
        let m=super::super::Message{message_id:"one".into(),role:"user".into(),text:"The backup verifies checksums before restore.".into()};
        super::super::import(&cfg,"test",&[m],"now").unwrap();
        let c=archive::open(&cfg,true).unwrap().unwrap();
        c.execute_batch("CREATE TABLE transcript_semantic_meta(singleton INTEGER,model_revision INTEGER,dimensions INTEGER,cursor INTEGER); INSERT INTO transcript_semantic_meta VALUES(1,0,384,0)").unwrap();
        drop(c);
        let (body,_)=recall(&cfg,&json!({"scope":"hybrid","goal":"backup verifies checksums","limit":3})).unwrap();
        let report:Value=serde_json::from_str(&body).unwrap();
        assert_eq!(report["semantic_status"],"unavailable");
        assert_eq!(report["messages"][0]["message_id"],"one");
        assert_eq!(report["evidence_status"],"retrieved_candidates_not_verified_answers");
    }

    #[test]
    fn unrelated_single_term_matches_are_not_hybrid_evidence(){
        let (_root,cfg)=super::super::tests::fixture();
        super::super::import(&cfg,"old",&[super::super::Message{
            message_id:"one".into(),role:"assistant".into(),text:"The renderer uses a cobalt adapter.".into(),
        }],"now").unwrap();
        let (body,_)=recall(&cfg,&json!({"scope":"hybrid","goal":"renderer university scholarship renewal","limit":3})).unwrap();
        let report:Value=serde_json::from_str(&body).unwrap();
        assert_eq!(report["messages"],json!([]));
        assert_eq!(report["weak_candidates_omitted"],1);
        let (body,_)=recall(&cfg,&json!({"scope":"hybrid","goal":"renderer cobalt","limit":3})).unwrap();
        let report:Value=serde_json::from_str(&body).unwrap();
        assert_eq!(report["messages"][0]["message_id"],"one");
    }
    #[test]
    fn hybrid_without_embeddings_promotes_corroborated_literal_and_terminology(){
        let (_root,cfg)=super::super::tests::fixture();
        let record=|id:&str,text:&str|super::super::Message{
            message_id:id.into(),role:"assistant".into(),text:text.into(),
        };
        super::super::import(&cfg,"older",&[record("agreed","The renderer cache invalidation uses a generation counter.")],"earlier").unwrap();
        super::super::import(&cfg,"newer",&[record("terminology","Cache stale cache stale cache stale.")],"later").unwrap();
        let (body,_)=recall(&cfg,&json!({"scope":"hybrid","goal":"renderer cache invalidation","limit":3})).unwrap();
        let report:Value=serde_json::from_str(&body).unwrap();
        assert_eq!(report["semantic_status"],"not_indexed");
        assert_eq!(report["messages"][0]["message_id"],"agreed");
        assert_eq!(report["messages"][0]["evidence_lanes"],json!(["terminology","lexical"]));
        assert_eq!(report["ranking"],"reciprocal_rank_fusion");
    }
    #[test]
    fn terminology_evidence_marks_ambiguous_browser_revisions(){
        let (_root,cfg)=super::super::tests::fixture();
        let chat="web-visible:01234567-89ab-cdef-0123-456789abcdef";
        let prefix="abcdef01-2345-6789-abcd-ef0123456789";
        let records=[
            super::super::Message{message_id:format!("{prefix}-{}","a".repeat(64)),role:"assistant".into(),text:"Cache invalidation uses a generation counter.".into()},
            super::super::Message{message_id:format!("{prefix}-{}","b".repeat(64)),role:"assistant".into(),text:"Derived entries become dirty.".into()},
        ];
        super::super::import(&cfg,chat,&records,"now").unwrap();
        let rows=terminology::search(&cfg,"cache invalidation",Some(chat),8).unwrap();
        assert_eq!(rows.len(),2);
        assert!(rows.iter().all(|row|row["browser_revision_order_unverified"]==true));
    }
    #[test]
    fn invalid_optional_terminology_candidate_does_not_discard_valid_literal_evidence(){
        let (_root,cfg)=super::super::tests::fixture();
        let records=[
            super::super::Message{message_id:"valid".into(),role:"assistant".into(),text:"Cache invalidation uses a generation counter.".into()},
            super::super::Message{message_id:"damaged".into(),role:"assistant".into(),text:"Derived entries become dirty.".into()},
        ];
        super::super::import(&cfg,"test",&records,"now").unwrap();
        let db=archive::open(&cfg,true).unwrap().unwrap();
        db.execute("UPDATE transcript_messages SET role='invalid' WHERE message_id='damaged'",[]).unwrap();
        drop(db);
        let (body,_)=recall(&cfg,&json!({"scope":"hybrid","goal":"cache invalidation","limit":3})).unwrap();
        let report:Value=serde_json::from_str(&body).unwrap();
        assert_eq!(report["terminology_status"],"unavailable");
        assert_eq!(report["messages"][0]["message_id"],"valid");
        assert!(report["messages"].as_array().unwrap().iter().all(|row|row["message_id"]!="damaged"));
    }
    #[test]
    fn optional_word_form_index_failure_keeps_literal_evidence() {
        let (_root, cfg) = super::super::tests::fixture();
        let record = super::super::Message { message_id: "receipt".into(), role: "assistant".into(),
            text: "Compare checksums before restoring the backup.".into() };
        super::super::import(&cfg, "test", &[record], "now").unwrap();
        let db = archive::open(&cfg, true).unwrap().unwrap();
        db.execute_batch("CREATE TABLE transcript_word_progress(singleton INTEGER PRIMARY KEY)").unwrap();
        drop(db);
        let (page, _) = recall(&cfg, &json!({"scope": "hybrid", "goal": "compare checksums", "limit": 1})).unwrap();
        let page: Value = serde_json::from_str(&page).unwrap();
        assert_eq!(page["messages"][0]["message_id"], "receipt");
        assert_eq!(page["messages"][0]["match_kind"], "lexical_coverage");
        assert_eq!(page["stem_status"], "unavailable");
    }
}

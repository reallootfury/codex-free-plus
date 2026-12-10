//! Offline technical terminology bridge. Each concept must have two
//! distinct kinds of evidence in both the question and the original.
use super::{R,archive,err,label,policy,present};
use aho_corasick::AhoCorasick;
use crate::types::AppConfig;
use rusqlite::params;
use serde_json::{Value,json};

type Concept=(&'static str,&'static [&'static str],&'static [&'static str]);
const SOURCE_PROBE_ROWS: usize = 16;
const SOURCE_PROBE_BYTES: usize = 4 * 1024 * 1024;
const CONCEPTS:&[Concept]=&[
    ("derived-cache-invalidation",&["cache","cached","derived"],&["invalidate","invalidation","dirty","stale","evict","eviction"]),
    ("durable-resume",&["saved","committing","committed","checkpoint","persistent","persisted","stores"],&["resume","progress","cursor","replay"]),
    ("project-path-boundary",&["workspace","project directory","working directory","project root"],&["outside","boundary","containment","path traversal","sandbox"]),
    ("serialized-writers",&["writers","writer","concurrent","simultaneously","parallel writes","data race"],&["mutex","lock","serialize","serialized","mutual exclusion"]),
    ("unicode-boundary",&["unicode","multibyte","character"],&["boundary","splitting","invalid encoding","continuation byte","code point"]),
    ("reconnect-backoff",&["connection","reconnect","retries","retry"],&["backoff","increase delay","jitter","random offset","exponential delay"]),
    ("bounded-work-queue",&["backpressure","queued jobs","queue","channel is full","pending work"],&["bounded","cap","reject requests","consume all memory","capacity","queue limit"]),
    ("release-signature",&["signature","signed","signing","codesign"],&["install","deploying","deploy","release","application","bundle"]),
    ("bounded-peak-memory",&["peak memory","resident memory","rss","memory footprint"],&["streaming","chunked","buffers","allocation","working set","batch size"]),
    ("atomic-publication",&["rename","renames","renamed","renaming","replace","replaces","replaced","replacing",
        "swap","swaps","swapped","swapping","publish","publishes","published","publishing"],
        &["atomic","temporary file","temporary files","staging","partial file","partial write","torn write"]),
    ("write-synchronization",&["fsync","sync to disk","flush","durability"],&["power loss","crash","disk","persist","durable"]),
    ("query-index-plan",&["database","sqlite","query","queries","table"],&["query plan","full scan","index seek","covering index","index lookup","index scan"]),
    ("startup-lazy-load",&["startup","launch","cold start","boot"],&["lazy","defer","deferred","on demand","initialization"]),
    ("tail-latency",&["latency","response time","request duration"],&["tail","percentile","p95","p99","outliers"]),
    ("stable-message-identity",&["message","messages","turn","turns","record","records"],&["deduplicate","deduplication","duplicate","idempotent","replay"]),
    ("measured-regression",&["benchmark","baseline","performance test","measurements"],&["regression","slower","speedup","variance","repeatability"]),
];

fn normalized(goal:&str)->String{
    let mut out=String::with_capacity(goal.len()+2);
    out.push(' ');
    for token in goal.split(|c:char|!c.is_alphanumeric()).filter(|s|!s.is_empty()){
        if token.is_ascii(){out.extend(token.bytes().map(|b|b.to_ascii_lowercase() as char));}
        else{out.push_str(&token.to_lowercase());}
        out.push(' ');
    }
    out
}

// Trigram FTS admits substrings, including "lock" in "clock".
// The terminology lane needs whole words or phrases, not incidental
// substrings. Only inspect bounded candidates and keep original excerpts.
fn has_alias(body:&str,aliases:&[&str])->bool{
    aliases.iter().any(|alias|body.match_indices(alias).any(|(start,matched)|{
        !body[..start].chars().next_back().is_some_and(char::is_alphanumeric)&&
        !body[start+matched.len()..].chars().next().is_some_and(char::is_alphanumeric)
    }))
}

// Require both signals in the actual original-text excerpt. FTS can
// match unrelated sentences very far apart in a long technical log.
// Scan grouped aliases in end order and keep only the latest start
// per group; no occurrence list or per-byte offset allocation.
fn joint_excerpt<'a>(body:&'a str,folded:&str,matcher:&AhoCorasick,split:usize)
    ->Option<(&'a str,usize,(usize,usize))>{
    const WIDTH:usize=super::EXCERPT_BYTES;
    let stable=body.is_ascii()||super::transcript_rank::stable_lowercase_offsets(body,folded);
    let mut latest:[Option<(usize,usize)>;2]=[None,None];
    // End-ordered hits permit a single forward offset walk with at
    // most one excerpt-width of lookback. A shrinking lowercase
    // scalar can make an otherwise short folded span too wide in the
    // original; keep looking rather than exhaust a retry allowance.
    let mut offsets=if stable{None}else{
        Some(super::transcript_rank::OriginalOffsets::new(body,WIDTH)?)
    };
    for hit in matcher.find_overlapping_iter(folded){
        let (start,end)=(hit.start(),hit.end());
        if folded[..start].chars().next_back().is_some_and(char::is_alphanumeric)||
            folded[end..].chars().next().is_some_and(char::is_alphanumeric){continue;}
        let group=usize::from(hit.pattern().as_usize()>=split);
        if latest[group].is_none_or(|(old,_)|start>old){latest[group]=Some((start,end));}
        let Some((other_start,other_end))=latest[1-group]else{continue;};
        let (lo,hi)=(start.min(other_start),end.max(other_end));
        if hi-lo>WIDTH{continue;}
        let span=if let Some(map)=offsets.as_mut(){map.span(lo,hi)?}else{(lo,hi)};
        if span.1-span.0>WIDTH{continue;}
        let (part,offset,complete)=super::excerpt_with_width(body,Some(span),WIDTH);
        if complete{return Some((part,offset,span));}
    }
    None
}

pub(super) fn search(cfg:&AppConfig,goal:&str,conversation:Option<&str>,limit:u64)->R<Vec<Value>>{
    search_inner(cfg,goal,conversation,limit,false)
}

pub(super) fn search_assistant(cfg:&AppConfig,goal:&str,limit:u64)->R<Vec<Value>>{
    search_inner(cfg,goal,None,limit,true)
}

fn search_inner(cfg:&AppConfig,goal:&str,conversation:Option<&str>,limit:u64,assistant_only:bool)->R<Vec<Value>>{
    let normal=normalized(goal);
    let has=|set:&[&str]|has_alias(&normal,set);
    let concepts=CONCEPTS.iter().filter(|(_,a,b)|has(a)&&has(b)).take(4).collect::<Vec<_>>();
    if concepts.is_empty(){return Ok(Vec::new());}
    let Some(c)=archive::open(cfg,false)? else{return Ok(Vec::new());};
    let tx=c.unchecked_transaction().map_err(err)?;
    if !present(&tx)?{return Ok(Vec::new());}
    let revisions=policy::current_filter(&tx)?;
    let scope=if conversation.is_some(){"n.conversation=?2"}else{"?2 IS NULL AND n.conversation NOT GLOB 'export-alternates:*'"};
    let role_filter=if assistant_only{" AND n.role='assistant'"}else{""};
    let filtered=format!("SELECT n.id,n.conversation,n.message_id,n.role,n.body,n.captured_at FROM transcript_fts
        JOIN transcript_messages n ON n.id=transcript_fts.rowid
        WHERE transcript_fts MATCH ?1 AND {scope}{revisions}{role_filter}");
    let order="ORDER BY transcript_fts.rank,n.id DESC LIMIT ?3";
    let sql=format!("{filtered} {order}");
    let diversify=conversation.is_none() && !assistant_only && limit > 1;
    let mut probe_available=diversify;
    let mut recovered=false;
    let quoted=|aliases:&[&str]|aliases.iter().map(|a|format!("\"{a}\"")).collect::<Vec<_>>().join(" OR ");
    let mut matches=std::collections::BTreeMap::<i64,Value>::new();
    let mut ordered=Vec::new();
    {
        let mut stmt=tx.prepare_cached(&sql).map_err(err)?;
        for (name,a,b) in concepts{
            let expr=format!("({}) AND ({})",quoted(a),quoted(b));
            let matcher=AhoCorasick::new(a.iter().chain(b.iter()).copied()).map_err(err)?;
            let mut scan=|rows:&mut rusqlite::Rows<'_>,mut bytes:usize| -> R<(u64,std::collections::BTreeSet<String>)> {
              let mut sources=std::collections::BTreeSet::new();
              let mut admitted=0;
              while let Some(row)=rows.next().map_err(err)?{
                let id:i64=row.get(0).map_err(err)?;
                let body=row.get_ref(4).map_err(err)?.as_str().map_err(err)?;
                let conv=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
                if body.len()>super::text_limit(conv)||body.contains('\0'){return Err("Invalid terminology transcript result".into());}
                let Some(left)=bytes.checked_sub(body.len()) else { break; };
                bytes=left;
                let folded=super::transcript_rank::fold_excerpt(body,body.is_ascii());
                if !has_alias(&folded,a)||!has_alias(&folded,b){continue;}
                let Some((part,offset,span))=joint_excerpt(body,&folded,&matcher,a.len())else{continue;};
                admitted+=1;
                if probe_available && !sources.contains(conv) { sources.insert(conv.to_owned()); }
                if let Some(item)=matches.get_mut(&id){
                    let old_offset=item["excerpt_offset"].as_u64().unwrap_or(0) as usize;
                    let old_len=item["excerpt"].as_str().map_or(0,str::len);
                    if span.0>=old_offset&&span.1<=old_offset+old_len{
                        item["concepts"].as_array_mut().ok_or("Missing concepts")?.push(json!(name));
                    }
                    if admitted>=limit+1{break;}
                    continue;
                }
                let message=row.get_ref(2).map_err(err)?.as_str().map_err(err)?;
                let role=row.get_ref(3).map_err(err)?.as_str().map_err(err)?;
                let time=row.get_ref(5).map_err(err)?.as_str().map_err(err)?;
                label(conv)?;label(message)?;
                if !(1..=super::MAX_ID).contains(&id)||
                    time.len()>128||!matches!(role,"user"|"assistant"){return Err("Invalid terminology transcript result".into());}
                ordered.push(id);
                let mut item=json!({"id":id,"conversation":conv,"message_id":message,"role":role,
                    "captured_at":time,"excerpt":part,"excerpt_offset":offset,"excerpt_complete":part.len()==body.len(),
                    "match_kind":"engineering_terminology","concepts":[name]});
                if super::browser_revision_ambiguity(&tx,conv,message)?{
                    item["browser_revision_order_unverified"]=json!(true);
                }
                matches.insert(id,item);
                if admitted>=limit+1{break;}
              }
              Ok((admitted,sources))
            };
            let (admitted,sources)=scan(&mut stmt.query(params![expr,conversation,(limit+1).saturating_mul(4).min(68)])
                .map_err(err)?,usize::MAX)?;
            if probe_available && admitted>limit && sources.len() < limit as usize {
                // The message shortlist is full, but one repetitive
                // source can fill it. Give other chats one bounded
                // chance at the same verified terminology match.
                let sql=format!("{filtered} AND n.conversation NOT IN (SELECT value FROM json_each(?4)) {order}");
                let sources=serde_json::to_string(&sources).map_err(err)?;
                let mut probe=tx.prepare_cached(&sql).map_err(err)?;
                let mut rows=probe.query(params![expr,conversation,SOURCE_PROBE_ROWS,sources]).map_err(err)?;
                recovered=scan(&mut rows,SOURCE_PROBE_BYTES)?.0>0;
                probe_available=false;
            }
        }
    }
    let mut seen=std::collections::BTreeSet::new();
    let mut items=ordered.into_iter().filter_map(|id|matches.remove(&id)).map(|row|{
        let concepts=row["concepts"].as_array().map_or(0,Vec::len);
        let repeated=recovered && !seen.insert((concepts,row["conversation"].as_str().unwrap_or_default().to_owned()));
        ((std::cmp::Reverse(concepts),repeated),row)
    }).collect::<Vec<_>>();
    items.sort_by_key(|(rank,_)|*rank);
    items.truncate(limit as usize+1);
    tx.commit().map_err(err)?;
    Ok(items.into_iter().map(|(_,row)|row).collect())
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn crowded_terminology_pool_recovers_other_current_conversations() {
        let (_root,cfg)=super::super::tests::fixture();
        let message=|id:&str,text:String|super::super::Message{message_id:id.into(),role:"assistant".into(),text};
        let paraphrase="Simultaneously active workers relied on mutual exclusion.";
        let details="Earlier investigation notes reviewed the retained trace results. ";
        for (source,repeats) in [("earlier",65),("middle",64)] {
            super::super::import(&cfg,source,
                &[message("fact",format!("{paraphrase} {}",details.repeat(repeats)))],"earlier").unwrap();
        }
        super::super::import(&cfg,"superseded",&[message("obsolete",paraphrase.into())],"earlier").unwrap();
        super::super::import(&cfg,"export-alternates:earlier",&[message("fork",paraphrase.into())],"earlier").unwrap();
        super::super::import(&cfg,"substring",&[message("unrelated","The typewriter checked the clock.".into())],"earlier").unwrap();
        let copies=(0..96).map(|i|message(&format!("copy-{i}"),paraphrase.into())).collect::<Vec<_>>();
        super::super::import(&cfg,"newer",&copies,"latest").unwrap();
        policy::declare(&cfg,("superseded","obsolete"),Some(("newer","copy-95"))).unwrap();

        let goal="concurrent writers mutex";
        let (body,_)=super::super::hybrid::recall(&cfg,&json!({"goal":goal,"limit":3})).unwrap();
        let page:Value=serde_json::from_str(&body).unwrap();
        let rows=page["messages"].as_array().unwrap();
        let sources=|rows:&[Value]|rows.iter().map(|row|row["conversation"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        assert_eq!(sources(rows),["newer","middle","earlier"]);
        assert_eq!(rows[0]["message_id"],"copy-95");
        assert_eq!(page["semantic_status"],"not_indexed");
        assert!(rows.iter().all(|row|row["match_kind"]=="engineering_terminology" &&
            row["excerpt"].as_str().unwrap().contains(paraphrase)));
        assert_eq!(sources(&search(&cfg,goal,Some("newer"),3).unwrap()),["newer";4]);
        assert_eq!(sources(&search_assistant(&cfg,goal,3).unwrap()),["newer";4]);
    }
    #[test]
    fn shrinking_unicode_distractors_do_not_hide_later_joint_evidence(){
        let(_root,cfg)=super::super::tests::fixture();
        // Kelvin signs lowercase from three UTF-8 bytes to one. Earlier
        // pairs fit only in the folded view, not in the original excerpt.
        let body=format!("{}Simultaneously active writers used a mutex.",
            format!("writer {} mutex {}","K".repeat(90),"unrelated ".repeat(32)).repeat(12));
        super::super::import(&cfg,"older",&[super::super::Message{
            message_id:"fact".into(),role:"assistant".into(),text:body.clone()
        }],"earlier").unwrap();
        let rows=search_assistant(&cfg,"concurrent writers mutex",4).unwrap();
        assert_eq!(rows.len(),1,"{rows:?}");
        let offset=rows[0]["excerpt_offset"].as_u64().unwrap() as usize;
        let excerpt=rows[0]["excerpt"].as_str().unwrap();
        assert!(excerpt.contains("Simultaneously active writers used a mutex"),"{excerpt}");
        assert_eq!(&body[offset..offset+excerpt.len()],excerpt);
    }
    #[test]
    fn terminology_excerpt_contains_both_signals_and_original_offsets(){
        let(_root,cfg)=super::super::tests::fixture();
        let message=|id:&str,text:String|super::super::Message{message_id:id.into(),role:"assistant".into(),text};
        let body=format!("{} mutual exclusion {} Simultaneously active writers used a mutex.",
            "İ🚀 padding ".repeat(80),"ordinary unrelated material ".repeat(30));
        super::super::import(&cfg,"correct",&[message("fact",body.clone())],"earlier").unwrap();
        super::super::import(&cfg,"distant",&[message("distractor",format!("The writer was present. {} The lock was replaced.",
            "unrelated material ".repeat(80)))],"later").unwrap();
        let rows=search_assistant(&cfg,"concurrent writers mutex",4).unwrap();
        assert_eq!(rows.len(),1,"{rows:?}");
        assert_eq!(rows[0]["conversation"],"correct");
        let text=rows[0]["excerpt"].as_str().unwrap();
        let offset=rows[0]["excerpt_offset"].as_u64().unwrap() as usize;
        assert!(text.contains("Simultaneously active writers used a mutex"),"{text}");
        assert_eq!(&body[offset..offset+text.len()],text);
    }
    #[test]
    fn atomic_publication_matches_inflected_actions_not_unrelated_renames(){
        let(_root,cfg)=super::super::tests::fixture();
        let message=|id:&str,text:&str|super::super::Message{message_id:id.into(),role:"assistant".into(),text:text.into()};
        super::super::import(&cfg,"safe",&[message("fact","The writer renames a temporary file after synchronization.")],"earlier").unwrap();
        super::super::import(&cfg,"unrelated",&[message("distractor","The user renames the project directory.")],"later").unwrap();
        let rows=search_assistant(&cfg,"atomic publish",2).unwrap();
        assert_eq!(rows.len(),1,"{rows:?}");
        assert_eq!(rows[0]["conversation"],"safe");
        assert!(!has_alias("prerenamesuffix",&["renames"]));
    }
    #[test]
    fn whole_aliases_reject_substring_distractors_and_recover_older_record(){
        let (_root,cfg)=super::super::tests::fixture();
        let message=|id:&str,text:&str|super::super::Message{message_id:id.into(),role:"assistant".into(),text:text.into()};
        super::super::import(&cfg,"old",&[message("real","Simultaneously active writers used a mutex.")],"earlier").unwrap();
        for i in 0..5{
            super::super::import(&cfg,"new",&[message(&format!("d-{i}"),"The writer checked the clock.")],"later").unwrap();
        }
        let rows=search(&cfg,"concurrent writers mutex",None,2).unwrap();
        assert_eq!(rows.len(),1,"{rows:?}");
        assert_eq!(rows[0]["message_id"],"real");
        assert!(!has_alias("typewriter clock",&["writer","lock"]));
        assert!(has_alias("the writer's lock",&["writer"]));
        assert_eq!(normalized(" ÉTÉ--COLD START ")," été cold start ");
    }
}

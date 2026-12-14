//! Bounded FTS ranking with separate admission for joint evidence.
use super::{R,err};
use aho_corasick::AhoCorasick;
use memchr::memmem::{Finder,FinderRev};
use rusqlite::{Connection,params};
use std::{borrow::Cow,collections::{BTreeMap,BTreeSet}};

const POOL:usize=64;
const ANCHOR_PROBE_ROWS: usize = 4 * POOL;
const ANCHOR_PROBE_BYTES: usize = 8 * 1024 * 1024;
const SOURCE_PROBE_ROWS: usize = 16;
const SOURCE_PROBE_BYTES: usize = 4 * 1024 * 1024;

pub(super) fn anchor(term:&str,goal:Option<&str>)->bool{
    let mut has_letter=false;
    let mut has_digit=false;
    for b in term.bytes(){
        has_letter|=b.is_ascii_alphabetic();
        has_digit|=b.is_ascii_digit();
    }
    // Paths can have entirely non-ASCII components or consist of digits.
    // Only a rooted numeric path is unambiguous enough to be an anchor;
    // a bare number with a slash could be a date or a ratio.
    (has_letter&&has_digit)||(has_letter&&term.bytes().any(|b|matches!(b,b'/'|b'\\'|b'_'|b':'|b'+'|b'#'|b'.'|b'-')))
        || (term.contains(['/', '\\']) &&
            (term.chars().any(char::is_alphabetic) ||
                term.trim_start_matches(['.', '~']).starts_with(['/', '\\'])
                    && term.chars().any(char::is_numeric)))
        ||goal.is_some_and(|text|{
            ['"','`'].iter().any(|d|text.split(*d).skip(1).step_by(2).any(|p|p.trim().to_lowercase()==term))
        })
}
pub(super) fn fts_phrase(terms:&[String],operator:&str)->String{
    terms.iter().map(|t|format!("\"{}\"",t.replace('"',"\"\""))).collect::<Vec<_>>().join(operator)
}

fn joint_phrase(terms: &[String]) -> String {
    (0..terms.len() - 1)
        .map(|i| {
            let first = fts_phrase(&terms[i..i + 1], "");
            let rest = fts_phrase(&terms[i + 1..], " OR ");
            format!("({first} AND ({rest}))")
        })
        .collect::<Vec<_>>()
        .join(" OR ")
}
pub(super) fn anchor_boundary(body:&str,start:usize,end:usize)->bool{
    let token=|c:char|c.is_alphanumeric()||matches!(c,'_'|'-'|'/'|'\\'|'+'|'#');
    let left=body[..start].chars().next_back().is_some_and(token);
    let right=body[end..].chars().next().is_some_and(token);
    // A version/path suffix separated by a dot is not an exact match;
    // sentence punctuation after an identifier is still allowed.
    let dotted_prefix=body[..start].strip_suffix('.').and_then(|s|s.chars().next_back()).is_some_and(char::is_alphanumeric);
    let dotted_suffix=body[end..].strip_prefix('.').and_then(|s|s.chars().next()).is_some_and(char::is_alphanumeric);
    !(left||right||dotted_prefix||dotted_suffix)
}
// For long, repetitive records, enumerating every occurrence of a
// common term is wasted work: coverage counts each term only once.
// Independent prepared finders stop at the first accepted occurrence.
// Advance one byte on rejected anchors to retain overlapping matches;
// a valid UTF-8 needle can only match at a scalar boundary.
fn long_coverage(body:&str,finders:&[Finder<'_>],terms:&[String],anchored:u8)->u8{
    long_coverage_mask(body,finders,terms,anchored,((1u16<<terms.len())-1) as u8)
}
fn long_coverage_mask(body:&str,finders:&[Finder<'_>],terms:&[String],anchored:u8,mask:u8)->u8{
    let bytes=body.as_bytes();
    let mut matched=0;
    for (i,finder) in finders.iter().enumerate(){
        let bit=1u8<<i;
        if mask&bit==0{continue;}
        let mut start=0usize;
        while let Some(relative)=finder.find(&bytes[start..]){
            let at=start+relative;
            if anchored&bit==0||anchor_boundary(body,at,at+terms[i].len()){
                matched|=bit;break;
            }
            start=at+1;
        }
    }
    matched
}
// A candidate that lacks required exact anchors cannot survive ranking.
// On long logs check only those anchors first, and never search generic
// terms in rejected rows. Accepted rows retain the same distinct bits.
fn long_rank_coverage(body:&str,finders:&[Finder<'_>],terms:&[String],anchored:u8,required:u32)->u8{
    if required==0{return long_coverage(body,finders,terms,anchored);}
    let exact=long_coverage_mask(body,finders,terms,anchored,anchored);
    if exact.count_ones()<required{return exact;}
    exact|long_coverage_mask(body,finders,terms,anchored,!anchored)
}
fn short_coverage(body:&str,matcher:&AhoCorasick,terms:usize,anchored:u8)->u8{
    let mut matched=0u8;
    let all=((1u16<<terms)-1) as u8;
    for hit in matcher.find_overlapping_iter(body){
        let bit=1<<hit.pattern().as_usize();
        if matched&bit==0&&(anchored&bit==0||anchor_boundary(body,hit.start(),hit.end())){
            matched|=bit;
        }
        if matched==all{break;}
    }
    matched
}

/// Locate the strongest joint evidence that can fit in one original-text excerpt.
pub(super) struct EvidenceWindows<'a> {
    matcher: AhoCorasick,
    anchored: u8,
    terms: &'a [String],
    finders: Vec<Finder<'a>>,
}

// For exactly two present terms with stable lowercase offsets, only
// the first joint window can improve the original rank. Skip runs of
// repeated hits by finding the latest other match before each pivot.
// The inner Option is the exact result; outer None requests the general
// overlapping scan after a bounded number of alternating pivots.
fn pair_span(body:&str, terms:&[String], finders:&[Finder<'_>], anchored:u8, mask:u8, width:usize)
    ->Option<Option<(usize,usize)>>{
    let a=mask.trailing_zeros() as usize;
    let b=(mask & !(1<<a)).trailing_zeros() as usize;
    let ids=[a,b];
    let lens=ids.map(|i|terms[i].len());
    if lens.iter().any(|&n|n>width){return Some(None);}
    let reverse=ids.map(|i|FinderRev::new(terms[i].as_bytes()));
    let bytes=body.as_bytes();
    let valid=|i:usize,start:usize|anchored&(1<<ids[i])==0||anchor_boundary(body,start,start+lens[i]);
    let next=|i:usize,mut start:usize|->Option<usize>{
        while let Some(relative)=finders[ids[i]].find(bytes.get(start..)?) {
            let at=start+relative;
            if valid(i,at){return Some(at);}
            start=at+1;
        }
        None
    };
    let (Some(first),Some(second))=(next(0,0),next(1,0))else{return Some(None)};
    let mut positions=[first,second];
    for _ in 0..64{
        let earlier=usize::from(positions[0]+lens[0]>positions[1]+lens[1]);
        let later=1-earlier;
        let end=positions[later]+lens[later];
        let lower=end.saturating_sub(width);
        let mut upper=end;
        while let Some(relative)=reverse[earlier].rfind(&bytes[lower..upper]){
            let start=lower+relative;
            if valid(earlier,start){return Some(Some((start.min(positions[later]),end)));}
            // Reject this exact occurrence but retain overlapping ones.
            upper=start+lens[earlier]-1;
        }
        let Some(at)=next(earlier,end.saturating_sub(lens[earlier]-1))else{return Some(None)};
        positions[earlier]=at;
    }
    None
}

// Most Unicode text (including CJK, emoji and ordinary accented Latin)
// retains its UTF-8 scalar widths under lowercase. It needs no offset
// table at all. Equal total length alone is not sufficient: expanding
// and shrinking scalars can cancel each other out.
pub(super) fn stable_lowercase_offsets(body: &str, folded: &str) -> bool {
    body.len() == folded.len() && body.chars().all(|c| {
        let mut lower = c.to_lowercase();
        lower.next().is_some_and(|value| value.len_utf8() == c.len_utf8()) &&
            lower.next().is_none()
    })
}

// Lowercase ASCII logs and source text need no owned folded copy.
// Non-ASCII must retain Rust's full contextual lowercase behavior.
pub(super) fn fold_excerpt(body:&str,ascii:bool)->Cow<'_,str>{
    if ascii{
        if body.bytes().any(|b|b.is_ascii_uppercase()){
            Cow::Owned(body.to_ascii_lowercase())
        }else{
            Cow::Borrowed(body)
        }
    }else{
        Cow::Owned(body.to_lowercase())
    }
}

// An original scalar can lowercase to at most three UTF-8 scalars.
const MAX_FOLDED_SCALAR_BYTES: usize = 12;

fn lowercase_width(scalar: char) -> usize {
    if scalar.is_ascii() { 1 } else { scalar.to_lowercase().map(char::len_utf8).sum() }
}

// Overlapping Aho-Corasick matches arrive in end order. A later hit can
// start earlier, but its start is within one longest-pattern lookback.
// Keep only those recent original offsets, accepting the last original
// scalar in full even if a match ends inside its lowercase expansion.
pub(super) struct OriginalOffsets<'a> {
    body: &'a str,
    chars: std::str::CharIndices<'a>,
    folded_end: usize,
    recent: Vec<u32>,
}

impl<'a> OriginalOffsets<'a> {
    pub(super) fn new(body: &'a str, max_pattern_len: usize) -> Option<Self> {
        u32::try_from(body.len()).ok()?;
        let capacity = max_pattern_len.checked_add(MAX_FOLDED_SCALAR_BYTES)?.checked_next_power_of_two()?;
        Some(Self { body, chars: body.char_indices(), folded_end: 0, recent: vec![0; capacity] })
    }

    pub(super) fn span(&mut self, start: usize, end: usize) -> Option<(usize, usize)> {
        let mask = self.recent.len() - 1;
        let oldest = end.saturating_sub(self.recent.len() - MAX_FOLDED_SCALAR_BYTES);
        while self.folded_end < end {
            let (offset, scalar) = self.chars.next()?;
            let next = self.folded_end + lowercase_width(scalar);
            for byte in self.folded_end.max(oldest)..next {
                self.recent[byte & mask] = offset as u32;
            }
            self.folded_end = next;
        }
        if start < self.folded_end.saturating_sub(self.recent.len()) { return None; }
        let first = self.recent[start & mask] as usize;
        let last = self.recent[(end - 1) & mask] as usize;
        Some((first, last + self.body[last..].chars().next()?.len_utf8()))
    }

    fn folded_len(self) -> usize {
        self.folded_end + self.chars.map(|(_, scalar)| lowercase_width(scalar)).sum::<usize>()
    }
}

impl<'a> EvidenceWindows<'a> {
    pub(super) fn new(terms: &'a [String], goal: Option<&str>) -> R<Self> {
        let anchored = terms.iter().enumerate().fold(0, |bits, (i, term)| {
            bits | (u8::from(anchor(term, goal)) << i)
        });
        Ok(Self { matcher: AhoCorasick::new(terms).map_err(err)?, anchored, terms,
            finders: terms.iter().map(|term|Finder::new(term.as_bytes())).collect() })
    }

    pub(super) fn best_span(&self,body:&str,width:usize)->Option<(usize,usize)>{
        self.best_span_ranked(body,width,None)
    }

    pub(super) fn best_span_ranked(&self, body: &str, width: usize, matched: Option<u8>) -> Option<(usize, usize)> {
        if body.len() <= width {
            return None;
        }
        let ascii = body.is_ascii();
        let folded = fold_excerpt(body,ascii);
        let mut original_offsets = if ascii || stable_lowercase_offsets(body, &folded) {
            None
        } else {
            Some(OriginalOffsets::new(body, self.matcher.max_pattern_len())?)
        };
        if original_offsets.is_none() && folded.len()>=4096 && matched==Some(2){
            // Verify the hint against the actual original text, not only
            // the stored derived fold. No semantic change on stale folds.
            let mask=long_coverage(&folded,&self.finders,self.terms,self.anchored);
            if mask.count_ones()==2 {
                if let Some(result)=pair_span(&folded,self.terms,&self.finders,self.anchored,mask,width){
                    return result;
                }
            }
        }
        let all = (self.anchored.count_ones(), self.terms.len());
        let mut latest = [None; 8];
        let mut best = (0, 0);
        let mut span = None;
        for hit in self.matcher.find_overlapping_iter(folded.as_ref()) {
            let pattern = hit.pattern().as_usize();
            if self.anchored & (1 << pattern) != 0 && !anchor_boundary(&folded, hit.start(), hit.end()) {
                continue;
            }
            let (start, end) = if let Some(offsets) = &mut original_offsets {
                offsets.span(hit.start(), hit.end())?
            } else {
                (hit.start(), hit.end())
            };
            latest[pattern] = Some(start);
            let mut earliest = end;
            let mut count = (0, 0);
            for (index, prior) in latest[..self.terms.len()].iter().enumerate() {
                if let Some(prior) = prior.filter(|prior| end - prior <= width) {
                    earliest = earliest.min(prior);
                    count.0 += u32::from(self.anchored & (1 << index) != 0);
                    count.1 += 1;
                }
            }
            if count > best {
                best = count;
                span = Some((earliest, end));
                if count == all {
                    break;
                }
            }
        }
        // Preserve the defensive check for any future contextual rule
        // that produces different aggregate widths from scalar folding.
        let span = span.filter(|_| best.1 > 1)?;
        if original_offsets.is_some_and(|offsets| offsets.folded_len() != folded.len()) {
            return None;
        }
        Some(span)
    }
}

struct Hit{ id:i64,conversation:String,terms:u8,anchors:u8,bm_rank:usize }

pub(super) struct ResultPage{
    pub ids:Vec<i64>,
    pub matches:BTreeMap<i64,u8>,
    pub clipped:bool,
}
pub(super) fn rank(conn:&Connection,conversation:Option<&str>,terms:&[String],goal:Option<&str>,
    current_filter:&str,limit:u64)->R<ResultPage>{
    let anchored=terms.iter().enumerate().fold(0u8,|bits,(i,t)|bits|(u8::from(anchor(t,goal))<<i));
    let scope=if conversation.is_some(){"n.conversation=?2"}else{"?2 IS NULL AND n.conversation NOT GLOB 'export-alternates:*'"};
    let filtered=format!("SELECT n.id FROM transcript_fts JOIN transcript_messages n ON n.id=transcript_fts.rowid
        WHERE transcript_fts MATCH ?1 AND {scope}{current_filter}");
    let order="ORDER BY transcript_fts.rank ASC,n.id DESC LIMIT ?3";
    let query=format!("{filtered} {order}");
    let mut stmt=conn.prepare_cached(&query).map_err(err)?;
    // Explicit goals with multiple exact identifiers need a joint
    // candidate lane. Otherwise frequent single-anchor hits can crowd
    // the relevant message out before boundary verification.
    let strict=goal.is_some()&&anchored.count_ones()>1;
    let anchor_phrase = || {
        let required: Vec<_> = terms.iter().enumerate().filter(|(i,_)|anchored&(1<<i)!=0)
            .map(|(_, term)| term.clone()).collect();
        fts_phrase(&required, if strict { " AND " } else { " OR " })
    };
    let (mut ids,mut clipped)=if strict{
        let mut ids=stmt.query_map(params![anchor_phrase(),conversation,POOL+1],|r|r.get::<_,i64>(0)).map_err(err)?
            .collect::<rusqlite::Result<Vec<_>>>().map_err(err)?;
        let clipped=ids.len()>POOL;
        ids.truncate(POOL);
        (ids,clipped)
    }else if terms.len()==1{
        let cap=if anchored==0{limit as usize}else{POOL};
        let mut ids=stmt.query_map(params![fts_phrase(terms," OR "),conversation,cap+1],|r|r.get::<_,i64>(0)).map_err(err)?
            .collect::<rusqlite::Result<Vec<_>>>().map_err(err)?;
        let clipped=ids.len()>cap;
        ids.truncate(cap);
        (ids,clipped)
    }else{
        let broad=stmt.query_map(params![fts_phrase(terms," OR "),conversation,POOL+1],|r|r.get::<_,i64>(0)).map_err(err)?
            .collect::<rusqlite::Result<Vec<_>>>().map_err(err)?;
        let clipped=broad.len()>POOL;
        // Every AND match is already in an unsaturated OR pool. Do not
        // execute another FTS search or deduplicate its identical IDs.
        if !clipped {
            (broad,false)
        }else{
        let exact=stmt.query_map(params![fts_phrase(terms," AND "),conversation,limit.min(16)],|r|r.get::<_,i64>(0)).map_err(err)?
            .collect::<rusqlite::Result<Vec<_>>>().map_err(err)?;
        // A long, older message can contain several query terms and still
        // lose to many short repetitions of one common term under BM25.
        // Probe for joint evidence only when the primary pool was saturated
        // and there aren't enough full co-occurrences to fill the page.
        let joint = if exact.len() < limit as usize && (terms.len() > 2 || anchored != 0) {
            let phrase = if anchored != 0 {
                let anchor = anchored.trailing_zeros() as usize;
                fts_phrase(&terms[anchor..anchor + 1], "")
            } else {
                joint_phrase(terms)
            };
            stmt.query_map(params![phrase, conversation, POOL], |r| r.get::<_, i64>(0)).map_err(err)?
                .collect::<rusqlite::Result<Vec<_>>>().map_err(err)?
        } else {
            Vec::new()
        };
        let mut known=BTreeSet::new();
        let ids=broad.into_iter().take(POOL).chain(exact).chain(joint).filter(|n|known.insert(*n)).collect();
        (ids,clipped)
        }
    };
    if ids.is_empty(){return Ok(ResultPage{ids,matches:BTreeMap::new(),clipped});}
    if terms.len()==1&&anchored==0{
        ids.truncate(limit as usize);
        let matches=ids.iter().copied().map(|id|(id,1)).collect();
        return Ok(ResultPage{ids,matches,clipped});
    }
    let matcher=AhoCorasick::new(terms).map_err(err)?;
    let finders=terms.iter().map(|t|Finder::new(t.as_bytes())).collect::<Vec<_>>();
    let mut fetch=conn.prepare_cached("SELECT n.id,n.conversation,n.body_fold FROM json_each(?1) pool
        JOIN transcript_messages n ON n.id=pool.value ORDER BY pool.key").map_err(err)?;
    let required_anchors = if strict { anchored.count_ones() } else { u32::from(anchored != 0) };
    let mut score = |candidates: &[i64], mut bm_rank: usize, mut remaining: usize| -> R<(Vec<Hit>, bool)> {
        let pool = serde_json::to_string(candidates).map_err(err)?;
        let mut rows = fetch.query([pool]).map_err(err)?;
        let mut hits = Vec::with_capacity(candidates.len());
        while let Some(row) = rows.next().map_err(err)? {
            let body = row.get_ref(2).map_err(err)?.as_str().map_err(err)?;
            let Some(left) = remaining.checked_sub(body.len()) else { return Ok((hits, true)); };
            remaining = left;
            // Distinct matches outrank repetition. BM25 resolves ties.
            let matched = if body.len() >= 4096 { long_rank_coverage(body, &finders, terms, anchored,required_anchors) }
                else { short_coverage(body, &matcher, terms.len(), anchored) };
            let anchors = (matched & anchored).count_ones();
            if anchors >= required_anchors {
                hits.push(Hit { id: row.get(0).map_err(err)?, conversation: row.get(1).map_err(err)?,
                    terms: matched.count_ones() as u8, anchors: anchors as u8, bm_rank });
            }
            bm_rank += 1;
        }
        Ok((hits, false))
    };
    let (mut scored, _) = score(&ids, 0, usize::MAX)?;
    if anchored != 0 && clipped && scored.len() < limit as usize && scored.len() < ids.len() {
        // Trigram candidates also admit identifier prefixes and versioned
        // suffixes. Probe farther only when boundary verification depleted
        // a saturated pool. Reuse the exact scope and revision filters.
        let candidates = stmt.query_map(params![anchor_phrase(),conversation,ANCHOR_PROBE_ROWS+1],|r|r.get::<_,i64>(0))
            .map_err(err)?.collect::<rusqlite::Result<Vec<_>>>().map_err(err)?;
        let capped = candidates.len() > ANCHOR_PROBE_ROWS;
        let known: BTreeSet<_> = ids.iter().copied().collect();
        let next: Vec<_> = candidates.into_iter().take(ANCHOR_PROBE_ROWS).filter(|id| !known.contains(id)).collect();
        let (rescued, byte_capped) = score(&next, ids.len(), ANCHOR_PROBE_BYTES)?;
        scored.extend(rescued);
        clipped = capped || byte_capped;
    }
    if conversation.is_none() && anchored == 0 && limit > 1 && clipped
        && let Some(best) = scored.iter().map(|hit| usize::from(hit.terms)).max()
        && best >= terms.len().div_ceil(2).max(2)
    {
        // Repeats from one conversation can fill both candidate pools.
        // Give other conversations a chance at the strongest evidence tier,
        // including a useful partial match when no full co-occurrence fits.
        let tier = scored.iter().filter(|hit| usize::from(hit.terms) == best);
        let represented: BTreeSet<_> = tier.clone().map(|hit| hit.conversation.as_str()).collect();
        if tier.count() >= limit as usize && represented.len() < limit as usize {
            let phrase = if best == terms.len() { fts_phrase(terms, " AND ") }
                else { joint_phrase(terms) };
            let sql = format!("{filtered} AND n.conversation NOT IN (SELECT value FROM json_each(?4)) {order}");
            let mut probe = conn.prepare_cached(&sql).map_err(err)?;
            let sources = serde_json::to_string(&represented).map_err(err)?;
            let next = probe.query_map(params![phrase, conversation,
                SOURCE_PROBE_ROWS, sources], |row| row.get::<_,i64>(0)).map_err(err)?
                .collect::<rusqlite::Result<Vec<_>>>().map_err(err)?;
            if !next.is_empty() {
                let (rescued, _) = score(&next, ids.len(), SOURCE_PROBE_BYTES)?;
                scored.extend(rescued.into_iter().filter(|hit| usize::from(hit.terms) >= best));
            }
        }
    }
    scored.sort_unstable_by(|a,b|b.anchors.cmp(&a.anchors).then_with(||b.terms.cmp(&a.terms)).then_with(||a.bm_rank.cmp(&b.bm_rank)));
    let mut chosen=Vec::with_capacity(limit as usize);
    let mut extra=Vec::new();
    let best=scored.first().map(|h|(h.anchors,h.terms));
    let mut seen=BTreeSet::new();
    // Diversify only the highest-evidence tier and only for cross-chat
    // queries. A low-quality hit cannot jump ahead of stronger evidence.
    for hit in scored{
        if conversation.is_none()&&best==Some((hit.anchors,hit.terms))&&!seen.insert(hit.conversation.clone()){
            extra.push(hit);
        }else{
            if best!=Some((hit.anchors,hit.terms))&&!extra.is_empty(){chosen.append(&mut extra);}
            chosen.push(hit);
        }
    }
    chosen.append(&mut extra);
    clipped|=chosen.len()>limit as usize;
    chosen.truncate(limit as usize);
    Ok(ResultPage{ids:chosen.iter().map(|h|h.id).collect(),
        matches:chosen.into_iter().map(|h|(h.id,h.terms)).collect(),clipped})
}

#[cfg(test)]
mod tests{
    use super::*;

    #[test]
    fn crowded_full_literal_pool_recovers_older_conversations() {
        let (_root, cfg) = super::super::tests::fixture();
        let message = |id: &str, text: String| super::super::Message {
            message_id: id.into(), role: "assistant".into(), text,
        };
        let details = "Earlier investigation notes reviewed the retained rendering behavior. ";
        for (source, id, count) in [("earlier", "retained", 65), ("middle", "measured", 64)] {
            let body = format!("The renderer staging buffer {id} device output. {}", details.repeat(count));
            super::super::import(&cfg, source, &[message(id, body)], "earlier").unwrap();
        }
        for (source, text) in [
            ("superseded", "renderer staging buffer"),
            ("export-alternates:earlier", "renderer staging buffer"),
            ("partial", "renderer staging"),
        ] {
            super::super::import(&cfg, source, &[message("excluded", text.into())], "earlier").unwrap();
        }
        let copies = (0..POOL + 32).map(|i| message(&format!("copy-{i}"),
            "renderer staging buffer".into())).collect::<Vec<_>>();
        super::super::import(&cfg, "newer", &copies, "latest").unwrap();
        super::super::policy::declare(&cfg, ("superseded", "excluded"), Some(("newer", "copy-95"))).unwrap();

        let lookup = |source| {
            let mut args = serde_json::json!({"scope":"hybrid","goal":"renderer staging buffer","limit":3});
            if let Some(source) = source { args["conversation"] = serde_json::json!(source); }
            let (page, clipped) = super::super::hybrid::recall(&cfg, &args).unwrap();
            assert!(clipped);
            serde_json::from_str::<serde_json::Value>(&page).unwrap()
        };
        let sources = |page: &serde_json::Value| page["messages"].as_array().unwrap().iter()
            .map(|row| row["conversation"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        let page = lookup(None);
        assert_eq!(sources(&page), ["newer", "middle", "earlier"]);
        assert_eq!(page["messages"][0]["message_id"], "copy-95");
        assert_eq!(page["semantic_status"], "not_needed");
        assert_eq!(page["semantic_skip_reason"], "complete_literal_page");
        let scoped = lookup(Some("newer"));
        assert_eq!(sources(&scoped), ["newer"; 3]);
        assert_eq!(scoped["messages"][0]["message_id"], "copy-95");
    }

    #[test]
    fn crowded_partial_literal_pool_recovers_equal_older_evidence() {
        let (_root, cfg) = super::super::tests::fixture();
        let message = |id: &str, text: String| super::super::Message {
            message_id: id.into(), role: "assistant".into(), text,
        };
        let filler = "Routine logs listed the stable firmware revision used for qualification. ";
        for (source, text) in [
            ("earlier", format!("The atlas texture measured around 33 MB. {}", filler.repeat(60))),
            ("middle", format!("Texture rollover temporarily copied the image. {}", filler.repeat(68))),
            ("weak", "The atlas output was written to a scratch file.".into()),
            ("superseded", "Texture rollover.".into()),
            ("export-alternates:earlier", "Texture rollover.".into()),
        ] {
            super::super::import(&cfg, source, &[message("answer", text)], "earlier").unwrap();
        }
        let repeats = (0..100).map(|i| message(&format!("copy-{i}"), "atlas texture.".into()))
            .collect::<Vec<_>>();
        super::super::import(&cfg, "repeated", &repeats, "recent").unwrap();
        super::super::policy::declare(&cfg, ("superseded", "answer"), Some(("earlier", "answer"))).unwrap();

        let goal = "atlas texture rollover";
        for scope in ["hybrid", "transcript"] {
            let lookup = |source: Option<&str>| {
                let mut args = serde_json::json!({"scope":scope,"goal":goal,"limit":3});
                if let Some(source) = source {
                    args["conversation"] = serde_json::json!(source);
                }
                let result = if scope == "hybrid" {
                    super::super::hybrid::recall(&cfg, &args)
                } else {
                    args["ranked"] = serde_json::json!(true);
                    args["coverage_ranked"] = serde_json::json!(true);
                    args["current_only"] = serde_json::json!(true);
                    super::super::recall(&cfg, &args)
                };
                let (body, clipped) = result.unwrap();
                assert!(clipped);
                serde_json::from_str::<serde_json::Value>(&body).unwrap()
            };
            let page = lookup(None);
            let matches = page["messages"].as_array().unwrap();
            assert_eq!(matches.len(), 3);
            assert!(matches.iter().all(|row| row["matched_terms"] == 2));
            let sources = matches.iter().map(|row| row["conversation"].as_str().unwrap())
                .collect::<BTreeSet<_>>();
            assert_eq!(sources, BTreeSet::from(["earlier", "middle", "repeated"]));
            let scoped = lookup(Some("repeated"));
            assert!(scoped["messages"].as_array().unwrap().iter()
                .all(|row| row["conversation"] == "repeated"));
        }
    }

    #[test]
    fn crowded_prefix_hits_do_not_hide_older_exact_identifiers() {
        let (_root, cfg) = super::super::tests::fixture();
        let message = |id: &str, text: String| super::super::Message {
            message_id: id.into(), role: "assistant".into(), text,
        };
        let original = format!("{} CFX-173 and RC999 verified the release receipt.", "Earlier reporting detail. ".repeat(380));
        super::super::import(&cfg, "older", &[message("receipt", original)], "earlier").unwrap();
        let distractors: Vec<_> = (0..96).map(|i| {
            message(&format!("near-{i}"), "CFX-1739 RC9999 RC5555 passed setup. ".repeat(12))
        }).collect();
        super::super::import(&cfg, "repetitive", &distractors, "later").unwrap();

        for goal in ["CFX-173", "Find CFX-173 and RC999", "Find CFX-173 setup", "Confirm the CFX-173 receipt"] {
            let (result, _) = super::super::hybrid::recall(&cfg,
                &serde_json::json!({"scope": "hybrid", "goal": goal, "limit": 2})).unwrap();
            let page: serde_json::Value = serde_json::from_str(&result).unwrap();
            let rows = page["messages"].as_array().unwrap();
            assert_eq!(rows.len(), 1, "{goal}: {page}");
            assert_eq!(rows[0]["message_id"], "receipt");
            assert!(rows[0]["excerpt"].as_str().unwrap().contains("verified the release receipt"));
        }

        let (absent, _) = super::super::hybrid::recall(&cfg,
            &serde_json::json!({"scope": "hybrid", "goal": "Find CFX-173 and RC555", "limit": 2})).unwrap();
        let absent: serde_json::Value = serde_json::from_str(&absent).unwrap();
        assert_eq!(absent["messages"], serde_json::json!([]));
        assert_eq!(absent["semantic_status"], "exact_required");
        assert_eq!(absent["more_matches"], false);
    }

    #[test]
    fn path_goals_recover_only_the_exact_current_evidence() {
        let (_root, cfg) = super::super::tests::fixture();
        let insert = |conversation: &str, text: String| {
            let message = super::super::Message {
                message_id: "result".into(), role: "assistant".into(), text,
            };
            super::super::import(&cfg, conversation, &[message], "recorded").unwrap();
        };
        for (kind, path) in [
            ("absolute", "/opt/Build/receipt.txt"),
            ("relative", "../staging/out/"),
            ("unc", r"\\buildnas\leases\cache.bin"),
        ] {
            let active = format!("current-{kind}");
            let stale = format!("stale-{kind}");
            let other = format!("other-{kind}");
            insert(&active, format!("The checked result was recorded at {path}."));
            insert(&stale, format!("The invalidated result referred to {path}."));
            insert(&other, format!("The fixture compared host{path} and {path}suffix."));
            super::super::policy::declare(&cfg, (&stale, "result"), Some((&active, "result"))).unwrap();
            let goal = format!("Find \"{path}\"");
            for scope in ["hybrid", "transcript"] {
                let lookup = |conversation| {
                    let mut args = serde_json::json!({"scope":scope,"goal":goal,"limit":3});
                    if let Some(source) = conversation { args["conversation"] = serde_json::json!(source); }
                    let result = if scope == "hybrid" {
                        super::super::hybrid::recall(&cfg, &args)
                    } else {
                        args["ranked"] = serde_json::json!(true);
                        args["coverage_ranked"] = serde_json::json!(true);
                        args["current_only"] = serde_json::json!(true);
                        super::super::recall(&cfg, &args)
                    };
                    serde_json::from_str::<serde_json::Value>(&result.unwrap().0).unwrap()
                };
                for source in [None, Some(active.as_str())] {
                    let page = lookup(source);
                    let rows = page["messages"].as_array().unwrap();
                    assert_eq!(rows.len(), 1, "{scope}, {path}: {page}");
                    assert_eq!(rows[0]["conversation"], active.as_str());
                }
                assert_eq!(lookup(Some(other.as_str()))["messages"], serde_json::json!([]));
            }
        }
    }

    #[test]
    fn unicode_and_numeric_paths_require_whole_matches() {
        let (_root, cfg) = super::super::tests::fixture();
        let insert = |conversation: &str, text: String| {
            let message = super::super::Message {
                message_id: "answer".into(), role: "assistant".into(), text,
            };
            super::super::import(&cfg, conversation, &[message], "now").unwrap();
        };
        assert!(!anchor("2026/12", None));
        assert!(!anchor("資料", None));
        for (kind, path) in [
            ("absolute", "/資料/設定"),
            ("relative", "目录/文件"),
            ("network", r"\\資料\設定"),
            ("numeric", "/2026/12"),
            ("parent", "../90/03/"),
        ] {
            let wanted = format!("current-{kind}");
            let prefix = format!("prefix-{kind}");
            let suffix = format!("suffix-{kind}");
            let old = format!("old-{kind}");
            insert(&wanted, format!("The validated receipt was filed at {path}."));
            insert(&prefix, format!("An earlier ordering used archive/{path}."));
            insert(&suffix, format!("Another result used {path}backup."));
            insert(&old, format!("The rejected output was filed at {path}."));
            super::super::policy::declare(&cfg, (&old, "answer"), Some((&wanted, "answer"))).unwrap();
            for scope in ["hybrid", "transcript"] {
                let lookup = |source: Option<&str>| {
                    let mut args = serde_json::json!({"scope":scope,"goal":path,"limit":3});
                    if let Some(source) = source {
                        args["conversation"] = serde_json::json!(source);
                    }
                    let result = if scope == "hybrid" {
                        super::super::hybrid::recall(&cfg, &args)
                    } else {
                        args["ranked"] = serde_json::json!(true);
                        args["coverage_ranked"] = serde_json::json!(true);
                        args["current_only"] = serde_json::json!(true);
                        super::super::recall(&cfg, &args)
                    };
                    serde_json::from_str::<serde_json::Value>(&result.unwrap().0).unwrap()
                };
                for source in [None, Some(wanted.as_str())] {
                    let page = lookup(source);
                    let rows = page["messages"].as_array().unwrap();
                    assert_eq!(rows.len(), 1, "{scope}, {path}: {page}");
                    assert_eq!(rows[0]["conversation"], wanted.as_str());
                }
                for source in [&prefix, &suffix, &old] {
                    assert_eq!(lookup(Some(source.as_str()))["messages"], serde_json::json!([]));
                }
            }
        }
    }

    #[test]
    fn a_saturated_anchor_probe_reports_that_more_candidates_exist() {
        let (_root, cfg) = super::super::tests::fixture();
        let distractors: Vec<_> = (0..ANCHOR_PROBE_ROWS + 4).map(|i| super::super::Message {
            message_id: format!("near-{i}"), role: "assistant".into(), text: "DZE-42009 passed setup.".into(),
        }).collect();
        super::super::import(&cfg, "repetitive", &distractors, "later").unwrap();
        let (result, clipped) = super::super::hybrid::recall(&cfg,
            &serde_json::json!({"scope": "hybrid", "goal": "DZE-4200", "limit": 1})).unwrap();
        let page: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert!(clipped);
        assert_eq!(page["messages"], serde_json::json!([]));
        assert_eq!(page["more_matches"], true);
    }

    #[test]
    fn pair_window_fast_path_matches_overlapping_reference(){
        // Deliberately include overlapping terms, adjacent matches,
        // invalid exact anchors and different UTF-8 byte widths.
        let fixtures=[
            (["aba","bab","missing"],"ababa x bab aba",None),
            (["renderer","qz-4100","missing"],"qz-41009 renderer qz-4100. x-qz-4100 renderer QZ-4100",None),
            (["été","東京","missing"],"ÉTÉ 東京 東京 ÉTÉ",None),
            (["foo","foobar","missing"],"foobar foo foobar",None),
            (["foo","bar","missing"],"foo x bar foo bar",Some("find `foo` and `bar`")),
        ];
        for (words,pattern,goal) in fixtures {
            let terms=words.map(str::to_owned);
            let windows=EvidenceWindows::new(&terms,goal).unwrap();
            let mut seed=42u32;
            for n in 0..64 {
                seed=seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let body=format!("{} {pattern} {} {pattern} {}",
                    "x".repeat(4096+(seed as usize%37)), " ".repeat(n), "🚀".repeat(n));
                let folded=body.to_lowercase();
                let mask=long_coverage(&folded,&windows.finders,&terms,windows.anchored);
                assert_eq!(mask.count_ones(),2);
                for width in [1,3,7,12,32,256,2048]{
                    assert_eq!(windows.best_span_ranked(&body,width,Some(2)),windows.best_span(&body,width),
                        "{words:?} width {width} fixture {n}");
                }
            }
        }
        // Thousands of common hits with one late exact identifier.
        let terms=["renderer","cfx-173","missingword"].map(str::to_owned);
        let windows=EvidenceWindows::new(&terms,None).unwrap();
        let body=format!("{} CFX-173","renderer renderer diagnostic ÉTÉ 東京 🚀 ".repeat(1024));
        assert_eq!(windows.best_span_ranked(&body,2048,Some(2)),windows.best_span(&body,2048));
        // Variable-width folds must retain the original coordinates.
        let body=format!("{} CFX-173 renderer","İK renderer ".repeat(1024));
        assert_eq!(windows.best_span_ranked(&body,2048,Some(2)),windows.best_span(&body,2048));
    }
    #[test]
    fn joint_window_measures_original_bytes_and_requires_anchor_boundaries() {
        let terms = ["i\u{307}stanbul".to_owned(), "qz-4100".to_owned()];
        let windows = EvidenceWindows::new(&terms, None).unwrap();
        let body = format!("QZ-41009 İSTANBUL {} QZ-4100 {} İSTANBUL {} QZ-4100 and İSTANBUL",
            " 🚀 ".repeat(80), "K".repeat(90), " é ".repeat(100));
        let (start, end) = windows.best_span(&body, 256).unwrap();
        assert_eq!(&body[start..end], "QZ-4100 and İSTANBUL");
    }

    #[test]
    fn lowercase_ascii_excerpts_borrow_original_without_changing_case_fold(){
        assert!(matches!(fold_excerpt("renderer logs 0x23de",true),Cow::Borrowed(_)));
        assert!(matches!(fold_excerpt("Renderer logs",true),Cow::Owned(_)));
        for body in ["renderer logs","Renderer logs","ÉTÉ 東京","ΟΣ","İK"]{
            assert_eq!(fold_excerpt(body,body.is_ascii()),body.to_lowercase());
        }
    }
    #[test]
    fn width_stable_unicode_uses_direct_offsets_and_balanced_width_changes_do_not(){
        let stable = format!("{} QZ-4100 and ÉTÉ", "東京 🚀 Éé Σσ ".repeat(80));
        assert!(stable_lowercase_offsets(&stable,&stable.to_lowercase()));
        let terms=["qz-4100".to_owned(),"été".to_owned()];
        let (a,b)=EvidenceWindows::new(&terms,None).unwrap().best_span(&stable,256).unwrap();
        assert_eq!(&stable[a..b],"QZ-4100 and ÉTÉ");
        let balanced = format!("{} QZ-4100 and ÉTÉ","İİK ".repeat(80));
        let folded=balanced.to_lowercase();
        assert_eq!(balanced.len(),folded.len());
        assert!(!stable_lowercase_offsets(&balanced,&folded));
        let (a,b)=EvidenceWindows::new(&terms,None).unwrap().best_span(&balanced,256).unwrap();
        assert_eq!(&balanced[a..b],"QZ-4100 and ÉTÉ");
    }

    #[test]
    fn variable_width_offsets_match_full_map_with_bounded_storage() {
        let longest = format!("{} end", "abc ".repeat(31));
        let lower_filler = "İİK ΟΣ déjà 🚀 ";
        let body = format!("İtaly {lower_filler}{} {longest} {} {lower_filler}İstanbul Kelvin",
            lower_filler.repeat(2048), "K∞".repeat(2048));
        let folded = body.to_lowercase();
        let matcher = AhoCorasick::new(["abc", "i\u{307}", "\u{307}taly", "end",
            &longest, "i\u{307}stanbul", "kelvin", "🚀"]).unwrap();
        let mut reference = Vec::new();
        for (offset, scalar) in body.char_indices() {
            reference.extend(std::iter::repeat_n(offset, lowercase_width(scalar)));
        }
        let mut positions = OriginalOffsets::new(&body, matcher.max_pattern_len()).unwrap();
        assert_eq!(positions.recent.len() * std::mem::size_of::<u32>(), 1024);
        let mut prior_start = 0;
        let mut visited_backtrack = false;
        for hit in matcher.find_overlapping_iter(&folded) {
            let last = reference[hit.end() - 1];
            let expected = (reference[hit.start()], last + body[last..].chars().next().unwrap().len_utf8());
            assert_eq!(positions.span(hit.start(), hit.end()), Some(expected));
            visited_backtrack |= hit.start() < prior_start;
            prior_start = hit.start();
        }
        assert!(visited_backtrack, "an overlapping match must be able to start earlier");
        assert_eq!(positions.folded_len(), folded.len());
    }

    #[test]
    fn distinct_coverage_matches_overlapping_reference(){
        let terms=["renderer","cfx-173","été","aba","aba-aba","rc999","🚀","missing"]
            .map(str::to_owned);
        let finders=terms.iter().map(|t|Finder::new(t.as_bytes())).collect::<Vec<_>>();
        let matcher=AhoCorasick::new(&terms).unwrap();
        let cases=[
            "renderer renderer CFX-173 cfx-173x x-cfx-173 cfx-173. cfx-173.1",
            "été éété été 🚀 aba-aba-aba rc999.1 rc999",
            "ababa aba-aba/aba-aba aba-aba. renderer",
            "nothing matched",
        ];
        for text in cases{
            let body=text.to_lowercase();
            for anchored in 0..=255u8{
                let mut reference=0;
                for hit in matcher.find_overlapping_iter(&body){
                    let bit=1u8<<hit.pattern().as_usize();
                    if anchored&bit==0||anchor_boundary(&body,hit.start(),hit.end()){reference|=bit;}
                }
                assert_eq!(long_coverage(&body,&finders,&terms,anchored),reference);
                assert_eq!(short_coverage(&body,&matcher,terms.len(),anchored),reference);
                for required in [u32::from(anchored!=0),anchored.count_ones()]{
                    let optimized=long_rank_coverage(&body,&finders,&terms,anchored,required);
                    assert_eq!((optimized&anchored).count_ones()>=required,(reference&anchored).count_ones()>=required);
                    if (reference&anchored).count_ones()>=required{assert_eq!(optimized,reference);}
                }
            }
        }
    }
}

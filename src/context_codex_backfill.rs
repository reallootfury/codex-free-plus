//! Read-only client of an explicitly selected, trusted local Codex app-server.
//! Never starts a turn, resumes a thread, answers approval requests, or opens
//! the host's private session files. A page is validated before it is committed.
use super::{R,Message,err,label,validate,codex_item_messages,import_in,archive,present,SCHEMA,insert_messages};
use crate::types::AppConfig;
use rusqlite::{Connection,OptionalExtension,TransactionBehavior,params};
use serde_json::{Value,json};
use std::{collections::BTreeSet,io::Write,path::Path,process::Stdio,time::Duration};
use tokio::{io::{AsyncBufReadExt,AsyncReadExt,AsyncWriteExt,BufReader},process::{Child,ChildStdin,ChildStdout,Command},time::timeout};

const MAX_RESPONSE:u64=16*1024*1024;
const MAX_CURSOR:usize=4096;
pub(super) const PAGE_TURNS:u32=4;
const PAGE_ITEMS: u32 = 16;
const MAX_ITEM_PAGES: usize = 1024;
const DEADLINE:Duration=Duration::from_secs(30);
const PROGRESS_SCHEMA:&str="
CREATE TABLE IF NOT EXISTS transcript_backfill_progress(
 conversation TEXT PRIMARY KEY, revision TEXT NOT NULL, cursor TEXT,
 pages INTEGER NOT NULL, blocked_active INTEGER NOT NULL,
 updated_at TEXT NOT NULL
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS transcript_backfill_delete AFTER DELETE ON transcript_messages
 BEGIN DELETE FROM transcript_backfill_progress WHERE conversation=OLD.conversation; END;";

#[derive(Debug,Clone,PartialEq,Eq)]
struct Progress{
    revision:String,
    cursor:Option<String>,
    pages:u64,
    blocked_active:bool,
}
fn progress_present(conn:&Connection)->R<bool>{
    conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transcript_backfill_progress')",[],|r|r.get(0)).map_err(err)
}
fn load_progress(conn:&Connection,conversation:&str)->R<Option<Progress>>{
    if !progress_present(conn)?{return Ok(None);}
    let row=conn.prepare_cached("SELECT revision,cursor,pages,blocked_active FROM transcript_backfill_progress WHERE conversation=?1").map_err(err)?
        .query_row([conversation],|r|Ok(Progress{revision:r.get(0)?,cursor:r.get(1)?,pages:r.get(2)?,blocked_active:r.get(3)?})).optional().map_err(err)?;
    if let Some(p)=&row{
        cursor_value(&json!(p.cursor))?;
        if p.pages==0||p.revision.len()!=64{return Err("Invalid saved history progress".into());}
    }
    Ok(row)
}
pub(super) fn progress_status(conn:&Connection,conversation:&str)->R<Option<Value>>{
    Ok(load_progress(conn,conversation)?.map(|p|json!({"pages_committed":p.pages,
        "has_continuation":p.cursor.is_some(),"blocked_on_active":p.blocked_active,
        "last_sweep_exhausted":p.cursor.is_none()&&!p.blocked_active})))
}
pub(super) fn delete_progress(conn:&Connection,conversation:&str)->R<()>{
    if progress_present(conn)?{
        conn.execute("DELETE FROM transcript_backfill_progress WHERE conversation=?1",[conversation]).map_err(err)?;
    }
    super::follow::delete_progress(conn,conversation)?;
    Ok(())
}
fn commit_progress(conn:&mut Connection,conversation:&str,page:&Page,expected:Option<&Progress>,
    start:&Option<String>,pages:u64)->R<(usize,Progress)>{
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    if !present(&tx)?{tx.execute_batch(SCHEMA).map_err(err)?;}
    if !progress_present(&tx)?{tx.execute_batch(PROGRESS_SCHEMA).map_err(err)?;}
    if load_progress(&tx,conversation)?.as_ref()!=expected{
        return Err("History progress changed concurrently; retry from the saved checkpoint".into());
    }
    let now=chrono::Utc::now().to_rfc3339();
    let inserted=insert_messages(&tx,conversation,&page.messages,&now)?;
    // Do not advance across an in-progress turn. Retry that whole page
    // after it finishes; already committed terminal records are idempotent.
    let blocked_active=page.skipped_active>0;
    let mut nonce=[0u8;32];
    getrandom::getrandom(&mut nonce).map_err(err)?;
    let progress=Progress{revision:crate::util::sha256_hex(&nonce),
        cursor:if blocked_active{start.clone()}else{page.next.clone()},
        pages:pages.checked_add(1).ok_or("History page counter exhausted")?,blocked_active};
    tx.execute("INSERT INTO transcript_backfill_progress(conversation,revision,cursor,pages,blocked_active,updated_at)
        VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(conversation) DO UPDATE SET
        revision=excluded.revision,cursor=excluded.cursor,pages=excluded.pages,
        blocked_active=excluded.blocked_active,updated_at=excluded.updated_at",
        params![conversation,progress.revision,progress.cursor,progress.pages,progress.blocked_active,now]).map_err(err)?;
    tx.commit().map_err(err)?;
    Ok((inserted,progress))
}

pub(super) struct Client{
    child:Child,
    input:ChildStdin,
    output:BufReader<ChildStdout>,
    id:u64,
    transport_failed:bool,
}
impl Client{
    pub(super) fn spawn(binary:&Path,project:&Path)->R<Self>{
        if !binary.is_absolute()||!binary.is_file(){return Err("Use an absolute path to a trusted local Codex executable".into());}
        let mut child=Command::new(binary).args(["app-server","--listen","stdio://"])
            .current_dir(project).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
            .kill_on_drop(true).spawn().map_err(|_|"Unable to launch selected Codex app-server")?;
        let input=child.stdin.take().ok_or("Missing app-server stdin")?;
        let output=BufReader::new(child.stdout.take().ok_or("Missing app-server stdout")?);
        Ok(Self{child,input,output,id:0,transport_failed:false})
    }
    pub(super) fn transport_failed(&self)->bool{self.transport_failed}
    async fn send(&mut self,message:Value)->R<()>{
        let mut line=serde_json::to_vec(&message).map_err(err)?;line.push(b'\n');
        if self.input.write_all(&line).await.is_err(){
            self.transport_failed=true;return Err("App-server write failed".into());
        }
        if self.input.flush().await.is_err(){
            self.transport_failed=true;return Err("App-server flush failed".into());
        }
        Ok(())
    }
    pub(super) async fn request(&mut self,method:&str,params:Value)->R<Value>{
        self.id+=1;
        let id=self.id;
        timeout(DEADLINE,async{
            self.send(json!({"id":id,"method":method,"params":params})).await?;
            let mut line=Vec::new();
            for _ in 0..128{
                line.clear();
                let n=match (&mut self.output).take(MAX_RESPONSE+1).read_until(b'\n',&mut line).await{
                    Ok(n)=>n,Err(_)=>{self.transport_failed=true;return Err("App-server read failed".into());}
                };
                if n==0{self.transport_failed=true;return Err("App-server closed before responding".into());}
                if n as u64>MAX_RESPONSE||line.last()!=Some(&b'\n'){return Err("App-server response exceeds limit or is incomplete".into());}
                let mut value:Value=serde_json::from_slice(&line).map_err(|_|"Invalid app-server response JSON")?;
                if value.get("method").is_some(){
                    if value.get("id").is_some(){return Err("Unexpected app-server request; read-only client will not answer approvals or execute actions".into());}
                    continue;
                }
                if value["id"].as_u64()!=Some(id){return Err("Unexpected app-server response identity".into());}
                if value.get("error").is_some(){return Err(format!("App-server rejected {method}; check version, permissions and thread availability"));}
                return value.as_object_mut().and_then(|v|v.remove("result")).filter(|v|v.is_object()).ok_or("Missing app-server result".into());
            }
            Err("Too many unrelated app-server notifications".into())
        }).await.map_err(|_|{self.transport_failed=true;format!("App-server {method} timed out")})?
    }
    pub(super) async fn initialize(&mut self)->R<()>{
        self.request("initialize",json!({"clientInfo":{"name":"codex-free-plus-history","version":env!("CARGO_PKG_VERSION")},
            "capabilities":{"experimentalApi":true}})).await?;
        timeout(DEADLINE,self.send(json!({"method":"initialized"}))).await.map_err(|_|"App-server initialization timed out")?
    }
    pub(super) async fn history_page(
        &mut self,
        thread: &str,
        cursor: Option<&str>,
        direction: &str,
        paginated: bool,
        stop_before: Option<&str>,
    ) -> R<FetchedPage> {
        let view = if paginated { "notLoaded" } else { "full" };
        let mut args = json!({"threadId":thread,"limit":PAGE_TURNS,"sortDirection":direction,"itemsView":view});
        if let Some(cursor) = cursor {
            args["cursor"] = json!(cursor);
        }
        let result = self.request("thread/turns/list", args).await?;
        if !paginated {
            return decode_full_page(&result, stop_before);
        }
        let window = turn_window(&result, stop_before)?;
        let mut page = Page::default();
        for turn in window.turns {
            let Some(id) = page.observe_turn(turn, view)? else {
                continue;
            };
            self.read_turn_items(thread, id, &mut page).await?;
        }
        window.finish(page)
    }
    async fn read_turn_items(&mut self, thread: &str, turn: &str, page: &mut Page) -> R<()> {
        let mut cursor: Option<String> = None;
        let mut seen_cursors = BTreeSet::new();
        let mut seen_items = BTreeSet::new();
        for _ in 0..MAX_ITEM_PAGES {
            let mut args = json!({
                "threadId":thread,"turnId":turn,"limit":PAGE_ITEMS,"sortDirection":"asc",
                "deferOutput":{"commandExecution":true,"mcpToolCall":true}
            });
            if let Some(cursor) = &cursor {
                args["cursor"] = json!(cursor);
            }
            let result = self.request("thread/items/list", args).await?;
            cursor = decode_items(&result, turn, &mut seen_items, page)?;
            let Some(next) = cursor.as_deref() else {
                return Ok(());
            };
            if !seen_cursors.insert(crate::util::sha256_hex(next.as_bytes())) {
                return Err("Repeated item history cursor; no turn page was committed".into());
            }
        }
        Err("Too many item history pages in one turn; no turn page was committed".into())
    }
    pub(super) async fn stop(&mut self){
        // Only terminate the child we started, not an existing Codex session.
        let _=self.child.start_kill();
        let _=timeout(Duration::from_secs(5),self.child.wait()).await;
    }
}

pub(super) fn authorize(thread:&Value,expected:&str,project:&Path)->R<()>{
    if thread["id"].as_str()!=Some(expected)||thread["ephemeral"]!=false{
        return Err("Selected thread identity or persistence could not be verified".into());
    }
    let cwd=thread["cwd"].as_str().ok_or("Selected thread has no project directory")?;
    let cwd=Path::new(cwd);
    if !cwd.is_absolute()||cwd.canonicalize().map_err(|_|"Thread directory unavailable")?!=project.canonicalize().map_err(|_|"Project directory unavailable")?{
        return Err("Selected thread does not belong to the explicitly authorized project".into());
    }
    Ok(())
}
pub(super) fn cursor_value(value:&Value)->R<Option<String>>{
    match value{
        Value::Null=>Ok(None),
        Value::String(s) if !s.is_empty()&&s.len()<=MAX_CURSOR&&!s.contains('\0')=>Ok(Some(s.clone())),
        _=>Err("Invalid app-server history cursor".into()),
    }
}
pub(super) fn paginated_history(thread: &Value) -> bool {
    thread["historyMode"] == "paginated"
}
#[derive(Default)]
pub(super) struct Page{
    pub(super) messages:Vec<Message>,
    pub(super) turns:usize,
    pub(super) skipped_active:usize,
    pub(super) non_success:usize,
    pub(super) ignored_items:usize,
    pub(super) nontext_parts:usize,
    pub(super) next: Option<String>,
    visible_bytes: usize,
}
impl Page {
    fn observe_turn<'a>(&mut self, turn: &'a Value, expected_view: &str) -> R<Option<&'a str>> {
        self.turns += 1;
        match turn["status"].as_str() {
            Some("completed") => {}
            Some("interrupted" | "failed") => self.non_success += 1,
            Some("inProgress") => {
                self.skipped_active += 1;
                return Ok(None);
            }
            _ => return Err("Unsupported history turn status".into()),
        }
        if turn["itemsView"] != expected_view {
            return Err(format!("Host did not return {expected_view} turn data; refused to import ambiguous history"));
        }
        Ok(Some(turn["id"].as_str().ok_or("History turn identity missing")?))
    }
    fn observe_item(&mut self, turn: &str, item: &Value) -> R<()> {
        let (mut messages, nontext) = codex_item_messages(item, turn)?;
        if messages.is_empty() {
            self.ignored_items += 1;
        }
        self.nontext_parts += nontext;
        self.visible_bytes += messages.iter().map(|message| message.text.len()).sum::<usize>();
        if self.messages.len() + messages.len() > super::MAX_MESSAGES || self.visible_bytes as u64 > MAX_RESPONSE {
            return Err("History page exceeds the visible record or text limit".into());
        }
        self.messages.append(&mut messages);
        Ok(())
    }
}

pub(super) struct FetchedPage {
    pub(super) page: Page,
    pub(super) first: Option<String>,
    pub(super) anchor_found: bool,
}
struct TurnWindow<'a> {
    turns: &'a [Value],
    next: Option<String>,
    anchor_found: bool,
}
impl TurnWindow<'_> {
    fn finish(self, mut page: Page) -> R<FetchedPage> {
        if !page.messages.is_empty() {
            validate(&page.messages)?;
        }
        page.next = self.next;
        Ok(FetchedPage {
            page,
            first: self.turns.first().and_then(|turn| turn["id"].as_str()).map(str::to_owned),
            anchor_found: self.anchor_found,
        })
    }
}
fn turn_window<'a>(result: &'a Value, stop_before: Option<&str>) -> R<TurnWindow<'a>> {
    let turns = result["data"].as_array().ok_or("History response is missing turns")?;
    if turns.len() > PAGE_TURNS as usize {
        return Err("Unexpected history page size".into());
    }
    let next = cursor_value(result.get("nextCursor").ok_or("History response is missing nextCursor")?)?;
    if turns.is_empty() && next.is_some() {
        return Err("Empty history page with a continuation".into());
    }
    let mut ids = BTreeSet::new();
    let mut boundary = None;
    for (i, turn) in turns.iter().enumerate() {
        let id = label(turn["id"].as_str().ok_or("History turn identity missing")?)?;
        if !ids.insert(id) {
            return Err("Duplicate turn in history page".into());
        }
        if stop_before == Some(id) {
            if !matches!(turn["status"].as_str(), Some("completed" | "interrupted" | "failed")) {
                return Err("Committed follow anchor is no longer terminal; run a full sweep".into());
            }
            boundary = Some(i);
        }
    }
    Ok(TurnWindow {
        turns: boundary.map_or(turns, |i| &turns[..i]),
        next: if boundary.is_none() { next } else { None },
        anchor_found: boundary.is_some(),
    })
}
pub(super) fn decode_full_page(result: &Value, stop_before: Option<&str>) -> R<FetchedPage> {
    let window = turn_window(result, stop_before)?;
    let mut page = Page::default();
    for turn in window.turns {
        let Some(id) = page.observe_turn(turn, "full")? else {
            continue;
        };
        let items = turn["items"].as_array().ok_or("Full history turn has no items array")?;
        if items.len() > super::MAX_MESSAGES {
            return Err("Too many history items".into());
        }
        for item in items {
            page.observe_item(id, item)?;
        }
    }
    window.finish(page)
}
fn decode_items(result: &Value, turn: &str, seen: &mut BTreeSet<String>, page: &mut Page) -> R<Option<String>> {
    let rows = result["data"].as_array().ok_or("Item history response is missing entries")?;
    let next = cursor_value(result.get("nextCursor").ok_or("Item history response is missing nextCursor")?)?;
    if rows.len() > PAGE_ITEMS as usize || (rows.is_empty() && next.is_some()) {
        return Err("Invalid item history page size".into());
    }
    for row in rows {
        if row["turnId"] != turn {
            return Err("Item history entry does not belong to the requested turn".into());
        }
        let item = &row["item"];
        let id = label(item["id"].as_str().ok_or("Item history entry has no item ID")?)?;
        if !seen.insert(id.to_owned()) {
            return Err("Duplicate item in turn history".into());
        }
        if seen.len() > super::MAX_MESSAGES {
            return Err("Too many history items".into());
        }
        page.observe_item(turn, item)?;
    }
    Ok(next)
}

async fn sync(client:&mut Client,cfg:&AppConfig,thread:&str,max_pages:u32,mut cursor:Option<String>,tracked:bool,restart:bool,mut output:impl Write)->R<()>{
    client.initialize().await?;
    let meta=client.request("thread/read",json!({"threadId":thread,"includeTurns":false})).await?;
    authorize(&meta["thread"],thread,&cfg.work_dir)?;
    let paginated = paginated_history(&meta["thread"]);
    let conversation=format!("codex-items:{thread}");label(&conversation)?;
    let mut saved=if tracked{
        archive::open(cfg,false)?.as_ref().map(|conn|load_progress(conn,&conversation)).transpose()?.flatten()
    }else{None};
    let mut pages=0;
    if tracked&&!restart{
        if let Some(p)=&saved{
            if p.cursor.is_some()||p.blocked_active{cursor=p.cursor.clone();pages=p.pages;}
        }
    }
    let mut seen=BTreeSet::new();
    if let Some(c)=&cursor{seen.insert(c.clone());}
    let mut conn:Option<Connection>=None;
    let mut skipped_active=0usize;
    for number in 1..=max_pages{
        let page = client.history_page(thread, cursor.as_deref(), "asc", paginated, None).await?.page;
        if let Some(next)=&page.next{if !seen.insert(next.clone()){return Err("History pagination cursor repeated; stopping before committing this page".into());}}
        let records=page.messages.len();
        let mut blocked=false;
        let inserted=if tracked{
            if conn.is_none(){conn=archive::open(cfg,true)?;}
            let (n,progress)=commit_progress(conn.as_mut().ok_or("Archive unavailable")?,&conversation,&page,saved.as_ref(),&cursor,pages)?;
            pages=progress.pages;blocked=progress.blocked_active;
            cursor=progress.cursor.clone();saved=Some(progress);
            n
        }else if records==0{0}else{
            if conn.is_none(){conn=archive::open(cfg,true)?;}
            let receipt=import_in(conn.as_mut().ok_or("Archive unavailable")?,&conversation,&page.messages,&chrono::Utc::now().to_rfc3339())?;
            receipt["inserted"].as_u64().ok_or("Invalid archive receipt")? as usize
        };
        skipped_active+=page.skipped_active;
        if !tracked{cursor=page.next;}
        let receipt=json!({"conversation":conversation,"page":number,"turns":page.turns,
            "records":records,"inserted":inserted,"unchanged":records-inserted,
            "skipped_active_turns":page.skipped_active,"non_success_turns":page.non_success,
            "ignored_items":page.ignored_items,"skipped_nontext_parts":page.nontext_parts,
            "next_cursor":cursor,"history_exhausted":cursor.is_none()&&!blocked,"skipped_active_so_far":skipped_active,
            "checkpointed":tracked,"blocked_on_active":blocked,
            "coverage":"persisted_supported_visible_text_only"});
        serde_json::to_writer(&mut output,&receipt).map_err(err)?;
        output.write_all(b"\n").and_then(|_|output.flush()).map_err(err)?;
        if cursor.is_none()||blocked{break;}
    }
    Ok(())
}
pub(super) fn run(cfg:&AppConfig,thread:&str,binary:&Path,max_pages:u32,cursor:Option<String>,tracked:bool,restart:bool)->R<()>{
    super::enabled(cfg)?;label(thread)?;label(&format!("codex-items:{thread}"))?;
    let cursor=cursor_value(&json!(cursor))?;
    if !(1..=1024).contains(&max_pages){return Err("Invalid history page limit".into());}
    let runtime=tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(err)?;
    runtime.block_on(async{
        let mut client=Client::spawn(binary,&cfg.work_dir)?;
        let result=sync(&mut client,cfg,thread,max_pages,cursor,tracked,restart,std::io::stdout().lock()).await;
        client.stop().await;
        result
    })
}

#[cfg(test)]
mod tests{
    use super::*;
    fn decode_page(result: &Value) -> R<Page> {
        Ok(decode_full_page(result, None)?.page)
    }
    #[test]
    fn paginated_history_decodes_only_items_of_the_selected_terminal_turn() {
        let mut page = Page::default();
        let mut seen = BTreeSet::new();
        let result = json!({
            "data": [
                {"turnId":"t", "item":{"type":"commandExecution","id":"cmd","aggregatedOutput":"excluded"}},
                {"turnId":"t", "item":{"type":"userMessage","id":"u","content":[
                    {"type":"text","text":"exact Unicode 🚀"},
                    {"type":"image","url":"excluded"}
                ]}}
            ],
            "nextCursor": "older"
        });
        assert_eq!(decode_items(&result, "t", &mut seen, &mut page).unwrap().as_deref(), Some("older"));
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].text, "exact Unicode 🚀");
        assert_eq!(page.ignored_items, 1);
        assert_eq!(page.nontext_parts, 1);
        assert!(decode_items(&result, "foreign", &mut BTreeSet::new(), &mut Page::default()).is_err());
        assert!(decode_items(&result, "t", &mut seen, &mut page).is_err());
        assert!(decode_items(&json!({"data":[],"nextCursor":"skip"}), "t", &mut seen, &mut page).is_err());
    }
    #[test]
    fn paginated_history_stops_before_a_validated_anchor_without_loading_its_items() {
        let result = json!({
            "data": [
                {"id":"new","status":"completed","itemsView":"notLoaded","items":[]},
                {"id":"anchor","status":"completed","itemsView":"notLoaded","items":[]},
                {"id":"older","status":"completed","itemsView":"notLoaded","items":[]}
            ],
            "nextCursor":"old"
        });
        let window = turn_window(&result, Some("anchor")).unwrap();
        assert_eq!(window.turns.len(), 1);
        assert_eq!(window.turns[0]["id"], "new");
        assert!(window.anchor_found);
        assert!(window.next.is_none());
        let mut invalid = result;
        invalid["data"][1]["status"] = json!("inProgress");
        assert!(turn_window(&invalid, Some("anchor")).is_err());
    }
    #[test]
    fn tracked_progress_is_atomic_conflict_checked_and_deleted_with_history(){
        let(root,cfg)=super::super::tests::fixture();
        let conversation="codex-items:fixture";
        let mut conn=archive::open(&cfg,true).unwrap().unwrap();
        let first=Page{messages:vec![Message{message_id:"m1".into(),role:"user".into(),text:"original".into()}],
            next:Some("next".into()),..Page::default()};
        let (n,p1)=commit_progress(&mut conn,conversation,&first,None,&None,0).unwrap();
        assert_eq!(n,1);
        assert_eq!(p1.cursor.as_deref(),Some("next"));
        let mut other=archive::open(&cfg,true).unwrap().unwrap();
        assert!(commit_progress(&mut other,conversation,&first,None,&None,0).is_err());
        let conflicting=Page{messages:vec![Message{message_id:"m2".into(),role:"assistant".into(),text:"new".into()},
            Message{message_id:"m1".into(),role:"user".into(),text:"changed".into()}],..Page::default()};
        assert!(commit_progress(&mut conn,conversation,&conflicting,Some(&p1),&p1.cursor,p1.pages).is_err());
        assert_eq!(load_progress(&conn,conversation).unwrap(),Some(p1.clone()));
        let count:i64=conn.query_row("SELECT count(*) FROM transcript_messages",[],|r|r.get(0)).unwrap();
        assert_eq!(count,1);
        let blocked=Page{skipped_active:1,next:Some("after-active".into()),..Page::default()};
        let (_,p2)=commit_progress(&mut conn,conversation,&blocked,Some(&p1),&p1.cursor,p1.pages).unwrap();
        assert_eq!(p2.cursor,p1.cursor);assert!(p2.blocked_active);
        let (_,p3)=commit_progress(&mut conn,conversation,&Page::default(),Some(&p2),&p2.cursor,p2.pages).unwrap();
        assert!(p3.cursor.is_none());assert!(!p3.blocked_active);
        assert_eq!(progress_status(&conn,conversation).unwrap().unwrap()["last_sweep_exhausted"],true);
        // Earlier writers deleting authoritative rows still clear the progress.
        other.execute("DELETE FROM transcript_messages WHERE conversation=?1",[conversation]).unwrap();
        assert!(load_progress(&conn,conversation).unwrap().is_none());
        // A tracked empty history also needs explicit deletion even when there
        // are no message rows to fire the compatibility trigger.
        commit_progress(&mut conn,conversation,&Page::default(),None,&None,0).unwrap();
        drop(other);drop(conn);
        super::super::delete(&cfg,conversation).unwrap();
        let conn=archive::open(&cfg,false).unwrap().unwrap();
        assert!(load_progress(&conn,conversation).unwrap().is_none());
        drop(root);
    }
    #[test]
    fn page_rejects_summary_invalid_cursor_and_duplicate_turns(){
        let turn=json!({"id":"t","status":"completed","itemsView":"full","items":[
            {"type":"userMessage","id":"u","content":[{"type":"text","text":"exact"},{"type":"image","url":"private"}]},
            {"type":"agentMessage","id":"a","text":"answer"},
            {"type":"reasoning","id":"r","text":"excluded"}]});
        let page=json!({"data":[turn.clone(),{"id":"active","status":"inProgress"}],"nextCursor":"next"});
        let decoded=decode_page(&page).unwrap();
        assert_eq!(decoded.messages.len(),2);assert_eq!(decoded.nontext_parts,1);
        assert_eq!(decoded.ignored_items,1);assert_eq!(decoded.skipped_active,1);
        let event=json!({"method":"item/completed","params":{"threadId":"selected","turnId":"t","item":turn["items"][0]}});
        assert_eq!(decoded.messages[0].message_id,super::super::codex_messages(&event,"selected").unwrap().0[0].message_id);
        let mut bad=page.clone();bad["data"][0]["itemsView"]=json!("summary");assert!(decode_page(&bad).is_err());
        let mut bad=page.clone();bad["nextCursor"]=json!("");assert!(decode_page(&bad).is_err());
        assert!(decode_page(&json!({"data":[turn.clone(),turn],"nextCursor":null})).is_err());
        assert!(decode_page(&json!({"data":[],"nextCursor":"next"})).is_err());
    }
    #[test]
    fn authorization_requires_exact_persistent_thread_and_root(){
        let root=tempfile::tempdir().unwrap();
        let mut info=json!({"id":"selected","ephemeral":false,"cwd":root.path()});
        assert!(authorize(&info,"selected",root.path()).is_ok());
        assert!(authorize(&info,"foreign",root.path()).is_err());
        info["ephemeral"]=json!(true);assert!(authorize(&info,"selected",root.path()).is_err());
        info["ephemeral"]=json!(false);info["cwd"]=json!(".");assert!(authorize(&info,"selected",root.path()).is_err());
    }
}

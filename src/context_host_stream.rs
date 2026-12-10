//! Bounded SSE decoder and private append-only partial visible response journal.
//! No provider reasoning, tool payloads, credentials, or raw events are stored.
use super::{R,AppConfig,Connection,TransactionBehavior,params,err,json,Value,spool,label,MAX_TEXT,MAX_RESPONSE};
use std::collections::BTreeMap;

const MAX_WIRE:usize=16*1024*1024;
const MAX_VISIBLE:usize=1024*1024;
const MAX_EVENTS:u64=65536;
const SCHEMA:&str="CREATE TABLE IF NOT EXISTS host_stream_deltas(
 conversation TEXT NOT NULL,turn TEXT NOT NULL,sequence INTEGER NOT NULL,
 output_index INTEGER NOT NULL,content_index INTEGER NOT NULL,item_id TEXT NOT NULL,
 kind TEXT NOT NULL,delta TEXT NOT NULL,PRIMARY KEY(conversation,turn,sequence)
) WITHOUT ROWID;";

#[derive(Debug)]
struct Delta{sequence:u64,output:u64,content:u64,item:String,kind:String,text:String}
#[derive(Debug)]
struct Part{item:String,kind:String,text:String,finalized:bool}
#[derive(Default)]
pub(super) struct Decoder{
    line:Vec<u8>,data:Vec<u8>,event:Option<String>,wire:usize,next:u64,
    response_id:Option<String>,items:BTreeMap<u64,String>,
    parts:BTreeMap<(u64,u64),Part>,visible:usize,
    pending:Vec<Delta>,terminal:Option<Value>,
}
impl Decoder{
    pub(super) fn feed(&mut self,chunk:&[u8])->R<()>{
        if self.terminal.is_some(){return Err("Unexpected bytes after terminal response".into());}
        self.wire=self.wire.checked_add(chunk.len()).ok_or("Stream byte count overflow")?;
        if self.wire>MAX_WIRE{return Err("Provider stream exceeds 16 MiB".into());}
        for piece in chunk.split_inclusive(|&b|b==b'\n'){
            if self.line.len()+piece.len()>MAX_RESPONSE{return Err("SSE line exceeds limit".into());}
            self.line.extend_from_slice(piece);
            if piece.last()!=Some(&b'\n'){continue;}
            let line=std::mem::take(&mut self.line);
            let line=line.strip_suffix(b"\n").unwrap();
            let line=line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty(){
                if !self.data.is_empty(){
                    let data=std::mem::take(&mut self.data);
                    let event=self.event.take();
                    let value:Value=serde_json::from_slice(&data).map_err(|_|"Malformed SSE event JSON")?;
                    self.dispatch(value,event.as_deref())?;
                    if self.terminal.is_some(){return Ok(());}
                }else{self.event=None;}
                continue;
            }
            if line.starts_with(b":"){continue;}
            let (name,value)=line.iter().position(|&b|b==b':').map(|i|(&line[..i],&line[i+1..])).unwrap_or((line,&[]));
            let value=value.strip_prefix(b" ").unwrap_or(value);
            match name{
                b"event"=>{self.event=Some(std::str::from_utf8(value).map_err(|_|"Invalid SSE event type")?.to_owned());}
                b"data"=>{
                    if self.data.len()+value.len()+1>MAX_RESPONSE{return Err("SSE event exceeds limit".into());}
                    if !self.data.is_empty(){self.data.push(b'\n');}
                    self.data.extend_from_slice(value);
                }
                _=>{}
            }
        }
        Ok(())
    }
    fn dispatch(&mut self,mut event:Value,name:Option<&str>)->R<()>{
        let kind=event["type"].as_str().ok_or("Missing SSE event type")?;
        if name.is_some_and(|n|n!=kind){return Err("SSE event type mismatch".into());}
        if kind=="error"||kind=="response.failed"{return Err("Provider stream failed; turn remains pending".into());}
        let sequence=event["sequence_number"].as_u64().ok_or("Missing SSE sequence")?;
        if sequence!=self.next||sequence>=MAX_EVENTS{return Err("Missing, duplicate, or excessive SSE sequence".into());}
        self.next+=1;
        match kind{
            "response.created"=>{
                if sequence!=0||self.response_id.is_some(){return Err("Unexpected response creation".into());}
                self.response_id=Some(label(event["response"]["id"].as_str().ok_or("Missing response ID")?)?.to_owned());
            }
            "response.output_item.added"=>{
                let item=&event["item"];
                if item["type"]=="message"&&item["role"]=="assistant"{
                    let output=event["output_index"].as_u64().filter(|n|*n<MAX_EVENTS).ok_or("Invalid output index")?;
                    let id=label(item["id"].as_str().ok_or("Missing output item ID")?)?;
                    if self.items.len()>=64||self.items.insert(output,id.to_owned()).is_some(){return Err("Duplicate or excessive visible output items".into());}
                }
            }
            "response.output_text.delta" => self.observe_visible(&event, sequence, "output_text", "delta")?,
            "response.refusal.delta" => self.observe_visible(&event, sequence, "refusal", "delta")?,
            "response.output_text.done" => self.observe_visible(&event, sequence, "output_text", "text")?,
            "response.refusal.done" => self.observe_visible(&event, sequence, "refusal", "refusal")?,
            "response.completed"|"response.incomplete"=>{
                let expected=if kind=="response.completed"{"completed"}else{"incomplete"};
                let response=&event["response"];
                if self.response_id.as_deref()!=response["id"].as_str()||self.response_id.is_none()||response["status"]!=expected{
                    return Err("Terminal response identity or status mismatch".into());
                }
                let output=response["output"].as_array().ok_or("Terminal output missing")?;
                for (&(i,j),part) in &self.parts{
                    let item=output.get(i as usize).ok_or("Terminal message missing")?;
                    let content=item["content"].as_array().and_then(|a|a.get(j as usize)).ok_or("Terminal content missing")?;
                    let field=if part.kind=="output_text"{"text"}else{"refusal"};
                    let same = content[field].as_str().is_some_and(|text| {
                        if part.finalized { text == part.text } else { text.starts_with(&part.text) }
                    });
                    if item["id"]!=part.item||item["role"]!="assistant"||item["type"]!="message"||content["type"]!=part.kind||!same{
                        return Err("Terminal output conflicts with captured visible text".into());
                    }
                }
                self.terminal=Some(event["response"].take());
            }
            _=>{} // Metadata and unsupported content are never persisted.
        }
        Ok(())
    }
    fn observe_visible(&mut self, event: &Value, sequence: u64, kind: &str, field: &str) -> R<()> {
        if self.response_id.is_none() {
            return Err("Visible output before response creation".into());
        }
        let output = event["output_index"].as_u64().filter(|n| *n < MAX_EVENTS).ok_or("Invalid output index")?;
        let content = event["content_index"].as_u64().filter(|n| *n < 64).ok_or("Invalid content index")?;
        let item = label(event["item_id"].as_str().ok_or("Missing output item ID")?)?;
        if self.items.get(&output).map(String::as_str) != Some(item) {
            return Err("Visible output does not belong to a declared assistant message".into());
        }
        let text = event[field].as_str().ok_or("Missing visible text")?;
        let finalized = field != "delta";
        if !self.parts.contains_key(&(output, content)) && self.parts.len() >= 64 {
            return Err("Too many visible parts".into());
        }
        let part = self.parts.entry((output, content)).or_insert_with(|| Part {
            item: item.into(), kind: kind.into(), text: String::new(), finalized: false,
        });
        if part.item != item || part.kind != kind || part.finalized {
            return Err("Visible output conflicts with its earlier stream events".into());
        }
        // Done events repeat the complete part. Store only any new suffix
        // to keep the existing append-only on-disk representation.
        let suffix = if finalized {
            text.strip_prefix(&part.text).ok_or("Finalized visible text conflicts with its earlier deltas")?
        } else {
            text
        };
        if suffix.contains('\0') || part.text.len() + suffix.len() > MAX_TEXT || self.visible + suffix.len() > MAX_VISIBLE {
            return Err("Invalid or oversized visible text".into());
        }
        part.finalized = finalized;
        self.visible += suffix.len();
        part.text.push_str(suffix);
        if !suffix.is_empty() {
            self.pending.push(Delta { sequence, output, content, item: item.into(), kind: kind.into(), text: suffix.into() });
        }
        Ok(())
    }
}
fn present(conn:&Connection)->R<bool>{
    conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='host_stream_deltas')",[],|r|r.get(0)).map_err(err)
}
#[cfg(test)]
pub(super) fn checkpoint(cfg:&AppConfig,destination:&str,turn:&str,decoder:&mut Decoder)->R<()>{
    if decoder.pending.is_empty(){return Ok(());}
    let mut conn=spool::open(cfg,true)?.ok_or("Source queue unavailable")?;
    checkpoint_in(&mut conn,destination,turn,decoder)
}
fn checkpoint_in(conn:&mut Connection,destination:&str,turn:&str,decoder:&mut Decoder)->R<()>{
    if decoder.pending.is_empty(){return Ok(());}
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    let pending:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM host_turns WHERE conversation=?1 AND turn=?2 AND state='pending')",
        params![destination,turn],|r|r.get(0)).map_err(err)?;
    if !pending{return Err("Streaming turn was retired or abandoned".into());}
    if !present(&tx)?{tx.execute_batch(SCHEMA).map_err(err)?;}
    {
        let mut insert=tx.prepare_cached("INSERT INTO host_stream_deltas VALUES(?1,?2,?3,?4,?5,?6,?7,?8)").map_err(err)?;
        for d in &decoder.pending{
            insert.execute(params![destination,turn,d.sequence,d.output,d.content,d.item,d.kind,d.text]).map_err(err)?;
        }
    }
    tx.commit().map_err(err)?;
    decoder.pending.clear();
    Ok(())
}
pub(super) fn recover(conn:&Connection,destination:&str,turn:&str)->R<Vec<Value>>{
    if !present(conn)?{return Ok(Vec::new());}
    let mut stmt=conn.prepare_cached("SELECT output_index,content_index,item_id,kind,delta FROM host_stream_deltas
        WHERE conversation=?1 AND turn=?2 ORDER BY sequence LIMIT 65537").map_err(err)?;
    let mut rows=stmt.query(params![destination,turn]).map_err(err)?;
    let mut parts:BTreeMap<(u64,u64),Part>=BTreeMap::new();
    let mut total=0usize;let mut count=0u64;
    while let Some(row)=rows.next().map_err(err)?{
        count+=1;
        let i:u64=row.get(0).map_err(err)?;let j:u64=row.get(1).map_err(err)?;
        let item=row.get_ref(2).map_err(err)?.as_str().map_err(err)?;
        let kind=row.get_ref(3).map_err(err)?.as_str().map_err(err)?;
        let text=row.get_ref(4).map_err(err)?.as_str().map_err(err)?;
        if count>MAX_EVENTS||i>=MAX_EVENTS||j>=64||!matches!(kind,"output_text"|"refusal")||text.contains('\0'){return Err("Invalid stored stream delta".into());}
        label(item)?;
        if !parts.contains_key(&(i,j))&&parts.len()>=64{return Err("Too many stored visible parts".into());}
        let part=parts.entry((i,j)).or_insert_with(||Part{item:item.into(),kind:kind.into(),text:String::new(),finalized:false});
        total=total.saturating_add(text.len());
        if total>MAX_VISIBLE||part.item!=item||part.kind!=kind||part.text.len()+text.len()>MAX_TEXT{return Err("Invalid stored stream part".into());}
        part.text.push_str(text);
    }
    Ok(parts.into_iter().map(|((i,j),p)|json!({"output_index":i,"content_index":j,"item_id":p.item,"kind":p.kind,"text":p.text})).collect())
}
pub(super) fn clear(conn:&Connection,destination:&str,turn:Option<&str>)->R<()>{
    if present(conn)?{
        if let Some(turn)=turn{conn.execute("DELETE FROM host_stream_deltas WHERE conversation=?1 AND turn=?2",params![destination,turn]).map_err(err)?;}
        else{conn.execute("DELETE FROM host_stream_deltas WHERE conversation=?1",[destination]).map_err(err)?;}
    }
    Ok(())
}
pub(super) async fn send(cfg:&AppConfig,destination:&str,turn:&str,client:&reqwest::Client,url:&str,key:&str,body:Value)->R<Value>{
    let mut response=client.post(url).bearer_auth(key).header("Content-Type","application/json").header("Accept","text/event-stream")
        .body(serde_json::to_vec(&body).map_err(err)?).send().await.map_err(|_|"Provider stream request failed; turn remains pending")?;
    if !response.status().is_success(){return Err(format!("Provider HTTP {}; turn remains pending",response.status().as_u16()));}
    if !response.headers().get("Content-Type").and_then(|v|v.to_str().ok()).is_some_and(|s|s.split(';').next()==Some("text/event-stream")){
        return Err("Provider did not return SSE".into());
    }
    let mut decoder=Decoder::default();
    let mut queue=None;
    while let Some(chunk)=response.chunk().await.map_err(|_|"Provider stream interrupted; turn remains pending")?{
        let parsed=decoder.feed(&chunk);
        // Preserve all valid complete events preceding a malformed event.
        if !decoder.pending.is_empty(){
            if queue.is_none(){queue=Some(spool::open(cfg,true)?.ok_or("Source queue unavailable")?);}
            checkpoint_in(queue.as_mut().unwrap(),destination,turn,&mut decoder)?;
        }
        parsed?;
        if let Some(terminal)=decoder.terminal.take(){return Ok(terminal);}
    }
    Err("Provider stream ended before terminal response; use chat-result for saved partial text".into())
}

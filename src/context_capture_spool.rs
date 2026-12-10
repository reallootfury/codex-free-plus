//! Source-side durable queue for explicitly supplied visible messages.
//! A queue acknowledgment means local spool commit, not archive delivery.
//! The receiver commits each batch before source payloads are discarded.
//! A crash between databases results in exact replay, never a skipped batch.
use super::{R,Message,CaptureFrame,archive,enabled,label,validate,err,jsonl,capture_frame_in,MAX_FRAME,MAX_ID};
use crate::types::AppConfig;
use rusqlite::{Connection,OptionalExtension,TransactionBehavior,params};
use serde_json::{Value,json};
use std::{io::{Read,Write},path::Path};

const QUOTA_MIB:usize=64;
// Raw canonical JSON always begins with '['. This versioned envelope
// therefore cannot collide with a legacy canonical payload.
const COMPRESSED_MAGIC:&[u8;4]=b"CFZ1";
const COMPRESS_MIN:usize=8192;
const SCHEMA:&str="
CREATE TABLE spool_sources(
 conversation TEXT PRIMARY KEY,last_sequence INTEGER NOT NULL,retired INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE spool_batches(
 conversation TEXT NOT NULL,sequence INTEGER NOT NULL,batch_id TEXT NOT NULL,
 digest TEXT NOT NULL,records INTEGER NOT NULL,payload BLOB,
 PRIMARY KEY(conversation,sequence),UNIQUE(conversation,batch_id)
) WITHOUT ROWID;
CREATE INDEX spool_pending ON spool_batches(conversation,sequence) WHERE payload IS NOT NULL;
PRAGMA user_version=44;";

pub(super) fn open(cfg:&AppConfig,write:bool)->R<Option<Connection>>{
    archive::open_private_database(cfg,write,"capture-spool.sqlite3",QUOTA_MIB,SCHEMA,44)
}
pub(super) fn source(conversation:&str)->R<String>{
    label(conversation)?;
    let id=format!("spool:{conversation}");
    label(&id)?;
    Ok(id)
}
fn encoded(messages:&[Message])->R<(Vec<u8>,String)>{
    if messages.len()>64{return Err("Source batch must contain 1..64 messages".into());}
    validate(messages)?;
    let payload=serde_json::to_vec(messages).map_err(err)?;
    if payload.len()>MAX_FRAME-64{return Err("Source batch exceeds encoded capture frame limit".into());}
    let digest=crate::util::sha256_hex(&payload);
    Ok((payload,digest))
}
fn store_payload(payload:Vec<u8>)->R<Vec<u8>>{
    if payload.len()<COMPRESS_MIN{return Ok(payload);}
    let mut encoder=flate2::write::ZlibEncoder::new(Vec::new(),flate2::Compression::fast());
    encoder.write_all(&payload).map_err(err)?;
    let compressed=encoder.finish().map_err(err)?;
    if compressed.len()+8>payload.len()*3/4{return Ok(payload);}
    let mut out=Vec::with_capacity(compressed.len()+8);
    out.extend_from_slice(COMPRESSED_MAGIC);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&compressed);
    Ok(out)
}
// Validate the canonical (uncompressed) bytes, not their storage encoding.
// The advertised size is checked before allocation; require a complete
// single zlib stream with no trailing bytes and the exact declared size.
pub(super) fn decode_payload(payload:Vec<u8>,digest:&str)->R<Vec<u8>>{
    if payload.len()>MAX_FRAME-64{return Err("Invalid queued source payload size".into());}
    let raw=if payload.starts_with(COMPRESSED_MAGIC){
        let size=u32::from_le_bytes(payload.get(4..8).ok_or("Truncated compressed source header")?.try_into().map_err(err)?) as usize;
        if !(COMPRESS_MIN..=MAX_FRAME-64).contains(&size){return Err("Invalid decompressed source size".into());}
        let mut decoder=flate2::Decompress::new(true);
        let mut out=Vec::with_capacity(size+1);
        let input=&payload[8..];
        let status=decoder.decompress_vec(input,&mut out,flate2::FlushDecompress::Finish).map_err(|_|"Invalid compressed source stream")?;
        if status!=flate2::Status::StreamEnd||decoder.total_in()!=input.len() as u64||out.len()!=size{
            return Err("Incomplete or oversized compressed source stream".into());
        }
        out
    }else{payload};
    if crate::util::sha256_hex(&raw)!=digest{return Err("Invalid queued source digest".into());}
    Ok(raw)
}
// The source digest has already verified these bytes against its
// receipt. Check their canonical representation against the typed parse
// without allocating a second JSON buffer or hashing it again. The JSON
// parser has independently rejected raw control bytes, invalid UTF-8,
// duplicate/unknown fields and malformed escapes.
fn canonical_string(raw:&mut &[u8],text:&str)->bool{
    let Some(rest)=raw.strip_prefix(b"\"") else{return false;};
    *raw=rest;
    let mut text=text.as_bytes();
    loop{
        let Some(end)=memchr::memchr2(b'"',b'\\',raw) else{return false;};
        let Some(rest)=text.strip_prefix(&raw[..end]) else{return false;};
        text=rest;
        if raw[end]==b'"'{*raw=&raw[end+1..];return text.is_empty();}
        let Some((&byte,rest))=text.split_first() else{return false;};
        let hex=b"0123456789abcdef";
        let unicode=[b'\\',b'u',b'0',b'0',hex[(byte>>4) as usize],hex[(byte&15) as usize]];
        let escape:&[u8]=match byte{
            b'"'=>b"\\\"",b'\\'=>b"\\\\",8=>b"\\b",9=>b"\\t",10=>b"\\n",12=>b"\\f",13=>b"\\r",
            0..=31=>&unicode,
            _=>return false,
        };
        let Some(tail)=raw[end..].strip_prefix(escape) else{return false;};
        *raw=tail;text=rest;
    }
}
fn take_prefix(raw:&mut &[u8],prefix:&[u8])->bool{
    if let Some(rest)=raw.strip_prefix(prefix){*raw=rest;true}else{false}
}
fn canonical_messages(mut raw:&[u8],messages:&[Message])->bool{
    if !take_prefix(&mut raw,b"["){return false;}
    for (i,m) in messages.iter().enumerate(){
        if i>0&&!take_prefix(&mut raw,b","){return false;}
        if !take_prefix(&mut raw,b"{\"message_id\":")||!canonical_string(&mut raw,&m.message_id)
            ||!take_prefix(&mut raw,b",\"role\":")||!canonical_string(&mut raw,&m.role)
            ||!take_prefix(&mut raw,b",\"text\":")||!canonical_string(&mut raw,&m.text)
            ||!take_prefix(&mut raw,b"}"){return false;}
    }
    raw==b"]"
}
pub(super) fn read_canonical_messages(payload:Vec<u8>,digest:&str,records:usize)->R<Vec<Message>>{
    let raw=decode_payload(payload,digest)?;
    let messages:Vec<Message>=serde_json::from_slice(&raw).map_err(|_|"Invalid queued source JSON")?;
    if messages.len()!=records||messages.len()>64{return Err("Invalid queued source record count".into());}
    validate(&messages)?;
    if !canonical_messages(&raw,&messages){return Err("Queued source identity is not canonical".into());}
    Ok(messages)
}
pub(super) fn enqueue_file(cfg:&AppConfig,conversation:&str,batch_id:&str,file:&Path)->R<Value>{
    enabled(cfg)?;source(conversation)?;label(batch_id)?;
    if conversation.starts_with("host:"){return Err("Owned host source is reserved for chat-turn".into());}
    let input:Box<dyn Read>=if file==Path::new("-"){Box::new(std::io::stdin())}
        else{Box::new(std::fs::File::open(file).map_err(err)?)};
    let mut bytes=Vec::new();
    input.take((MAX_FRAME+1) as u64).read_to_end(&mut bytes).map_err(err)?;
    if bytes.len()>MAX_FRAME{return Err("Source batch input exceeds 4 MiB".into());}
    enqueue(cfg,conversation,batch_id,&jsonl(&bytes)?)
}
fn enqueue(cfg:&AppConfig,conversation:&str,batch_id:&str,messages:&[Message])->R<Value>{
    enabled(cfg)?;let conversation=source(conversation)?;label(batch_id)?;
    let (payload,digest)=encoded(messages)?;
    let mut conn=open(cfg,true)?.ok_or("Source queue unavailable")?;
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    let receipt=enqueue_in(&tx,&conversation,batch_id,messages,payload,&digest)?;
    tx.commit().map_err(err)?;
    Ok(receipt)
}
pub(super) fn enqueue_messages_in(tx:&rusqlite::Transaction<'_>,conversation:&str,batch_id:&str,messages:&[Message])->R<Value>{
    label(conversation)?;label(batch_id)?;
    let (payload,digest)=encoded(messages)?;
    enqueue_in(tx,conversation,batch_id,messages,payload,&digest)
}
fn enqueue_in(tx:&rusqlite::Transaction<'_>,conversation:&str,batch_id:&str,messages:&[Message],payload:Vec<u8>,digest:&str)->R<Value>{
    tx.execute("INSERT OR IGNORE INTO spool_sources(conversation,last_sequence,retired) VALUES(?1,0,0)",[&conversation]).map_err(err)?;
    let (last,retired):(i64,bool)=tx.query_row("SELECT last_sequence,retired FROM spool_sources WHERE conversation=?1",[&conversation],
        |r|Ok((r.get(0)?,r.get(1)?))).map_err(err)?;
    if retired{return Err("Source identity retired; use a fresh conversation identifier".into());}
    let old:Option<(i64,String,usize,bool)>=tx.query_row(
        "SELECT sequence,digest,records,payload IS NULL FROM spool_batches WHERE conversation=?1 AND batch_id=?2",
        params![conversation,batch_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional().map_err(err)?;
    let (seq,delivered,replayed)=if let Some((seq,old_digest,records,delivered))=old{
        if old_digest!=digest||records!=messages.len(){return Err("Source batch identity conflict".into());}
        (seq,delivered,true)
    }else{
        let seq=last.checked_add(1).filter(|n|(1..=MAX_ID).contains(n)).ok_or("Source sequence exhausted")?;
        let payload=store_payload(payload)?;
        tx.execute("INSERT INTO spool_batches(conversation,sequence,batch_id,digest,records,payload) VALUES(?1,?2,?3,?4,?5,?6)",
            params![conversation,seq,batch_id,digest,messages.len(),payload]).map_err(err)?;
        tx.execute("UPDATE spool_sources SET last_sequence=?2 WHERE conversation=?1",params![conversation,seq]).map_err(err)?;
        (seq,false,false)
    };
    Ok(json!({"conversation":conversation,"batch_id":batch_id,"sequence":seq,"digest":digest,
        "records":messages.len(),"queued":true,"delivered":delivered,"replayed":replayed}))
}
pub(super) fn status(cfg:&AppConfig,conversation:&str)->R<Value>{
    let conversation=source(conversation)?;
    let mut info=json!({"conversation":conversation,"exists":false,"retired":false,"last_sequence":0,
        "pending_batches":0,"pending_bytes":0,"delivered_batches":0,"quota_bytes":QUOTA_MIB*1048576});
    if let Some(conn)=open(cfg,false)?{
        let tx=conn.unchecked_transaction().map_err(err)?;
        let state:Option<(i64,bool)>=tx.query_row("SELECT last_sequence,retired FROM spool_sources WHERE conversation=?1",
            [&conversation],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(err)?;
        if let Some((last,retired))=state{
            let (pending,bytes):(i64,i64)=tx.query_row("SELECT count(*),COALESCE(sum(length(payload)),0)
                FROM spool_batches WHERE conversation=?1 AND payload IS NOT NULL",[&conversation],
                |r|Ok((r.get(0)?,r.get(1)?))).map_err(err)?;
            let delivered:i64=tx.query_row("SELECT count(*) FROM spool_batches WHERE conversation=?1 AND payload IS NULL",
                [&conversation],|r|r.get(0)).map_err(err)?;
            info["exists"]=json!(true);info["retired"]=json!(retired);info["last_sequence"]=json!(last);
            info["pending_batches"]=json!(pending);info["pending_bytes"]=json!(bytes);info["delivered_batches"]=json!(delivered);
        }
        tx.commit().map_err(err)?;
    }
    Ok(info)
}
pub(super) fn verify(cfg:&AppConfig,conversation:&str,after:i64,max_batches:u32)->R<Value>{
    enabled(cfg)?;
    let destination=source(conversation)?;
    if !(0..=MAX_ID).contains(&after)||!(1..=64).contains(&max_batches){return Err("Invalid source verification cursor or limit".into());}
    let mut result=json!({"conversation":destination,"exists":false,"retired":false,
        "verified_pending":0,"verified_delivered":0,"next_after_sequence":null,"local_only":true,
        "coverage":"selected_source_frames_only"});
    let Some(queue)=open(cfg,false)?else{return Ok(result);};
    let tx=queue.unchecked_transaction().map_err(err)?;
    let state:Option<(i64,bool)>=tx.query_row("SELECT last_sequence,retired FROM spool_sources WHERE conversation=?1",
        [&destination],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(err)?;
    let Some((last,retired))=state else{return Ok(result);};
    result["exists"]=json!(true);result["retired"]=json!(retired);
    if retired{return Ok(result);}
    if !(0..=MAX_ID).contains(&last)||after>last{return Err("Invalid source verification boundary".into());}
    let mut stmt=tx.prepare_cached("SELECT sequence,digest,records,payload IS NULL FROM spool_batches
        WHERE conversation=?1 AND sequence>?2 ORDER BY sequence LIMIT ?3").map_err(err)?;
    let rows=stmt.query_map(params![destination,after,max_batches],|r|Ok((r.get::<_,i64>(0)?,
        r.get::<_,String>(1)?,r.get::<_,usize>(2)?,r.get::<_,bool>(3)?))).map_err(err)?
        .collect::<rusqlite::Result<Vec<_>>>().map_err(err)?;
    drop(stmt);
    let expected=(last-after).min(max_batches as i64) as usize;
    if rows.len()!=expected{return Err("Source verification found missing or unexpected frames".into());}
    // Same source-to-receiver lock order as delivery and owned history.
    // Do not create a database or repair anything in this operation.
    let receiver=if rows.iter().any(|r|r.3){archive::open(cfg,false)?}else{None};
    let snapshot=receiver.as_ref().map(|c|c.unchecked_transaction().map_err(err)).transpose()?;
    let mut pending=0usize;let mut delivered=0usize;
    for (i,(seq,digest,records,acked)) in rows.iter().enumerate(){
        if *seq!=after+i as i64+1||!(1..=64).contains(records){return Err("Invalid source frame metadata".into());}
        if *acked{
            let conn=snapshot.as_ref().ok_or("Delivered source archive unavailable")?;
            let receipt:Option<(String,usize)>=conn.query_row("SELECT digest,records FROM transcript_capture_batches
                WHERE conversation=?1 AND sequence=?2",params![destination,seq],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(err)?;
            if receipt.as_ref().is_none_or(|(d,n)|d!=digest||n!=records){return Err(format!("Delivered frame {seq} receipt mismatch"));}
            let (count,first,last):(usize,Option<i64>,Option<i64>)=conn.query_row("SELECT count(*),min(ordinal),max(ordinal)
                FROM transcript_capture_order WHERE conversation=?1 AND sequence=?2",params![destination,seq],
                |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(err)?;
            if count!=*records||first!=Some(0)||last!=Some(*records as i64-1){return Err(format!("Delivered frame {seq} membership mismatch"));}
        }
        // Reuse exact body reconstruction and canonical digest check.
        super::host::read_batch(&tx,snapshot.as_deref(),&destination,*seq)
            .map_err(|_|format!("Source frame {seq} failed exact verification"))?;
        if *acked{delivered+=1;}else{pending+=1;}
    }
    if let Some(snapshot)=snapshot{snapshot.commit().map_err(err)?;}
    tx.commit().map_err(err)?;
    result["verified_pending"]=json!(pending);result["verified_delivered"]=json!(delivered);
    let through=after+rows.len() as i64;
    result["next_after_sequence"]=json!((through<last).then_some(through));
    result["verified_through"]=json!(through);
    Ok(result)
}
pub(super) fn drain(cfg:&AppConfig,conversation:&str,max_batches:u32)->R<Value>{
    enabled(cfg)?;let destination=source(conversation)?;
    if !(1..=64).contains(&max_batches){return Err("Drain limit must be 1..64 batches".into());}
    if open(cfg,false)?.is_none(){
        return Ok(json!({"conversation":destination,"delivered_batches":0,"replayed_batches":0,"more":false}));
    }
    let mut queue=open(cfg,true)?.ok_or("Source queue unavailable")?;
    // Fixed lock order: source first, then archive. The only other source
    // writers (enqueue/discard) never open the archive. No network IO.
    let tx=queue.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    let retired:Option<bool>=tx.query_row("SELECT retired FROM spool_sources WHERE conversation=?1",[&destination],|r|r.get(0)).optional().map_err(err)?;
    let Some(retired)=retired else{return Ok(json!({"conversation":destination,"delivered_batches":0,"replayed_batches":0,"more":false}));};
    if retired{return Err("Source identity retired".into());}
    let pending:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM spool_batches WHERE conversation=?1 AND payload IS NOT NULL)",
        [&destination],|r|r.get(0)).map_err(err)?;
    if !pending{return Ok(json!({"conversation":destination,"delivered_batches":0,"replayed_batches":0,"more":false}));}
    let mut receiver=archive::open(cfg,true)?.ok_or("Archive unavailable")?;
    let receiver_tx=receiver.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    let mut delivered=0u32;
    let mut replayed=0u32;
    for _ in 0..max_batches{
        let next:Option<(i64,String,usize,Vec<u8>)>=tx.prepare_cached(
            "SELECT sequence,digest,records,payload FROM spool_batches WHERE conversation=?1 AND payload IS NOT NULL ORDER BY sequence LIMIT 1").map_err(err)?
            .query_row([&destination],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional().map_err(err)?;
        let Some((sequence,digest,records,payload))=next else{break;};
        let messages=read_canonical_messages(payload,&digest,records)?;
        if !(1..=MAX_ID).contains(&sequence){return Err("Capture sequence must be 1..9007199254740991".into());}
        let frame=CaptureFrame{sequence,messages};
        let receipt=capture_frame_in(&receiver_tx,&destination,&frame,&chrono::Utc::now().to_rfc3339(),&digest)?;
        if receipt["digest"]!=digest||receipt["sequence"]!=sequence||receipt["records"]!=records{
            return Err("Archive receipt did not match queued source batch".into());
        }
        replayed+=u32::from(receipt["replayed"]==true);
        tx.execute("UPDATE spool_batches SET payload=NULL WHERE conversation=?1 AND sequence=?2",
            params![destination,sequence]).map_err(err)?;
        delivered+=1;
    }
    let more:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM spool_batches WHERE conversation=?1 AND payload IS NOT NULL)",
        [&destination],|r|r.get(0)).map_err(err)?;
    // Commit the entire bounded receiver group first. If the source
    // commit fails, every affected frame is available for exact replay.
    receiver_tx.commit().map_err(err)?;
    tx.commit().map_err(err)?;
    Ok(json!({"conversation":destination,"delivered_batches":delivered,"replayed_batches":replayed,"more":more}))
}
pub(super) fn discard(cfg:&AppConfig,conversation:&str)->R<Value>{
    let conversation=source(conversation)?;
    if open(cfg,false)?.is_none(){return Ok(json!({"conversation":conversation,"discarded_batches":0,"retired":false}));}
    let mut conn=open(cfg,true)?.ok_or("Source queue unavailable")?;
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    let n=tx.execute("DELETE FROM spool_batches WHERE conversation=?1",[&conversation]).map_err(err)?;
    super::host::discard_in(&tx,&conversation)?;
    let retired=tx.execute("UPDATE spool_sources SET retired=1 WHERE conversation=?1",[&conversation]).map_err(err)?!=0;
    tx.commit().map_err(err)?;
    Ok(json!({"conversation":conversation,"discarded_batches":n,"retired":retired,
        "archive_deleted":false}))
}

#[cfg(test)]
mod tests{
    use super::*;
    use super::super::capture_frame;
    fn message(id:&str,text:&str)->Message{Message{message_id:id.into(),role:"user".into(),text:text.into()}}
    #[test]
    fn canonical_queue_verification_matches_serializer_and_rejects_equivalent_encodings(){
        let controls:String=(1..32).map(|c|char::from_u32(c).unwrap()).collect();
        let bodies=["plain".to_owned(),"é É 東京 🚀 \"quoted\" \\ slash /".to_owned(),controls,
            "x\n\"\\é🚀".repeat(10000),String::new()];
        for body in bodies{
            let messages=[message("first",&body),message("second","next")];
            let raw=serde_json::to_vec(&messages).unwrap();
            let digest=crate::util::sha256_hex(&raw);
            assert!(canonical_messages(&raw,&messages));
            assert_eq!(read_canonical_messages(raw.clone(),&digest,2).unwrap()[0].text,body);
            let mut spaced=raw.clone();spaced.insert(1,b' ');
            assert!(read_canonical_messages(spaced.clone(),&crate::util::sha256_hex(&spaced),2).is_err());
            assert!(read_canonical_messages(raw,&digest,1).is_err());
        }
        for raw in [
            br#"[{"message_id":"m","role":"user","text":"\u0061"}]"#.as_slice(),
            br#"[{"role":"user","message_id":"m","text":"a"}]"#,
            br#"[{"message_id":"m","role":"user","text":"\u000A"}]"#,
            br#"[{"message_id":"m","role":"user","text":"\/"}]"#,
            br#"[{"message_id":"m","role":"user","text":"\ud83d\ude80"}]"#,
        ]{
            assert!(serde_json::from_slice::<Vec<Message>>(raw).is_ok());
            assert!(read_canonical_messages(raw.to_vec(),&crate::util::sha256_hex(raw),1).is_err());
        }
    }
    #[test]
    fn noncanonical_payload_with_matching_digest_never_reaches_archive(){
        let (_root,cfg)=super::super::tests::fixture();
        enqueue(&cfg,"fixture","one",&[message("m","a")]).unwrap();
        let raw=br#"[{"message_id":"m","role":"user","text":"\u0061"}]"#;
        let conn=open(&cfg,true).unwrap().unwrap();
        conn.execute("UPDATE spool_batches SET payload=?1,digest=?2",params![raw.as_slice(),crate::util::sha256_hex(raw)]).unwrap();
        drop(conn);
        assert!(verify(&cfg,"fixture",0,1).is_err());
        assert!(drain(&cfg,"fixture",1).is_err());
        assert_eq!(status(&cfg,"fixture").unwrap()["pending_batches"],1);
        assert_eq!(super::super::capture_status(&cfg,"spool:fixture").unwrap()["messages"],0);
    }
    #[test]
    fn compression_envelope_rejects_invalid_lengths_trailing_and_truncated_streams(){
        let raw=vec![b'x';100_000];
        let digest=crate::util::sha256_hex(&raw);
        let stored=store_payload(raw.clone()).unwrap();
        assert!(stored.starts_with(COMPRESSED_MAGIC));
        assert_eq!(decode_payload(stored.clone(),&digest).unwrap(),raw);
        let mut oversized=stored.clone();
        oversized[4..8].copy_from_slice(&(u32::MAX).to_le_bytes());
        assert!(decode_payload(oversized,&digest).is_err());
        let mut trailing=stored.clone();trailing.push(0);
        assert!(decode_payload(trailing,&digest).is_err());
        let mut truncated=stored;truncated.pop();
        assert!(decode_payload(truncated,&digest).is_err());
        let short=b"small exact payload".to_vec();
        assert_eq!(store_payload(short.clone()).unwrap(),short);
        let mut seed=1234567u32;
        let noisy=(0..65_536).map(|_|{seed^=seed<<13;seed^=seed>>17;seed^=seed<<5;seed as u8}).collect::<Vec<_>>();
        assert_eq!(store_payload(noisy.clone()).unwrap(),noisy);
    }
    #[test]
    fn large_queue_payload_is_lossless_and_corruption_preserves_pending_frame(){
        let(_root,cfg)=super::super::tests::fixture();
        let body="exact renderer ABI é 🚀 \n".repeat(3000);
        let first=[message("large",&body)];
        let receipt=enqueue(&cfg,"fixture","one",&first).unwrap();
        let conn=open(&cfg,false).unwrap().unwrap();
        let raw:Vec<u8>=conn.query_row("SELECT payload FROM spool_batches",[],|r|r.get(0)).unwrap();
        assert!(raw.len()<body.len()/4);
        drop(conn);
        assert_eq!(verify(&cfg,"fixture",0,1).unwrap()["verified_pending"],1);
        assert_eq!(enqueue(&cfg,"fixture","one",&first).unwrap()["digest"],receipt["digest"]);
        let mut corrupt=raw.clone();
        let last=corrupt.len()-1;corrupt[last]^=1;
        let conn=open(&cfg,true).unwrap().unwrap();
        conn.execute("UPDATE spool_batches SET payload=?1",[&corrupt]).unwrap();drop(conn);
        assert!(drain(&cfg,"fixture",1).is_err());
        assert!(verify(&cfg,"fixture",0,1).is_err());
        assert_eq!(status(&cfg,"fixture").unwrap()["pending_batches"],1);
        assert_eq!(super::super::capture_status(&cfg,"spool:fixture").unwrap()["messages"],0);
        let conn=open(&cfg,true).unwrap().unwrap();
        conn.execute("UPDATE spool_batches SET payload=?1",[&raw]).unwrap();drop(conn);
        assert_eq!(drain(&cfg,"fixture",1).unwrap()["delivered_batches"],1);
        assert_eq!(verify(&cfg,"fixture",0,1).unwrap()["verified_delivered"],1);
        let receiver=archive::open(&cfg,false).unwrap().unwrap();
        let stored:String=receiver.query_row("SELECT body FROM transcript_messages",[],|r|r.get(0)).unwrap();
        assert_eq!(stored,body);
        drop(receiver);
        let conn=archive::open(&cfg,true).unwrap().unwrap();
        conn.execute("UPDATE transcript_messages SET body='tampered' WHERE conversation='spool:fixture'",[]).unwrap();
        drop(conn);
        assert!(verify(&cfg,"fixture",0,1).is_err());
    }
    #[test]
    fn source_commit_survives_restart_and_lost_archive_ack(){
        let(_root,cfg)=super::super::tests::fixture();
        assert_eq!(status(&cfg,"host").unwrap()["exists"],false);
        assert!(!crate::memory::memory_dir(&cfg).exists());
        let first=[message("a","exact é 🚀")];
        let second=[message("b","second")];
        assert_eq!(enqueue(&cfg,"host","one",&first).unwrap()["sequence"],1);
        assert_eq!(enqueue(&cfg,"host","one",&first).unwrap()["replayed"],true);
        assert!(enqueue(&cfg,"host","one",&[message("a","changed")]).is_err());
        assert_eq!(enqueue(&cfg,"host","two",&second).unwrap()["sequence"],2);
        assert!(archive::open(&cfg,false).unwrap().is_none());
        // Model the crash window: archive commit succeeded, source ack
        // transaction never happened. The queue still owns its payload.
        let mut receiver=archive::open(&cfg,true).unwrap().unwrap();
        capture_frame(&mut receiver,"spool:host",&CaptureFrame{sequence:1,messages:vec![message("a","exact é 🚀")]},"now").unwrap();
        drop(receiver);
        let receipt=drain(&cfg,"host",1).unwrap();
        assert_eq!(receipt["replayed_batches"],1);assert_eq!(receipt["more"],true);
        assert_eq!(status(&cfg,"host").unwrap()["pending_batches"],1);
        let replay=enqueue(&cfg,"host","one",&first).unwrap();
        assert_eq!(replay["delivered"],true);
        assert_eq!(replay["sequence"],1);
        assert_eq!(drain(&cfg,"host",32).unwrap()["delivered_batches"],1);
        assert_eq!(status(&cfg,"host").unwrap()["pending_bytes"],0);
        assert_eq!(status(&cfg,"host").unwrap()["delivered_batches"],2);
        assert_eq!(super::super::capture_status(&cfg,"spool:host").unwrap()["messages"],2);
        let receipt=discard(&cfg,"host").unwrap();
        assert_eq!(receipt["retired"],true);
        assert!(enqueue(&cfg,"host","three",&second).is_err());
        assert_eq!(super::super::capture_status(&cfg,"spool:host").unwrap()["messages"],2);
    }
    #[test]
    fn queue_scope_opt_in_and_failed_destination_preserve_pending_records(){
        let(root,mut cfg)=super::super::tests::fixture();
        cfg.memory.transcripts_enabled=Some(false);
        assert!(enqueue(&cfg,"host","one",&[message("m","denied")]).is_err());
        assert!(!crate::memory::memory_dir(&cfg).exists());
        cfg.memory.transcripts_enabled=Some(true);
        enqueue(&cfg,"host","one",&[message("m","queued")]).unwrap();
        let other=root.path().join("other");std::fs::create_dir(&other).unwrap();
        let mut isolated=cfg.clone();isolated.work_dir=other;
        assert_eq!(status(&isolated,"host").unwrap()["exists"],false);
        let conn=open(&cfg,false).unwrap().unwrap();
        assert!(conn.query_row("SELECT payload FROM spool_batches",[],|r|r.get::<_,Vec<u8>>(0)).unwrap().len()>0);
        drop(conn);
        // A conflicting receiver receipt must not acknowledge source text.
        let mut receiver=archive::open(&cfg,true).unwrap().unwrap();
        capture_frame(&mut receiver,"spool:host",&CaptureFrame{sequence:1,messages:vec![message("m","different")]},"now").unwrap();
        drop(receiver);
        assert!(drain(&cfg,"host",32).is_err());
        assert_eq!(status(&cfg,"host").unwrap()["pending_batches"],1);
        cfg.memory.transcripts_enabled=Some(false);
        assert!(drain(&cfg,"host",32).is_err());
        assert_eq!(discard(&cfg,"host").unwrap()["retired"],true);
        assert_eq!(status(&cfg,"host").unwrap()["pending_bytes"],0);
    }
    #[test]
    fn conflicting_later_frame_rolls_back_entire_delivery_group(){
        let(_root,cfg)=super::super::tests::fixture();
        enqueue(&cfg,"host","one",&[message("m","original")]).unwrap();
        enqueue(&cfg,"host","two",&[message("m","conflicting revision")]).unwrap();
        assert!(drain(&cfg,"host",32).is_err());
        assert_eq!(status(&cfg,"host").unwrap()["pending_batches"],2);
        assert_eq!(super::super::capture_status(&cfg,"spool:host").unwrap()["messages"],0);
        assert_eq!(drain(&cfg,"host",1).unwrap()["delivered_batches"],1);
        assert!(drain(&cfg,"host",32).is_err());
        assert_eq!(status(&cfg,"host").unwrap()["pending_batches"],1);
        assert!(super::super::delete(&cfg,"spool:host").is_err());
        discard(&cfg,"host").unwrap();
        assert_eq!(super::super::delete(&cfg,"spool:host").unwrap()["deleted"],1);
    }
}

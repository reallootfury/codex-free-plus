//! Explicit offline diagnostics. No repair, no private content in receipts.
use super::{R,Message,CaptureFrame,archive,enabled,err,present,frame_digest,MAX_ID};
use crate::types::AppConfig;
use rusqlite::{Connection,TransactionBehavior};
use serde_json::{Value,json};
fn table(c:&Connection,name:&str)->R<bool>{
    c.prepare_cached("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)")
        .map_err(err)?.query_row([name],|r|r.get(0)).map_err(err)
}
fn folds(c:&Connection,sql:&str)->R<usize>{
    let mut stmt=c.prepare(sql).map_err(err)?;
    let mut rows=stmt.query([]).map_err(err)?;
    let mut count=0;
    while let Some(row)=rows.next().map_err(err)?{
        let original=row.get_ref(0).map_err(err)?.as_str().map_err(err)?;
        let folded=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
        if original.to_lowercase()!=folded{return Err("Archive folded text mismatch".into());}
        count+=1;
    }
    Ok(count)
}
fn fts(c:&Connection,sql:&str,name:&str)->R<()>{
    // SQLite exposes FTS integrity-check as an INSERT control command.
    // The caller always rolls back the enclosing transaction.
    c.execute(sql,[]).map_err(|_|format!("Archive {name} integrity check failed"))?;
    Ok(())
}
fn transcript_records(c:&Connection)->R<usize>{
    // Validate metadata while scanning the existing bodies for folded parity.
    // Never include identifiers or text in an error or receipt.
    let mut stmt=c.prepare("SELECT id,conversation,message_id,role,body,body_fold FROM transcript_messages").map_err(err)?;
    let mut rows=stmt.query([]).map_err(err)?;
    let mut count=0;
    while let Some(row)=rows.next().map_err(err)?{
        let id:i64=row.get(0).map_err(err)?;
        let conversation=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
        let message_id=row.get_ref(2).map_err(err)?.as_str().map_err(err)?;
        let role=row.get_ref(3).map_err(err)?.as_str().map_err(err)?;
        let body=row.get_ref(4).map_err(err)?.as_str().map_err(err)?;
        let folded=row.get_ref(5).map_err(err)?.as_str().map_err(err)?;
        if !(1..=MAX_ID).contains(&id)||super::label(conversation).is_err()
            ||super::label(message_id).is_err()||!matches!(role,"user"|"assistant")
            ||body.len()>super::text_limit(conversation)||body.contains('\0'){
            return Err("Archive visible record metadata invalid".into());
        }
        if body.to_lowercase()!=folded{return Err("Archive folded text mismatch".into());}
        count+=1;
    }
    Ok(count)
}
fn transcript_membership(c:&Connection)->R<()>{
    // Both configured FTS tables use columnsize=1 (the default). The
    // documented FTS5 docsize shadow table includes even zero-token rows.
    // Query the actual index membership, not external-content SELECTs,
    // which can return originals that were never indexed.
    let bad:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM transcript_messages n
        WHERE n.conversation NOT GLOB 'export-alternates:*'
          AND NOT EXISTS(SELECT 1 FROM transcript_fts_docsize d WHERE d.id=n.id))
        OR EXISTS(SELECT 1 FROM transcript_fts_docsize d
          WHERE NOT EXISTS(SELECT 1 FROM transcript_messages n WHERE n.id=d.id
            AND n.conversation NOT GLOB 'export-alternates:*'))",[],|r|r.get(0)).map_err(err)?;
    if bad{return Err("Archive transcript FTS membership mismatch".into());}
    Ok(())
}
fn stem_membership(c:&Connection,report:&mut Value)->R<()>{
    let index=table(c,"transcript_word_fts")?;
    let pending=table(c,"transcript_word_pending")?;
    let progress=table(c,"transcript_word_progress")?;
    if index!=pending||index!=progress{return Err("Archive stem FTS schema incomplete".into());}
    if !index{return Ok(());}
    fts(c,"INSERT INTO transcript_word_fts(transcript_word_fts) VALUES('integrity-check')","stem FTS")?;
    let (cursor,cutoff):(i64,i64)=c.query_row("SELECT cursor,cutoff FROM transcript_word_progress WHERE singleton=1",[],|r|Ok((r.get(0)?,r.get(1)?))).map_err(|_|"Archive stem FTS checkpoint missing")?;
    if cursor<0||cutoff<cursor||cutoff>MAX_ID{return Err("Archive stem FTS checkpoint invalid".into());}
    let dirty:usize=c.query_row("SELECT count(*) FROM transcript_word_pending",[],|r|r.get(0)).map_err(err)?;
    // During initial backfill only the clean prefix is guaranteed.
    // After that, all clean IDs must be indexed. Dirty IDs may be
    // absent, present or deleted until the pending queue is drained.
    let bad:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM transcript_messages n
        WHERE n.conversation NOT GLOB 'export-alternates:*' AND (?1=?2 OR n.id<=?1)
          AND NOT EXISTS(SELECT 1 FROM transcript_word_pending p WHERE p.id=n.id)
          AND NOT EXISTS(SELECT 1 FROM transcript_word_fts_docsize d WHERE d.id=n.id))
        OR EXISTS(SELECT 1 FROM transcript_word_fts_docsize d
          WHERE NOT EXISTS(SELECT 1 FROM transcript_word_pending p WHERE p.id=d.id)
            AND NOT EXISTS(SELECT 1 FROM transcript_messages n WHERE n.id=d.id
              AND n.conversation NOT GLOB 'export-alternates:*' AND (?1=?2 OR n.id<=?1)))",
        rusqlite::params![cursor,cutoff],|r|r.get(0)).map_err(err)?;
    if bad{return Err("Archive stem FTS membership mismatch".into());}
    report["stem_fts"]=json!("internal_only");
    report["stem_index_membership"]=json!(if cursor==cutoff&&dirty==0{"checked"}else{"partial_pending_or_backfill"});
    report["stem_pending_rows"]=json!(dirty);
    report["stem_through_row_id"]=json!(cursor);
    report["stem_initial_cutoff"]=json!(cutoff);
    Ok(())
}
fn supersessions(c:&Connection)->R<usize>{
    if !super::policy::exists(c)?{return Ok(0);}
    let bad:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM transcript_supersession s
        LEFT JOIN transcript_messages old ON old.id=s.old_id
        LEFT JOIN transcript_messages new ON new.id=s.new_id
        WHERE old.id IS NULL OR new.id IS NULL OR old.id=new.id
          OR old.conversation GLOB 'export-alternates:*' OR new.conversation GLOB 'export-alternates:*')",
        [],|r|r.get(0)).map_err(err)?;
    if bad{return Err("Archive supersession reference invalid".into());}
    let total:usize=c.query_row("SELECT count(*) FROM transcript_supersession",[],|r|r.get(0)).map_err(err)?;
    // Each old ID has at most one replacement. Walk backwards from
    // terminal replacements using the target index: each acyclic edge
    // is visited once, while cycles cannot reach any terminal node.
    // Unlike a walk from every root, this avoids quadratic chain scans.
    let resolved:usize=c.query_row("WITH RECURSIVE resolved(id) AS (
        SELECT s.old_id FROM transcript_supersession s
          WHERE NOT EXISTS(SELECT 1 FROM transcript_supersession next WHERE next.old_id=s.new_id)
        UNION ALL SELECT s.old_id FROM transcript_supersession s JOIN resolved r ON s.new_id=r.id)
        SELECT count(*) FROM resolved",[],|r|r.get(0)).map_err(err)?;
    if total!=resolved{return Err("Archive supersession cycle detected".into());}
    Ok(total)
}
fn codex_scope(s:&str)->bool{
    super::label(s).is_ok()&&s.strip_prefix("codex-items:").is_some_and(|id|!id.is_empty())
}
fn revision_token(s:&str)->bool{
    s.len()==64&&s.bytes().all(|b|b.is_ascii_digit()||matches!(b,b'a'..=b'f'))
}
fn sync_checkpoints(c:&Connection,report:&mut Value)->R<()>{
    let mut backfills=0;
    let mut follows=0;
    let mut retired=0;
    let mut full_coverage=0;
    if table(c,"transcript_backfill_progress")?{
        let mut stmt=c.prepare("SELECT conversation,revision,blocked_active FROM transcript_backfill_progress").map_err(err)?;
        let mut rows=stmt.query([]).map_err(err)?;
        while let Some(row)=rows.next().map_err(err)?{
            let scope=row.get_ref(0).map_err(err)?.as_str().map_err(err)?;
            let token=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
            let blocked:i64=row.get(2).map_err(err)?;
            if !codex_scope(scope)||!revision_token(token)||!(0..=1).contains(&blocked)
                ||!matches!(super::backfill::progress_status(c,scope),Ok(Some(_))){
                return Err("Archive backfill checkpoint invalid".into());
            }
            backfills+=1;
        }
    }
    if table(c,"transcript_follow_retired")?{
        let mut stmt=c.prepare("SELECT conversation FROM transcript_follow_retired").map_err(err)?;
        let mut rows=stmt.query([]).map_err(err)?;
        while let Some(row)=rows.next().map_err(err)?{
            let scope=row.get_ref(0).map_err(err)?.as_str().map_err(err)?;
            if !codex_scope(scope){return Err("Archive retired follow checkpoint invalid".into());}
            retired+=1;
        }
        if table(c,"transcript_follow_progress")?{
            let overlap:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM transcript_follow_progress f
                JOIN transcript_follow_retired r ON f.conversation=r.conversation)",[],|r|r.get(0)).map_err(err)?;
            if overlap{return Err("Archive retired follow checkpoint has active progress".into());}
        }
    }
    if table(c,"transcript_follow_progress")?{
        let mut stmt=c.prepare("SELECT conversation,revision FROM transcript_follow_progress").map_err(err)?;
        let mut rows=stmt.query([]).map_err(err)?;
        while let Some(row)=rows.next().map_err(err)?{
            let scope=row.get_ref(0).map_err(err)?.as_str().map_err(err)?;
            let token=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
            if !codex_scope(scope)||!revision_token(token){return Err("Archive follow checkpoint invalid".into());}
            let status=super::follow::status(c,scope).ok().flatten().ok_or("Archive follow checkpoint invalid")?;
            if !status["last_full_coverage"].is_null(){full_coverage+=1;}
            follows+=1;
        }
    }
    report["verified_backfill_checkpoints"]=json!(backfills);
    report["verified_follow_checkpoints"]=json!(follows);
    report["verified_retired_follow_scopes"]=json!(retired);
    report["follow_checkpoints_with_full_coverage_receipts"]=json!(full_coverage);
    Ok(())
}

fn web_retirements(c: &Connection) -> R<usize> {
    if !super::web_retirement_present(c)? { return Ok(0); }
    if present(c)? {
        let overlap: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM transcript_web_retired r
             JOIN transcript_messages m ON r.conversation=m.conversation)",
            [], |row| row.get(0),
        ).map_err(err)?;
        if overlap { return Err("Archive retired browser conversation contains captured messages".into()); }
    }
    let mut statement = c.prepare("SELECT conversation FROM transcript_web_retired").map_err(err)?;
    let mut rows = statement.query([]).map_err(err)?;
    let mut count = 0usize;
    while let Some(row) = rows.next().map_err(err)? {
        let conversation = row.get_ref(0).map_err(err)?.as_str().map_err(err)?;
        if super::label(conversation).is_err()
            || !conversation.strip_prefix(super::WEB_VISIBLE_PREFIX).is_some_and(|id| !id.is_empty())
        {
            return Err("Archive retired browser conversation identifier is invalid".into());
        }
        count += 1;
    }
    Ok(count)
}

fn capture(c:&Connection,report:&mut Value)->R<()>{
    if !table(c,"transcript_capture_batches")?{return Ok(());}
    let has_order=table(c,"transcript_capture_order")?;
    let invalid:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM transcript_capture_batches
        WHERE sequence<1 OR sequence>9007199254740991 OR records<1 OR records>64
        OR inserted<0 OR inserted>records OR length(digest)<>64
        OR digest GLOB '*[^0-9a-f]*')",[],|r|r.get(0)).map_err(err)?;
    let gaps:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM transcript_capture_batches
        GROUP BY conversation HAVING min(sequence)<>1 OR max(sequence)<>count(*))",[],|r|r.get(0)).map_err(err)?;
    if invalid||gaps{return Err("Archive capture receipt metadata invalid".into());}
    if !has_order{
        let count:usize=c.query_row("SELECT count(*) FROM transcript_capture_batches",[],|r|r.get(0)).map_err(err)?;
        report["incomplete_membership_frames"]=json!(count);
        report["capture_membership"]=json!("legacy_order_absent");
        return Ok(());
    }
    let bad:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM transcript_capture_order o
        LEFT JOIN transcript_capture_batches b ON b.conversation=o.conversation AND b.sequence=o.sequence
        LEFT JOIN transcript_messages n ON n.conversation=o.conversation AND n.message_id=o.message_id
        WHERE b.sequence IS NULL OR n.id IS NULL OR o.ordinal<0 OR o.ordinal>=b.records)",[],|r|r.get(0)).map_err(err)?;
    if bad{return Err("Archive capture membership contains invalid references".into());}
    let mut receipts=c.prepare("SELECT conversation,sequence,digest,records FROM transcript_capture_batches ORDER BY conversation,sequence").map_err(err)?;
    let mut rows=receipts.query([]).map_err(err)?;
    let mut members=c.prepare("SELECT n.message_id,n.role,n.body FROM transcript_capture_order o
        JOIN transcript_messages n ON n.conversation=o.conversation AND n.message_id=o.message_id
        WHERE o.conversation=?1 AND o.sequence=?2 ORDER BY o.ordinal LIMIT 65").map_err(err)?;
    let mut verified=0usize;
    let mut missing=0usize;
    while let Some(row)=rows.next().map_err(err)?{
        let conversation=row.get_ref(0).map_err(err)?.as_str().map_err(err)?;
        let sequence:i64=row.get(1).map_err(err)?;
        let digest=row.get_ref(2).map_err(err)?.as_str().map_err(err)?;
        let count:usize=row.get(3).map_err(err)?;
        let mut frame=CaptureFrame{sequence,messages:Vec::with_capacity(count)};
        let mut parts=members.query(rusqlite::params![conversation,sequence]).map_err(err)?;
        while let Some(part)=parts.next().map_err(err)?{
            let body=part.get_ref(2).map_err(err)?.as_str().map_err(err)?;
            if body.len()>super::MAX_TEXT{return Err("Archive capture member exceeds text limit".into());}
            frame.messages.push(Message{message_id:part.get(0).map_err(err)?,role:part.get(1).map_err(err)?,text:body.to_owned()});
        }
        if frame.messages.len()!=count{missing+=1;continue;}
        if frame_digest(&frame)?!=digest{return Err("Archive capture frame digest mismatch".into());}
        verified+=1;
    }
    report["capture_membership"]=json!("references_and_complete_frame_digests_checked");
    report["verified_capture_frames"]=json!(verified);
    report["incomplete_membership_frames"]=json!(missing);
    Ok(())
}
fn revisions(c:&Connection)->R<usize>{
    if !super::source_revisions::exists(c)?{return Ok(0);}
    let mut stmt=c.prepare("SELECT r.id,r.role,r.body,r.digest,n.id FROM transcript_source_revisions r
        LEFT JOIN transcript_messages n ON n.id=r.original_id AND n.conversation=r.conversation").map_err(err)?;
    let mut rows=stmt.query([]).map_err(err)?;
    let mut count=0;
    while let Some(row)=rows.next().map_err(err)?{
        let id:i64=row.get(0).map_err(err)?;
        let role=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
        let body=row.get_ref(2).map_err(err)?.as_str().map_err(err)?;
        let hash=row.get_ref(3).map_err(err)?.as_str().map_err(err)?;
        if !(1..=MAX_ID).contains(&id)||row.get::<_,Option<i64>>(4).map_err(err)?.is_none()
            ||!matches!(role,"user"|"assistant")||body.len()>super::MAX_TEXT||body.contains('\0')
            ||super::source_revisions::digest(role,body)?!=hash{
            return Err("Archive source revision integrity mismatch".into());
        }
        count+=1;
    }
    Ok(count)
}
pub(super) fn verify(cfg:&AppConfig)->R<Value>{
    enabled(cfg)?;
    let Some(mut c)=archive::open(cfg,false)?else{return Ok(json!({"exists":false,"verified":false}));};
    // No creation, migration, repair or quota update. The FTS control
    // command requires a writable transaction even though it is diagnostic.
    c.pragma_update(None,"query_only",false).map_err(err)?;
    let tx=c.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    let result=(||->R<Value>{
        let ok:String=tx.query_row("PRAGMA integrity_check(1)",[],|r|r.get(0)).map_err(|_|"Archive SQLite integrity check failed")?;
        if ok!="ok"{return Err("Archive SQLite integrity check failed".into());}
        let notes=folds(&tx,"SELECT key,key_fold FROM archive_notes")?;
        folds(&tx,"SELECT value,value_fold FROM archive_notes")?;
        fts(&tx,"INSERT INTO archive_fts(archive_fts,rank) VALUES('integrity-check',1)","note FTS")?;
        let mut report=json!({"exists":true,"verified":true,"sqlite":"integrity_checked","notes":notes,
            "note_fts":"content_checked","transcript_fts":"absent","transcripts":0,
            "stem_fts":"absent","capture_membership":"absent","local_only":true,
            "transcript_index_membership":"absent","stem_index_membership":"absent",
            "coverage":"structural_and_selected_index_consistency_not_host_completeness"});
        report["verified_retired_web_scopes"] = json!(web_retirements(&tx)?);
        if present(&tx)?{
            report["transcripts"]=json!(transcript_records(&tx)?);
            transcript_membership(&tx)?;
            report["transcript_index_membership"]=json!("checked");
            let alternates:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM transcript_messages WHERE conversation GLOB 'export-alternates:*')",[],|r|r.get(0)).map_err(err)?;
            // Alternate branches are intentionally not in the index,
            // so rank=1 would produce a false corruption report.
            if alternates{
                fts(&tx,"INSERT INTO transcript_fts(transcript_fts,rank) VALUES('integrity-check',0)","transcript FTS")?;
                report["transcript_fts"]=json!("internal_only_alternates_present");
            }else{
                fts(&tx,"INSERT INTO transcript_fts(transcript_fts,rank) VALUES('integrity-check',1)","transcript FTS")?;
                report["transcript_fts"]=json!("content_checked");
            }
            stem_membership(&tx,&mut report)?;
            report["verified_supersessions"]=json!(supersessions(&tx)?);
            sync_checkpoints(&tx,&mut report)?;
            capture(&tx,&mut report)?;
            report["verified_source_revisions"]=json!(revisions(&tx)?);
        }
        Ok(report)
    })();
    tx.rollback().map_err(err)?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{import,stem,tests::fixture};

    fn msg(id:&str,body:&str)->Message {
        Message{message_id:id.into(),role:"user".into(),text:body.into()}
    }

    #[test]
    fn audit_detects_missing_and_excluded_ranked_rows_with_alternates() {
        let (_root,cfg)=fixture();
        import(&cfg,"chat",&[msg("a","searchable engineering evidence"),msg("b","x")],"now").unwrap();
        import(&cfg,"export-alternates:chat",&[msg("alt","alternate evidence")],"now").unwrap();
        assert_eq!(verify(&cfg).unwrap()["transcript_index_membership"],"checked");
        let c=archive::open(&cfg,true).unwrap().unwrap();
        c.execute("INSERT INTO transcript_fts(transcript_fts,rowid,body_fold) VALUES('delete',1,'searchable engineering evidence')",[]).unwrap();
        assert!(verify(&cfg).unwrap_err().contains("transcript FTS membership"));
        c.execute("INSERT INTO transcript_fts(rowid,body_fold) VALUES(1,'searchable engineering evidence')",[]).unwrap();
        c.execute("INSERT INTO transcript_fts(rowid,body_fold) VALUES(3,'alternate evidence')",[]).unwrap();
        assert!(verify(&cfg).unwrap_err().contains("transcript FTS membership"));
    }

    #[test]
    fn audit_distinguishes_stem_backfill_from_silent_loss() {
        let (_root,cfg)=fixture();
        import(&cfg,"chat",&[msg("a","compilation"),msg("b","x")],"now").unwrap();
        assert_eq!(stem::build(&cfg,1).unwrap()["ready"],false);
        assert_eq!(verify(&cfg).unwrap()["stem_index_membership"],"partial_pending_or_backfill");
        assert_eq!(stem::build(&cfg,64).unwrap()["ready"],true);
        assert_eq!(verify(&cfg).unwrap()["stem_index_membership"],"checked");
        let c=archive::open(&cfg,true).unwrap().unwrap();
        c.execute("DELETE FROM transcript_word_fts WHERE rowid=1",[]).unwrap();
        assert!(verify(&cfg).unwrap_err().contains("stem FTS membership"));
    }

    #[test]
    fn audit_detects_invalid_visible_record_metadata() {
        let (_root,cfg)=fixture();
        import(&cfg,"chat",&[msg("a","valid body")],"now").unwrap();
        let c=archive::open(&cfg,true).unwrap().unwrap();
        c.execute("UPDATE transcript_messages SET role='tool' WHERE id=1",[]).unwrap();
        assert!(verify(&cfg).unwrap_err().contains("visible record metadata"));
    }

    #[test]
    fn audit_rejects_supersession_cycles_and_dangling_replacements() {
        let (_root,cfg)=fixture();
        import(&cfg,"chat",&[msg("a","first"),msg("b","second"),msg("c","third")],"now").unwrap();
        super::super::policy::declare(&cfg,("chat","a"),Some(("chat","b"))).unwrap();
        super::super::policy::declare(&cfg,("chat","b"),Some(("chat","c"))).unwrap();
        assert_eq!(verify(&cfg).unwrap()["verified_supersessions"],2);
        let c=archive::open(&cfg,true).unwrap().unwrap();
        c.execute("INSERT INTO transcript_supersession VALUES(3,1,'now')",[]).unwrap();
        assert!(verify(&cfg).unwrap_err().contains("supersession cycle"));
        c.execute("DELETE FROM transcript_supersession WHERE old_id=3",[]).unwrap();
        c.execute("UPDATE transcript_supersession SET new_id=999 WHERE old_id=2",[]).unwrap();
        assert!(verify(&cfg).unwrap_err().contains("supersession reference"));
    }

    #[test]
    fn audit_rejects_corrupt_sync_checkpoints_and_retired_overlap() {
        let (_root,cfg)=fixture();
        import(&cfg,"codex-items:fixture",&[msg("a","first")],"now").unwrap();
        let c=archive::open(&cfg,true).unwrap().unwrap();
        c.execute_batch("CREATE TABLE transcript_backfill_progress(conversation TEXT PRIMARY KEY,revision TEXT NOT NULL,cursor TEXT,pages INTEGER NOT NULL,blocked_active INTEGER NOT NULL,updated_at TEXT NOT NULL);
          CREATE TABLE transcript_follow_progress(conversation TEXT PRIMARY KEY,revision TEXT NOT NULL,snapshot TEXT NOT NULL);
          CREATE TABLE transcript_follow_retired(conversation TEXT PRIMARY KEY);").unwrap();
        c.execute("INSERT INTO transcript_backfill_progress VALUES('codex-items:fixture',?1,NULL,1,0,'now')",["a".repeat(64)]).unwrap();
        let snapshot=json!({"head":"t1","cursor":null,"scan_head":null,"visited":[],"blocked_active":false,"anchor_missing":false}).to_string();
        c.execute("INSERT INTO transcript_follow_progress VALUES('codex-items:fixture',?1,?2)",rusqlite::params!["a".repeat(64),snapshot]).unwrap();
        let report=verify(&cfg).unwrap();
        assert_eq!(report["verified_backfill_checkpoints"],1);
        assert_eq!(report["verified_follow_checkpoints"],1);
        c.execute("UPDATE transcript_backfill_progress SET pages=0",[]).unwrap();
        assert!(verify(&cfg).unwrap_err().contains("backfill checkpoint"));
        c.execute("UPDATE transcript_backfill_progress SET pages=1",[]).unwrap();
        c.execute("UPDATE transcript_follow_progress SET snapshot='{}'",[]).unwrap();
        assert!(verify(&cfg).unwrap_err().contains("follow checkpoint"));
        c.execute("UPDATE transcript_follow_progress SET snapshot=?1",[&snapshot]).unwrap();
        c.execute("INSERT INTO transcript_follow_retired VALUES('codex-items:fixture')",[]).unwrap();
        assert!(verify(&cfg).unwrap_err().contains("retired follow checkpoint"));
    }
}

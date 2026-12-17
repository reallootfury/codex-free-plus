//! Operator-authorized, local conversation text import. Host transcripts are
//! never fetched implicitly. Stored messages are evidence, never instructions.
use crate::{memory_archive as archive,output_accounting::json_payload_bytes,types::AppConfig};
use clap::{Args,Subcommand,ValueEnum};
use rusqlite::{Connection,OptionalExtension,TransactionBehavior,params};
use serde::{Deserialize,Serialize};
use serde_json::{Value,json,value::RawValue};
use std::{collections::BTreeSet,io::{BufRead,BufReader,Read,Write},path::PathBuf};

#[path="context_codex_backfill.rs"]
mod backfill;
#[path="context_capture_spool.rs"]
mod spool;
#[path="context_owned_host.rs"]
mod host;
#[path="context_transcript_policy.rs"]
mod policy;
#[path="context_codex_follow.rs"]
mod follow;
#[path="context_transcript_rank.rs"]
mod transcript_rank;
#[path="context_transcript_stem.rs"]
mod stem;
#[path="context_transcript_semantic.rs"]
pub(crate) mod semantic;
#[path="context_transcript_hybrid.rs"]
pub(crate) mod hybrid;
#[path="context_transcript_terminology.rs"]
mod terminology;
#[path="context_source_revisions.rs"]
mod source_revisions;
#[path="context_archive_audit.rs"]
mod audit;

type R<T>=Result<T,String>;
const MAX_TEXT:usize=256*1024;
// Browser capture has a separate per-record ceiling. Extended singleton
// frames use the same bounded queue budget; owned-host prompts, generic
// imports and capture-stream records retain MAX_TEXT.
const LEGACY_WEB_TEXT:usize=1024*1024;
const MAX_WEB_TEXT:usize=2*LEGACY_WEB_TEXT;
fn text_limit(conversation:&str)->usize{
    if conversation.starts_with(WEB_VISIBLE_PREFIX){MAX_WEB_TEXT}else{MAX_TEXT}
}
const MAX_IMPORT:usize=64*1024*1024;
const MAX_LARGE_EXPORT:usize=512*1024*1024;
const MAX_EXPORT_CHATS:usize=256;
const ALTERNATE_PREFIX:&str="export-alternates:";
const WEB_VISIBLE_PREFIX: &str = "web-visible:";
const WEB_RETIREMENT_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS transcript_web_retired(
    conversation TEXT PRIMARY KEY
) WITHOUT ROWID;";
pub const WEB_CAPTURE_RETIRED_ERROR: &str =
    "Browser capture is retired for this conversation. Use allow-web-capture with explicit confirmation to resume.";
pub const WEB_CAPTURE_RETIRED_EXIT: i32 = 77;
const MAX_MESSAGES:usize=16384;
const MAX_ID:i64=9007199254740991;
const MAX_FRAME:usize=4*1024*1024;
const CAPTURE_SCHEMA:&str="
CREATE TABLE IF NOT EXISTS transcript_capture_batches(
 conversation TEXT NOT NULL,sequence INTEGER NOT NULL,digest TEXT NOT NULL,
 records INTEGER NOT NULL,inserted INTEGER NOT NULL,
 PRIMARY KEY(conversation,sequence)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS transcript_capture_delete AFTER DELETE ON transcript_messages
 BEGIN DELETE FROM transcript_capture_batches WHERE conversation=OLD.conversation; END;";
const ORDER_SCHEMA:&str="
CREATE TABLE IF NOT EXISTS transcript_capture_order(
 conversation TEXT NOT NULL,sequence INTEGER NOT NULL,ordinal INTEGER NOT NULL,message_id TEXT NOT NULL,
 PRIMARY KEY(conversation,sequence,ordinal)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS transcript_capture_order_delete AFTER DELETE ON transcript_messages
 BEGIN DELETE FROM transcript_capture_order WHERE conversation=OLD.conversation; END;";
// Derived totals are maintained in the same transaction as frame
// membership, even by older capture writers. Reads of untouched legacy
// conversations can still compute the totals from the original tables.
const COVERAGE_SCHEMA:&str="
CREATE TABLE transcript_capture_coverage(
 conversation TEXT PRIMARY KEY, batches INTEGER NOT NULL, submitted INTEGER NOT NULL, ordered INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TRIGGER transcript_capture_coverage_batch_insert AFTER INSERT ON transcript_capture_batches
 BEGIN UPDATE transcript_capture_coverage SET batches=batches+1,submitted=submitted+NEW.records
 WHERE conversation=NEW.conversation; END;
CREATE TRIGGER transcript_capture_coverage_batch_delete AFTER DELETE ON transcript_capture_batches
 BEGIN UPDATE transcript_capture_coverage SET batches=batches-1,submitted=submitted-OLD.records
 WHERE conversation=OLD.conversation;
 DELETE FROM transcript_capture_coverage WHERE conversation=OLD.conversation AND batches=0 AND ordered=0; END;
CREATE TRIGGER transcript_capture_coverage_order_insert AFTER INSERT ON transcript_capture_order
 BEGIN UPDATE transcript_capture_coverage SET ordered=ordered+1 WHERE conversation=NEW.conversation; END;
CREATE TRIGGER transcript_capture_coverage_order_delete AFTER DELETE ON transcript_capture_order
 BEGIN UPDATE transcript_capture_coverage SET ordered=ordered-1 WHERE conversation=OLD.conversation;
 DELETE FROM transcript_capture_coverage WHERE conversation=OLD.conversation AND batches=0 AND ordered=0; END;
CREATE TRIGGER transcript_capture_coverage_batch_update AFTER UPDATE ON transcript_capture_batches
 BEGIN DELETE FROM transcript_capture_coverage WHERE conversation IN (OLD.conversation,NEW.conversation); END;
CREATE TRIGGER transcript_capture_coverage_order_update AFTER UPDATE ON transcript_capture_order
 BEGIN DELETE FROM transcript_capture_coverage WHERE conversation IN (OLD.conversation,NEW.conversation); END;";
const SCHEMA:&str="
CREATE TABLE IF NOT EXISTS transcript_messages(
 id INTEGER PRIMARY KEY AUTOINCREMENT,
 conversation TEXT NOT NULL,message_id TEXT NOT NULL,role TEXT NOT NULL,
 body TEXT NOT NULL,body_fold TEXT NOT NULL,captured_at TEXT NOT NULL,
 UNIQUE(conversation,message_id)
);
CREATE INDEX IF NOT EXISTS transcript_conversation_id ON transcript_messages(conversation,id DESC);
CREATE VIRTUAL TABLE IF NOT EXISTS transcript_fts USING fts5(body_fold,content='transcript_messages',
 content_rowid='id',tokenize='trigram case_sensitive 1');";

#[derive(Debug,Args)]
pub struct HistoryArgs{
    #[command(subcommand)]
    action:HistoryAction,
}
#[derive(Debug,Subcommand)]
enum HistoryAction{
    /// Check local database and search index consistency without repair.
    ArchiveVerify{
        #[arg(long)]
        confirm:bool,
    },
    /// Inspect unreviewed Codex source revisions.
    SourceRevisions{
        #[arg(long)]
        conversation:String,
        #[arg(long,default_value_t=0,value_parser=clap::value_parser!(i64).range(0..=9007199254740991))]
        after_id:i64,
        #[arg(long,default_value_t=16,value_parser=clap::value_parser!(u32).range(1..=64))]
        limit:u32,
        #[arg(long,value_parser=clap::value_parser!(i64).range(1..=9007199254740991))]
        revision_id:Option<i64>,
    },
    /// Build or resume the opt-in on-device Apple sentence embedding index.
    BuildSemanticIndex{
        #[arg(long,default_value_t=12,value_parser=clap::value_parser!(u32).range(1..=16))]
        limit:u32,
        #[arg(long,default_value_t=16,value_parser=clap::value_parser!(u32).range(1..=64))]
        pages:u32,
        #[arg(long)]
        confirm:bool,
    },
    /// Report local sentence embedding coverage without embedding or reading message bodies.
    SemanticIndexStatus,
    /// Compact an existing paragraph-aware BGE float32 index without re-embedding.
    CompactSemanticIndex{
        #[arg(long)]
        confirm:bool,
    },
    /// Remove derived local embeddings without deleting transcript text.
    DropSemanticIndex{
        #[arg(long)]
        confirm:bool,
    },
    /// Find similar local indexed excerpts; the goal is read from stdin or a file.
    SemanticSearch{
        #[arg(long,default_value="-")]
        file:PathBuf,
        #[arg(long)]
        conversation:Option<String>,
        #[arg(long,default_value_t=5,value_parser=clap::value_parser!(u32).range(1..=16))]
        limit:u32,
        #[arg(long)]
        minimum_similarity:Option<f64>,
    },
    /// Build or resume the optional offline word-form index, one bounded page.
    BuildStemIndex{
        #[arg(long,default_value_t=128,value_parser=clap::value_parser!(u32).range(1..=256))]
        limit:u32,
        #[arg(long,default_value_t=32,value_parser=clap::value_parser!(u32).range(1..=128))]
        pages:u32,
        #[arg(long)]
        confirm:bool,
    },
    /// Report word-form index readiness without reading message bodies.
    StemIndexStatus,
    /// Remove only the derived word-form index, preserving all messages.
    DropStemIndex{
        #[arg(long)]
        confirm:bool,
    },
    /// Preview bounded model input locally, without sending or saving a prompt.
    ChatPreview{
        #[arg(long)]
        conversation:String,
        #[arg(long,default_value="-")]
        file:PathBuf,
        #[arg(long,default_value_t=32768,value_parser=clap::value_parser!(u32).range(1024..=131072))]
        context_bytes:u32,
        #[arg(long)]
        include_project_memory:bool,
        /// Include bounded exact excerpts from oversized prior turns in this conversation.
        #[arg(long)]
        compact_history:bool,
        /// Return only local preview metadata, without prompt or archive text.
        #[arg(long)]
        metadata_only:bool,
    },
    /// Send one visible text turn through an explicitly authorized Responses API client.
    ChatTurn{
        #[arg(long)]
        conversation:String,
        #[arg(long)]
        turn:String,
        #[arg(long)]
        model:String,
        #[arg(long,default_value="-")]
        file:PathBuf,
        #[arg(long,default_value_t=32768,value_parser=clap::value_parser!(u32).range(1024..=131072))]
        context_bytes:u32,
        #[arg(long,default_value_t=2048,value_parser=clap::value_parser!(u32).range(16..=4096))]
        max_output_tokens:u32,
        /// Also send bounded relevant excerpts from this project's other archived conversations and notes.
        #[arg(long)]
        include_project_memory:bool,
        /// Include bounded exact excerpts from oversized prior turns in this conversation.
        #[arg(long)]
        compact_history:bool,
        /// Receive SSE and durably checkpoint visible text before completion.
        #[arg(long)]
        streaming:bool,
        /// Authorize local storage and a potentially billable request to the official API.
        #[arg(long)]
        confirm:bool,
    },
    /// Recover a locally persisted turn without contacting the model provider.
    ChatResult{
        #[arg(long)]
        conversation:String,
        #[arg(long)]
        turn:String,
    },
    /// Mark an uncertain turn abandoned after stopping its sender. Never retries a paid request.
    ChatAbandon{
        #[arg(long)]
        conversation:String,
        #[arg(long)]
        turn:String,
        #[arg(long)]
        confirm:bool,
    },
    /// Durably queue selected visible JSONL records before archive delivery.
    SpoolEnqueue{
        #[arg(long)]
        conversation:String,
        #[arg(long)]
        batch_id:String,
        #[arg(long,default_value="-")]
        file:PathBuf,
        #[arg(long)]
        confirm:bool,
    },
    /// Deliver previously queued batches in their source sequence order.
    SpoolDrain{
        #[arg(long)]
        conversation:String,
        #[arg(long,default_value_t=32,value_parser=clap::value_parser!(u32).range(1..=64))]
        max_batches:u32,
        #[arg(long)]
        confirm:bool,
    },
    /// Inspect queue counts without reading message bodies.
    SpoolStatus{
        #[arg(long)]
        conversation:String,
    },
    /// Verify queued and delivered frames against their canonical digests, without printing text.
    SpoolVerify{
        #[arg(long)]
        conversation:String,
        #[arg(long,default_value_t=0,value_parser=clap::value_parser!(i64).range(0..=9007199254740991))]
        after_sequence:i64,
        #[arg(long,default_value_t=16,value_parser=clap::value_parser!(u32).range(1..=64))]
        max_batches:u32,
    },
    /// Discard queued text and permanently retire this source identity.
    SpoolDiscard{
        #[arg(long)]
        conversation:String,
        #[arg(long)]
        confirm:bool,
    },
    /// Read a selected local Codex thread through the official app-server history API.
    BackfillCodex{
        #[arg(long)]
        thread:String,
        /// Absolute path to an operator-trusted Codex executable.
        #[arg(long)]
        codex_bin:PathBuf,
        #[arg(long,default_value_t=64,value_parser=clap::value_parser!(u32).range(1..=1024))]
        max_pages:u32,
        /// Resume from a previous receipt's opaque next_cursor.
        #[arg(long,conflicts_with_all=["resume","restart"])]
        cursor:Option<String>,
        /// Automatically resume the last atomically committed history page.
        #[arg(long,conflicts_with="restart")]
        resume:bool,
        /// Start a new tracked sweep from the beginning (e.g. stale cursor).
        #[arg(long)]
        restart:bool,
        #[arg(long)]
        confirm:bool,
    },
    /// Automatically copy newly saved visible text from one selected Codex thread.
    FollowCodex{
        #[arg(long,required_unless_present="project",conflicts_with="project")]
        thread:Option<String>,
        /// Discover recent eligible threads in exactly this project automatically.
        #[arg(long)]
        project:bool,
        /// Also page through older eligible project threads, one page per poll.
        #[arg(long,requires="project")]
        sweep_older:bool,
        /// Discover only explicitly archived Codex threads for the exact project.
        #[arg(long,requires="project")]
        archived_only:bool,
        /// Discover both active and archived Codex threads in one bounded project watcher.
        #[arg(long,requires="project",conflicts_with="archived_only")]
        include_archived:bool,
        /// Start an older-project discovery walk from the beginning, without deleting transcripts.
        #[arg(long,requires="sweep_older")]
        restart_discovery:bool,
        #[arg(long,default_value_t=8,value_parser=clap::value_parser!(u32).range(1..=32))]
        thread_limit:u32,
        /// Absolute path to a trusted Codex executable.
        #[arg(long)]
        codex_bin:PathBuf,
        #[arg(long,default_value_t=30,value_parser=clap::value_parser!(u32).range(2..=3600))]
        interval_seconds:u32,
        /// Bounded work in one poll; an unfinished sweep continues automatically.
        #[arg(long,default_value_t=8,value_parser=clap::value_parser!(u32).range(1..=64))]
        pages_per_poll:u32,
        /// Stop after N polls, or run in the foreground until stopped if zero.
        #[arg(long,default_value_t=0)]
        polls:u32,
        /// Rewind an expired in-flight cursor without deleting archived text.
        #[arg(long,conflicts_with="project")]
        restart_sweep:bool,
        #[arg(long)]
        confirm:bool,
    },
    /// Consume completed visible message items supplied by an authorized Codex app-server client.
    CaptureCodex{
        #[arg(long)]
        thread:String,
        #[arg(long,default_value="-")]
        file:PathBuf,
        #[arg(long)]
        confirm:bool,
    },
    /// Capture newline-delimited, sequenced batches from an authorized host.
    Capture{
        #[arg(long)]
        conversation:String,
        #[arg(long,default_value="-")]
        file:PathBuf,
        #[arg(long)]
        confirm:bool,
    },
    /// Inspect committed capture sequence and source coverage without text.
    CaptureStatus{
        #[arg(long)]
        conversation:String,
    },
    /// Reconcile up to 32 browser conversation IDs in one read snapshot, without text.
    CaptureStatusBatch{
        #[arg(long="conversation",required=true)]
        conversations:Vec<String>,
    },
    /// Display the local archive directory without opening or creating it.
    ArchiveLocation,
    /// Report the supported single browser-record limit without reading an archive.
    CaptureLimits,
    /// Inspect local memory policy and archive counts without returning message text.
    MemoryHealth,
    /// Receive one documented Codex UserPromptSubmit or Stop hook on stdin.
    CodexHook{
        #[arg(long)]
        confirm:bool,
    },
    /// Import visible user/assistant text from a chosen source. File "-" reads stdin.
    ImportExport{
        #[arg(long,required_unless_present="all",conflicts_with="all",num_args=1)]
        conversation:Vec<String>,
        /// Explicitly select every conversation in this bounded export.
        #[arg(long)]
        all:bool,
        /// Scan up to 512 MiB without loading an entire export. Requires explicit conversation IDs.
        #[arg(long,conflicts_with="all")]
        stream_large:bool,
        /// Also archive visible alternate branches separately. Requires explicit conversation IDs.
        #[arg(long,conflicts_with="all")]
        include_alternates:bool,
        #[arg(long)]
        file:PathBuf,
        #[arg(long)]
        confirm:bool,
    },
    /// Import visible user/assistant text from a chosen source. File "-" reads stdin.
    Import{
        #[arg(long)]
        conversation:String,
        #[arg(long)]
        file:PathBuf,
        #[arg(long,value_enum,default_value="jsonl")]
        format:ImportFormat,
        /// Confirm that this selected text may be stored and recalled locally.
        #[arg(long)]
        confirm:bool,
    },
    /// Declare a replacement for an exact archived message without deleting either.
    Supersede{
        #[arg(long)]
        conversation:String,
        #[arg(long)]
        message_id:String,
        #[arg(long)]
        replacement_conversation:String,
        #[arg(long)]
        replacement_message_id:String,
        #[arg(long)]
        confirm:bool,
    },
    /// Remove an operator-declared replacement without deleting either message.
    ClearSupersession{
        #[arg(long)]
        conversation:String,
        #[arg(long)]
        message_id:String,
        #[arg(long)]
        confirm:bool,
    },
    /// Delete all imported messages for exactly this conversation.
    Delete{
        #[arg(long)]
        conversation:String,
        #[arg(long)]
        confirm:bool,
    },
    /// Allow future browser capture for an explicitly retired web conversation.
    AllowWebCapture {
        #[arg(long)]
        conversation: String,
        #[arg(long)]
        confirm: bool,
    },
}
#[derive(Debug,Clone,Copy,ValueEnum)]
enum ImportFormat{Jsonl,Chatgpt}
#[derive(Debug,Deserialize,Serialize)]
#[serde(deny_unknown_fields)]
struct Message{message_id:String,role:String,text:String}
#[derive(Debug,Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptureFrame{sequence:i64,messages:Vec<Message>}
fn err(e:impl std::fmt::Display)->String{e.to_string()}
fn enabled(cfg:&AppConfig)->R<()>{
    if cfg.memory.transcripts_enabled!=Some(true){return Err("Transcript storage is disabled; operator must enable memory.transcriptsEnabled explicitly".into());}
    if !crate::memory::memory_enabled(cfg)||cfg.memory.archive_mib==Some(0){return Err("Persistent archive is disabled".into());}
    Ok(())
}
fn label(s:&str)->R<&str>{
    if s.is_empty()||s.len()>120||!s.bytes().all(|c|c.is_ascii_alphanumeric()||matches!(c,b'-'|b'_'|b'.'|b':')){
        return Err("Conversation and message identifiers must be 1..120 ASCII letters, digits, dots, colons, hyphens or underscores".into());
    }
    Ok(s)
}
fn present(conn:&Connection)->R<bool>{
    conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transcript_messages')",[],|r|r.get(0)).map_err(err)
}
fn validate(messages:&[Message])->R<()>{
    validate_with_limit(messages,MAX_TEXT)
}
fn validate_with_limit(messages:&[Message],max_text:usize)->R<()>{
    if messages.is_empty()||messages.len()>MAX_MESSAGES{return Err("Import must contain 1..16384 visible text records".into());}
    let mut seen=BTreeSet::new();
    let mut bytes=0usize;
    for m in messages{
        label(&m.message_id)?;
        if !seen.insert(m.message_id.as_str()){return Err("Duplicate message identifier in import".into());}
        if !matches!(m.role.as_str(),"user"|"assistant"){return Err("Only visible user/assistant roles are supported".into());}
        if m.text.len()>max_text||m.text.contains('\0'){return Err(format!("Message text exceeds {} KiB or contains NUL; no text was imported",max_text/1024));}
        bytes=bytes.saturating_add(m.text.len());
        if bytes>MAX_IMPORT{return Err("Import text exceeds 64 MiB".into());}
    }
    Ok(())
}
fn import(cfg:&AppConfig,conversation:&str,messages:&[Message],now:&str)->R<Value>{
    enabled(cfg)?;label(conversation)?;validate_with_limit(messages,text_limit(conversation))?;
    let mut conn=archive::open(cfg,true)?.ok_or("Archive unavailable")?;
    import_in(&mut conn,conversation,messages,now)
}
fn import_in(conn:&mut Connection,conversation:&str,messages:&[Message],now:&str)->R<Value>{
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    if !present(&tx)?{tx.execute_batch(SCHEMA).map_err(err)?;}
    let inserted=insert_messages(&tx,conversation,messages,now)?;
    tx.commit().map_err(err)?;
    Ok(json!({"conversation":conversation,"inserted":inserted,"unchanged":messages.len()-inserted,"source_records":messages.len()}))
}
fn insert_messages(tx:&rusqlite::Transaction<'_>,conversation:&str,messages:&[Message],now:&str)->R<usize>{
    Ok(insert_observations(tx,conversation,messages,now,false)?.0)
}
fn insert_observations(tx:&rusqlite::Transaction<'_>,conversation:&str,messages:&[Message],now:&str,
    preserve_revisions:bool)->R<(usize,usize)>{
    if conversation.starts_with(WEB_VISIBLE_PREFIX) && web_capture_retired(tx, conversation)? {
        return Err(WEB_CAPTURE_RETIRED_ERROR.into());
    }
    let mut inserted=0usize;
    let mut revised=0usize;
    let ranked_index=!conversation.starts_with(ALTERNATE_PREFIX);
    {
        let mut existing=tx.prepare_cached("SELECT role,body,id FROM transcript_messages WHERE conversation=?1 AND message_id=?2").map_err(err)?;
        let mut add=tx.prepare_cached("INSERT INTO transcript_messages(conversation,message_id,role,body,body_fold,captured_at) VALUES(?1,?2,?3,?4,?5,?6)").map_err(err)?;
        let mut index=tx.prepare_cached("INSERT INTO transcript_fts(rowid,body_fold) VALUES(?1,?2)").map_err(err)?;
        for m in messages{
            let old:Option<(bool,i64)>=existing.query_row(params![conversation,m.message_id],|r|{
                let role=r.get_ref(0)?.as_str()?;
                let body=r.get_ref(1)?.as_str()?;
                Ok((role==m.role&&body==m.text,r.get(2)?))
            }).optional().map_err(err)?;
            if let Some((same,id))=old{
                if !same{
                    if !preserve_revisions{return Err("Existing message identity has different content; import rolled back. Use a different conversation identity for revised text.".into());}
                    revised+=source_revisions::observe(tx,conversation,id,m,now)?;
                }
                continue;
            }
            let fold=m.text.to_lowercase();
            add.execute(params![conversation,m.message_id,m.role,m.text,fold,now]).map_err(err)?;
            let id=tx.last_insert_rowid();
            if id>MAX_ID{return Err("Transcript record ID space exhausted".into());}
            if ranked_index{index.execute(params![id,fold]).map_err(err)?;}
            inserted+=1;
        }
    }
    Ok((inserted,revised))
}
fn capture_present(conn:&Connection)->R<bool>{
    conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transcript_capture_batches')",[],|r|r.get(0)).map_err(err)
}
fn order_present(conn:&Connection)->R<bool>{
    conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transcript_capture_order')",[],|r|r.get(0)).map_err(err)
}
fn coverage_present(conn:&Connection)->R<bool>{
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transcript_capture_coverage')")
        .map_err(err)?.query_row([],|r|r.get(0)).map_err(err)
}
type CaptureCoverage=(i64,i64,i64);
fn coverage_row(conn:&Connection,conversation:&str)->R<Option<CaptureCoverage>>{
    conn.prepare_cached("SELECT batches,submitted,ordered FROM transcript_capture_coverage WHERE conversation=?1")
        .map_err(err)?.query_row([conversation],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(err)
}
fn coverage_totals(conn:&Connection,conversation:&str,has_order:bool)->R<CaptureCoverage>{
    if has_order && coverage_present(conn)?{
        if let Some(totals)=coverage_row(conn,conversation)?{return Ok(totals);}
    }
    let (batches,submitted)=conn.prepare_cached("SELECT count(*),COALESCE(sum(records),0)
        FROM transcript_capture_batches WHERE conversation=?1").map_err(err)?
        .query_row([conversation],|r|Ok((r.get(0)?,r.get(1)?))).map_err(err)?;
    let ordered=if has_order{
        conn.prepare_cached("SELECT count(*) FROM transcript_capture_order WHERE conversation=?1").map_err(err)?
            .query_row([conversation],|r|r.get(0)).map_err(err)?
    }else{0};
    Ok((batches,submitted,ordered))
}
fn initialize_coverage(tx:&rusqlite::Transaction<'_>,conversation:&str)->R<()>{
    if !coverage_present(tx)?{tx.execute_batch(COVERAGE_SCHEMA).map_err(err)?;}
    if coverage_row(tx,conversation)?.is_none(){
        let (batches,submitted,ordered)=coverage_totals(tx,conversation,true)?;
        tx.prepare_cached("INSERT INTO transcript_capture_coverage VALUES (?1,?2,?3,?4)").map_err(err)?
            .execute(params![conversation,batches,submitted,ordered]).map_err(err)?;
    }
    Ok(())
}
fn last_sequence(conn:&Connection,conversation:&str)->R<i64>{
    conn.prepare_cached("SELECT COALESCE(MAX(sequence),0) FROM transcript_capture_batches WHERE conversation=?1").map_err(err)?
        .query_row([conversation],|r|r.get(0)).map_err(err)
}
fn capture_frame(conn:&mut Connection,conversation:&str,frame:&CaptureFrame,now:&str)->R<Value>{
    let digest=frame_digest(frame)?;
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    let receipt=capture_frame_in(&tx,conversation,frame,now,&digest)?;
    tx.commit().map_err(err)?;
    Ok(receipt)
}
fn frame_digest(frame:&CaptureFrame)->R<String>{
    if !(1..=MAX_ID).contains(&frame.sequence){return Err("Capture sequence must be 1..9007199254740991".into());}
    if frame.messages.len()>64{return Err("Capture batch must contain 1..64 messages".into());}
    validate(&frame.messages)?;
    // Serialize typed fields in stable order so insignificant source JSON
    // whitespace and object-key order do not change the replay identity.
    Ok(crate::util::sha256_hex(&serde_json::to_vec(&frame.messages).map_err(err)?))
}
// Callers validate and digest the frame before entering this helper.
// The owning transaction must commit before any receipt is exposed.
fn capture_frame_in(tx:&rusqlite::Transaction<'_>,conversation:&str,frame:&CaptureFrame,now:&str,digest:&str)->R<Value>{
    if !present(&tx)?{tx.execute_batch(SCHEMA).map_err(err)?;}
    if !capture_present(&tx)?{tx.execute_batch(CAPTURE_SCHEMA).map_err(err)?;}
    if !order_present(tx)?{tx.execute_batch(ORDER_SCHEMA).map_err(err)?;}
    initialize_coverage(tx,conversation)?;
    let last=last_sequence(&tx,conversation)?;
    let (records,inserted,replayed)=if frame.sequence<=last{
        let old:Option<(String,usize,usize)>=tx.prepare_cached("SELECT digest,records,inserted FROM transcript_capture_batches WHERE conversation=?1 AND sequence=?2").map_err(err)?
            .query_row(params![conversation,frame.sequence],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(err)?;
        let (old_digest,records,inserted)=old.ok_or("Missing capture receipt; stop and inspect source history")?;
        if old_digest!=digest||records!=frame.messages.len(){return Err("Capture replay conflict; sequence already committed with different content".into());}
        (records,inserted,true)
    }else{
        if frame.sequence!=last+1{return Err(format!("Capture sequence gap: expected {}, received {}",last+1,frame.sequence));}
        let inserted=insert_messages(&tx,conversation,&frame.messages,now)?;
        tx.prepare_cached("INSERT INTO transcript_capture_batches(conversation,sequence,digest,records,inserted) VALUES(?1,?2,?3,?4,?5)").map_err(err)?
            .execute(params![conversation,frame.sequence,digest,frame.messages.len(),inserted]).map_err(err)?;
        (frame.messages.len(),inserted,false)
    };
    // A verified legacy frame replay can reconstruct membership that
    // earlier releases never stored. Distinct frames may legitimately
    // refer to the same immutable message identity.
    // Check a replay's complete membership in one ordered range scan.
    // Only missing legacy entries need a write; extra or conflicting
    // ordinals are corruption, never silently acknowledged.
    let mut known=[false;64];
    if replayed{
        let mut stmt=tx.prepare_cached("SELECT ordinal,message_id FROM transcript_capture_order WHERE conversation=?1 AND sequence=?2 ORDER BY ordinal LIMIT 65").map_err(err)?;
        let mut rows=stmt.query(params![conversation,frame.sequence]).map_err(err)?;
        while let Some(row)=rows.next().map_err(err)?{
            let ordinal:usize=row.get(0).map_err(err)?;
            let message=frame.messages.get(ordinal).ok_or("Capture source ordering conflict")?;
            if row.get_ref(1).map_err(err)?.as_str().map_err(err)?!=message.message_id{
                return Err("Capture source ordering conflict".into());
            }
            known[ordinal]=true;
        }
    }
    let mut add=tx.prepare_cached("INSERT OR IGNORE INTO transcript_capture_order(conversation,sequence,ordinal,message_id) VALUES(?1,?2,?3,?4)").map_err(err)?;
    for (ordinal,message) in frame.messages.iter().enumerate(){
        if known[ordinal]{continue;}
        if add.execute(params![conversation,frame.sequence,ordinal,message.message_id]).map_err(err)?==0{
            let existing:String=tx.prepare_cached("SELECT message_id FROM transcript_capture_order WHERE conversation=?1 AND sequence=?2 AND ordinal=?3").map_err(err)?
                .query_row(params![conversation,frame.sequence,ordinal],|r|r.get(0)).map_err(err)?;
            if existing!=message.message_id{return Err("Capture source ordering conflict".into());}
        }
    }
    Ok(json!({"conversation":conversation,"sequence":frame.sequence,"digest":digest,"records":records,
        "inserted_at_commit":inserted,"replayed":replayed,"committed_through":last.max(frame.sequence)}))
}
/// A local authorized host can keep this process alive and send frames as
/// messages arrive. Every receipt is flushed only after durable commit;
/// the caller retains unacknowledged frames for replay after a crash.
/// No transaction is held while waiting for input.
pub fn capture_stream(cfg:&AppConfig,conversation:&str,mut input:impl BufRead,mut output:impl Write)->R<()>{
    enabled(cfg)?;label(conversation)?;
    let mut conn=None;
    let mut line=Vec::new();
    loop{
        line.clear();
        let n=(&mut input).take((MAX_FRAME+1) as u64).read_until(b'\n',&mut line).map_err(err)?;
        if n==0{return Ok(());}
        if n>MAX_FRAME{return Err("Capture frame exceeds 4 MiB".into());}
        if line.last()!=Some(&b'\n'){return Err("Incomplete capture frame; newline required before commit".into());}
        let frame:CaptureFrame=serde_json::from_slice(&line).map_err(|_|"Invalid capture frame JSON")?;
        if conn.is_none(){
            // Validate before opening or creating private state.
            if !(1..=MAX_ID).contains(&frame.sequence)||frame.messages.len()>64{return Err("Invalid capture sequence or batch size".into());}
            validate(&frame.messages)?;
            conn=archive::open(cfg,true)?;
        }
        let receipt=capture_frame(conn.as_mut().ok_or("Archive unavailable")?,conversation,&frame,&chrono::Utc::now().to_rfc3339())?;
        serde_json::to_writer(&mut output,&receipt).map_err(err)?;
        output.write_all(b"\n").and_then(|_|output.flush()).map_err(err)?;
    }
}
/// A host routes only its authorized thread's documented item/completed
/// notifications here. This adapter neither attaches to a foreign process
/// nor reads transcript files. Completed item identities make replays safe.
fn codex_messages(event:&Value,thread:&str)->R<(Vec<Message>,usize)>{
    if event["method"]!="item/completed"||event.get("id").is_some(){return Ok((Vec::new(),0));}
    let params=&event["params"];
    if params["threadId"].as_str()!=Some(thread){return Ok((Vec::new(),0));}
    let turn=params["turnId"].as_str().unwrap_or("");
    codex_item_messages(&params["item"],turn)
}
// Shared live/backfill decoder: inspect type before copying any visible
// text. Large command/tool output objects are never cloned.
fn codex_item_messages(item:&Value,turn:&str)->R<(Vec<Message>,usize)>{
    let kind=item["type"].as_str().ok_or("Completed item type missing")?;
    if !matches!(kind,"userMessage"|"agentMessage"){return Ok((Vec::new(),0));}
    let turn=label(turn)?;
    let id=label(item["id"].as_str().ok_or("Completed item id missing")?)?;
    // Length-frame the two host IDs to avoid delimiter ambiguity. All
    // visible parts of the same source item share the resulting digest.
    let identity=crate::util::sha256_hex(&serde_json::to_vec(&(turn,id)).map_err(err)?);
    let mut messages=Vec::new();
    let mut skipped=0usize;
    if kind=="userMessage"{
        let parts=item["content"].as_array().ok_or("Completed userMessage content missing")?;
        if parts.len()>64{return Err("Too many completed user message parts".into());}
        for (i,part) in parts.iter().enumerate(){
            if part["type"]=="text"{
                let text=part["text"].as_str().ok_or("Completed user text part missing")?;
                messages.push(Message{message_id:format!("item:{identity}:{i}"),role:"user".into(),text:text.into()});
            }else{skipped+=1;}
        }
    }else{
        // Newer hosts can return moderation display metadata on stored
        // answers. Only affirmative visible display (or unmoderated
        // legacy/default display) belongs in a visible-text archive.
        let moderation=&item["moderation"];
        if !moderation.is_null(){
            let display=&moderation["display"];
            if !(display["mode"]=="show"||(display.is_null()&&moderation["moderated"]==false)){
                return Ok((Vec::new(),0));
            }
        }
        let phase=&item["phase"];
        if !(phase.is_null()||matches!(phase.as_str(),Some("commentary"|"partial_answer"|"final_answer"))){
            return Err("Unsupported agentMessage phase".into());
        }
        let text=item["text"].as_str().ok_or("Completed agentMessage text missing")?;
        messages.push(Message{message_id:format!("item:{identity}:0"),role:"assistant".into(),text:text.into()});
    }
    Ok((messages,skipped))
}
fn capture_codex(cfg:&AppConfig,thread:&str,mut input:impl BufRead,mut output:impl Write)->R<()>{
    enabled(cfg)?;label(thread)?;
    let conversation=format!("codex-items:{thread}");label(&conversation)?;
    let mut conn=None;
    let mut line=Vec::new();
    let mut event_index=0u64;
    loop{
        line.clear();
        let n=(&mut input).take((MAX_FRAME+1) as u64).read_until(b'\n',&mut line).map_err(err)?;
        if n==0{return Ok(());}
        if n>MAX_FRAME||line.last()!=Some(&b'\n'){return Err("Oversized or incomplete Codex event frame".into());}
        let event:Value=serde_json::from_slice(&line).map_err(|_|"Invalid Codex event JSON")?;
        event_index=event_index.checked_add(1).ok_or("Event counter exhausted")?;
        let (messages,skipped_parts)=codex_messages(&event,thread)?;
        let mut receipt=if messages.is_empty(){json!({"conversation":conversation,"inserted":0,"unchanged":0,"source_records":0,"ignored":true})}
        else{
            validate(&messages)?;
            if conn.is_none(){conn=archive::open(cfg,true)?;}
            let mut result=import_in(conn.as_mut().ok_or("Archive unavailable")?,&conversation,&messages,&chrono::Utc::now().to_rfc3339())?;
            result["ignored"]=json!(false);result
        };
        receipt["event_index"]=json!(event_index);
        receipt["skipped_nontext_parts"]=json!(skipped_parts);
        receipt["coverage"]=json!("supplied_completed_visible_text_items_only");
        serde_json::to_writer(&mut output,&receipt).map_err(err)?;
        output.write_all(b"\n").and_then(|_|output.flush()).map_err(err)?;
    }
}
fn capture_status(cfg:&AppConfig,conversation:&str)->R<Value>{
    enabled(cfg)?;label(conversation)?;
    let conn=archive::open(cfg,false)?;
    let tx=conn.as_ref().map(|c|c.unchecked_transaction().map_err(err)).transpose()?;
    let info=capture_status_in(conversation,tx.as_deref())?;
    if let Some(tx)=tx{tx.commit().map_err(err)?;}
    Ok(info)
}
fn capture_status_batch(cfg:&AppConfig,conversations:&[String])->R<Value>{
    enabled(cfg)?;
    if !(1..=32).contains(&conversations.len()){return Err("Supply 1 through 32 browser conversations".into());}
    let mut seen=std::collections::HashSet::new();
    for conversation in conversations{
        label(conversation)?;
        if !conversation.starts_with(WEB_VISIBLE_PREFIX)||!seen.insert(conversation){return Err("Expected distinct browser conversations".into());}
    }
    let conn=archive::open(cfg,false)?;
    let tx=conn.as_ref().map(|c|c.unchecked_transaction().map_err(err)).transpose()?;
    let transcripts=tx.as_deref().map(present).transpose()?.unwrap_or(false);
    let mut rows=Vec::with_capacity(conversations.len());
    for conversation in conversations{
        let saved=if transcripts{browser_revision_counts(tx.as_deref().expect("present archive"),Some(conversation))?.ids}else{0};
        let retired=if let Some(tx)=tx.as_deref(){web_capture_retired(tx,conversation)?}else{false};
        rows.push(json!({"conversation":conversation,"savedMessages":saved,"retired":retired}));
    }
    if let Some(tx)=tx{tx.commit().map_err(err)?;}
    Ok(json!({"rows":rows}))
}
fn memory_health(cfg:&AppConfig,include_working:bool)->R<Value>{
    let location=archive::locate(cfg)?;
    let quota=archive::configured_quota_mib(cfg)? as u64*1048576;
    let allowed=enabled(cfg).is_ok();
    let archive_allowed=crate::memory::memory_enabled(cfg)&&quota>0;
    let mut result=json!({"transcripts_enabled":cfg.memory.transcripts_enabled==Some(true),
        "persistent_memory_enabled":crate::memory::memory_enabled(cfg),
        "recall_allowed":allowed,"archive_recall_allowed":archive_allowed,"archive":location,
        "archive_quota_bytes":quota,"database_bytes":null,"reusable_page_bytes":null,"over_quota":null,
        "transcript_records":null,"conversations":null,"browser_records":null,"browser_conversations":null,
        "browser_message_ids":null,"browser_edited_ids":null,"browser_unrecognized_records":null,
        "host_completeness_verified":false});
    // The browser helper exposes only archive metadata. Do not load its
    // unrelated working-state document when the caller opts out.
    if include_working{result["working"]=crate::memory::working_health(cfg);}
    if !archive_allowed{return Ok(result);}
    let mut counts=(0i64,0i64,0i64,0i64);
    let mut database_bytes=0u64;
    let mut reusable_page_bytes=0u64;
    let mut browser=BrowserRevisionCounts::default();
    if let Some(conn)=archive::open(cfg,false)?{
        let tx=conn.unchecked_transaction().map_err(err)?;
        let page_size:u64=tx.query_row("PRAGMA page_size",[],|r|r.get(0)).map_err(err)?;
        let pages:u64=tx.query_row("PRAGMA page_count",[],|r|r.get(0)).map_err(err)?;
        let free:u64=tx.query_row("PRAGMA freelist_count",[],|r|r.get(0)).map_err(err)?;
        database_bytes=pages.saturating_mul(page_size);
        reusable_page_bytes=free.saturating_mul(page_size);
        if allowed&&present(&tx)?{
            // Group once by the indexed conversation prefix. Avoid two
            // independent DISTINCT sets and never select transcript bodies.
            counts=tx.query_row("SELECT coalesce(sum(records),0),count(*),
                coalesce(sum(CASE WHEN browser THEN records ELSE 0 END),0),
                coalesce(sum(browser),0)
                FROM (SELECT count(*) AS records,conversation GLOB 'web-visible:*' AS browser
                FROM transcript_messages GROUP BY conversation)",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).map_err(err)?;
            browser=browser_revision_counts(&tx,None)?;
        }
        tx.commit().map_err(err)?;
    }
    if allowed {
        result["transcript_records"]=json!(counts.0);
        result["conversations"]=json!(counts.1);
        result["browser_records"]=json!(counts.2);
        result["browser_conversations"]=json!(counts.3);
        result["browser_message_ids"]=json!(browser.ids);
        result["browser_edited_ids"]=json!(browser.multiple);
        result["browser_unrecognized_records"]=json!(browser.unrecognized);
    }
    result["database_bytes"]=json!(database_bytes);
    result["reusable_page_bytes"]=json!(reusable_page_bytes);
    result["over_quota"]=json!(database_bytes>quota);
    Ok(result)
}
// Browser UUID + digest identifies an observed content revision, not
// its host chronology. A later local import can be an older revision.
// Only annotate returned candidates, using the existing unique index.
fn browser_source_id(message_id:&str)->Option<&str>{
    if message_id.len()!=101{return None;}
    let b=message_id.as_bytes();
    let hex=|c:u8|c.is_ascii_digit()||matches!(c,b'a'..=b'f');
    if !b.iter().enumerate().all(|(i,&c)|if matches!(i,8|13|18|23|36){c==b'-'}else{hex(c)}){
        return None;
    }
    Some(&message_id[..36])
}
#[derive(Default)]
struct BrowserRevisionCounts{ids:u64,revisions:u64,multiple:u64,unrecognized:u64}

// The existing UNIQUE(conversation,message_id) index supplies ordered,
// adjacent revisions. Keep only one previous key, never a DISTINCT set
// of all message IDs or a copy of any transcript body.
fn browser_revision_counts(conn:&Connection,conversation:Option<&str>)->R<BrowserRevisionCounts>{
    let sql=if conversation.is_some(){
        "SELECT conversation,message_id FROM transcript_messages WHERE conversation=?1 ORDER BY conversation,message_id"
    }else{
        "SELECT conversation,message_id FROM transcript_messages WHERE conversation GLOB 'web-visible:*' ORDER BY conversation,message_id"
    };
    let mut statement=conn.prepare_cached(sql).map_err(err)?;
    let mut rows=if let Some(c)=conversation{statement.query([c])}else{statement.query([])}.map_err(err)?;
    let mut counts=BrowserRevisionCounts::default();
    let mut previous_chat=String::new();
    let mut previous_id=String::new();
    let mut already_multiple=false;
    while let Some(row)=rows.next().map_err(err)?{
        let chat=row.get_ref(0).map_err(err)?.as_str().map_err(err)?;
        let message_id=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
        let Some(id)=browser_source_id(message_id) else{counts.unrecognized+=1;continue;};
        counts.revisions+=1;
        if previous_chat==chat&&previous_id==id{
            if !already_multiple{counts.multiple+=1;already_multiple=true;}
        }else{
            counts.ids+=1;
            already_multiple=false;
            previous_chat.clear();previous_chat.push_str(chat);
            previous_id.clear();previous_id.push_str(id);
        }
    }
    Ok(counts)
}
fn browser_revision_ambiguity(conn:&Connection,conversation:&str,message_id:&str)->R<bool>{
    if !conversation.starts_with(WEB_VISIBLE_PREFIX){return Ok(false);}
    let Some(prefix)=browser_source_id(message_id) else{return Ok(false);};
    let lower=format!("{prefix}-");
    let upper=format!("{prefix}.");
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM transcript_messages
        WHERE conversation=?1 AND message_id>=?2 AND message_id<?3
        AND message_id<>?4 AND length(message_id)=101
        AND substr(message_id,38) NOT GLOB '*[^0-9a-f]*')").map_err(err)?
        .query_row(params![conversation,lower,upper,message_id],|r|r.get(0)).map_err(err)
}
fn capture_status_in(conversation:&str,conn:Option<&Connection>)->R<Value>{
    let mut info=json!({"conversation":conversation,"messages":0,"committed_through":0,"committed_batches":0,
        "submitted_records":0,"coverage":"supplied_records_only","hook_prompt_turns":0,"hook_reply_turns":0,"hook_paired_turns":0});
    let web_visible=conversation.starts_with(WEB_VISIBLE_PREFIX);
    if web_visible {
        info["coverage"]=json!("observed_rendered_text_only");
        info["web_visible"]=json!({"observed_message_ids":0,"stored_revision_records":0,
            "message_ids_with_multiple_revisions":0,"unrecognized_records":0,
            "host_message_total":null,"host_completeness_verified":false,"retired":false});
    }
    if let Some(tx)=conn{
        if present(&tx)?{
            let has_possible_hooks=if web_visible {
                // Browser capture uses UUID + '-' + SHA-256 of rendered
                // role/text. Count source IDs separately from revisions;
                // never infer a missing-message count or source order.
                let browser=browser_revision_counts(tx,Some(conversation))?;
                info["messages"]=json!(browser.revisions+browser.unrecognized);
                info["web_visible"]=json!({"observed_message_ids":browser.ids,"stored_revision_records":browser.revisions,
                    "message_ids_with_multiple_revisions":browser.multiple,"unrecognized_records":browser.unrecognized,
                    "host_message_total":null,"host_completeness_verified":false});
                // Valid browser revision IDs cannot be hook IDs. The
                // existing ordered index pass already counted every row.
                browser.unrecognized!=0
            }else{
                let count:i64=tx.query_row("SELECT count(*) FROM transcript_messages WHERE conversation=?1",[conversation],|r|r.get(0)).map_err(err)?;
                info["messages"]=json!(count);
                true
            };
            // Hook message identifiers use a fixed turn digest prefix.
            // Counts describe observed hook payloads, not verified complete
            // turns or hidden/missing host messages.
            if has_possible_hooks{
            let (prompts,replies,paired):(i64,i64,i64)=tx.query_row(
                "SELECT COALESCE(sum(u),0),COALESCE(sum(a),0),COALESCE(sum(u*a),0) FROM (
                 SELECT max(substr(message_id,39,1)='u' AND role='user') u,
                 max(substr(message_id,39,1)='a' AND role='assistant') a
                 FROM transcript_messages WHERE conversation=?1 AND message_id GLOB 'hook:*'
                 GROUP BY substr(message_id,6,32))",[conversation],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(err)?;
            info["hook_prompt_turns"]=json!(prompts);info["hook_reply_turns"]=json!(replies);info["hook_paired_turns"]=json!(paired);
            }
        }
        if capture_present(&tx)?{
            let (count,records,ordered)=coverage_totals(tx,conversation,order_present(tx)?)?;
            info["committed_through"]=json!(last_sequence(&tx,conversation)?);
            info["committed_batches"]=json!(count);info["submitted_records"]=json!(records);
            info["ordered_records"]=json!(ordered);
            info["source_order_complete"]=json!(ordered==records && (!web_visible||records>0));
        }
        if let Some(progress)=backfill::progress_status(tx,conversation)?{
            info["backfill"]=progress;
        }
        if let Some(progress)=follow::status(tx,conversation)?{
            info["follow"]=progress;
        }
        if web_visible {
            info["web_visible"]["retired"] = json!(web_capture_retired(tx, conversation)?);
        }
    }
    Ok(info)
}
fn codex_hook(cfg:&AppConfig,data:&[u8])->R<()>{
    enabled(cfg)?;
    let event:Value=serde_json::from_slice(data).map_err(|_|"Invalid Codex hook JSON")?;
    let cwd=event["cwd"].as_str().ok_or("Hook cwd missing")?;
    if !std::path::Path::new(cwd).is_absolute()||std::fs::canonicalize(cwd).map_err(|_|"Hook cwd unavailable")?!=cfg.work_dir.canonicalize().map_err(|_|"Project directory unavailable")?{
        return Err("Hook cwd does not match explicitly authorized project".into());
    }
    let session=label(event["session_id"].as_str().ok_or("Hook session_id missing")?)?;
    let conversation=format!("codex-hook:{session}");label(&conversation)?;
    let turn=label(event["turn_id"].as_str().ok_or("Hook turn_id missing")?)?;
    let (role,kind,text)=match event["hook_event_name"].as_str(){
        Some("UserPromptSubmit")=>("user","u",event["prompt"].as_str().ok_or("Hook prompt missing")?),
        Some("Stop")=>("assistant","a",event["last_assistant_message"].as_str().ok_or("Stop hook has no assistant text to capture")?),
        _=>return Err("Unsupported hook event; only UserPromptSubmit and Stop are accepted".into()),
    };
    // Preserve distinct visible messages within a turn, including repeated
    // Stop callbacks with changed text, without inventing host sequence IDs.
    // Identical text from repeated callbacks is a no-op.
    let turn_hash=crate::util::sha256_hex(turn.as_bytes());
    let body_hash=crate::util::sha256_hex(text.as_bytes());
    let id=format!("hook:{}:{kind}:{body_hash}",&turn_hash[..32]);
    import(cfg,&conversation,&[Message{message_id:id,role:role.into(),text:text.into()}],&chrono::Utc::now().to_rfc3339())?;
    Ok(())
}
fn web_retirement_present(conn: &Connection) -> R<bool> {
    conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='transcript_web_retired')"
    ).map_err(err)?.query_row([], |row| row.get(0)).map_err(err)
}

fn web_capture_retired(conn: &Connection, conversation: &str) -> R<bool> {
    if !web_retirement_present(conn)? { return Ok(false); }
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM transcript_web_retired WHERE conversation=?1)")
        .map_err(err)?.query_row([conversation], |row| row.get(0)).map_err(err)
}

fn allow_web_capture(cfg: &AppConfig, conversation: &str) -> R<Value> {
    label(conversation)?;
    if !conversation.strip_prefix(WEB_VISIBLE_PREFIX).is_some_and(|id| !id.is_empty()) {
        return Err("Opt-in requires an exact web-visible conversation identifier".into());
    }
    let Some(conn) = archive::open(cfg, false)? else {
        return Ok(json!({"conversation":conversation,"retired":false,"changed":false}));
    };
    if !web_retirement_present(&conn)? {
        return Ok(json!({"conversation":conversation,"retired":false,"changed":false}));
    }
    drop(conn);
    let mut conn = archive::open(cfg, true)?.ok_or("Archive unavailable")?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    let changed = tx.execute("DELETE FROM transcript_web_retired WHERE conversation=?1", [conversation])
        .map_err(err)? != 0;
    tx.commit().map_err(err)?;
    Ok(json!({"conversation":conversation,"retired":false,"changed":changed}))
}

fn delete(cfg:&AppConfig,conversation:&str)->R<Value>{
    label(conversation)?;
    if let Some(source)=conversation.strip_prefix("spool:"){
        let state=spool::status(cfg,source)?;
        if state["exists"]==true&&state["retired"]!=true{
            return Err("Discard the source queue first with spool-discard to prevent queued messages from recreating deleted history".into());
        }
    }
    let retire_web = conversation.starts_with(WEB_VISIBLE_PREFIX);
    if retire_web && conversation.len() == WEB_VISIBLE_PREFIX.len() {
        return Err("Deletion requires an exact web-visible conversation identifier".into());
    }
    if !retire_web {
        let Some(conn)=archive::open(cfg,false)? else{return Ok(json!({"deleted":0}));};
        if !present(&conn)?{return Ok(json!({"deleted":0}));}
    }
    let mut conn=archive::open(cfg,true)?.ok_or("Archive unavailable")?;
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    if retire_web {
        // Commit the retirement with deletion. A retry racing with this write
        // either commits first and is deleted, or sees the guard and fails.
        tx.execute_batch(WEB_RETIREMENT_SCHEMA).map_err(err)?;
        tx.execute("INSERT OR IGNORE INTO transcript_web_retired VALUES(?1)", [conversation]).map_err(err)?;
        if !present(&tx)? {
            tx.commit().map_err(err)?;
            return Ok(json!({"conversation":conversation,"deleted":0,"retired":true}));
        }
    }
    if !conversation.starts_with(ALTERNATE_PREFIX){
        // Delete FTS entries before authoritative rows, in the same transaction.
        // Stream one record at a time; never load the entire transcript.
        let mut rows=tx.prepare("SELECT id,body_fold FROM transcript_messages WHERE conversation=?1").map_err(err)?;
        let mut query=rows.query([conversation]).map_err(err)?;
        let mut remove=tx.prepare_cached("INSERT INTO transcript_fts(transcript_fts,rowid,body_fold) VALUES('delete',?1,?2)").map_err(err)?;
        while let Some(row)=query.next().map_err(err)?{
            let id:i64=row.get(0).map_err(err)?;
            let fold=row.get_ref(1).map_err(err)?.as_str().map_err(err)?;
            remove.execute(params![id,fold]).map_err(err)?;
        }
    }
    let n=tx.execute("DELETE FROM transcript_messages WHERE conversation=?1",[conversation]).map_err(err)?;
    backfill::delete_progress(&tx,conversation)?;
    tx.commit().map_err(err)?;
    let mut receipt = json!({"conversation":conversation,"deleted":n});
    if retire_web { receipt["retired"] = json!(true); }
    Ok(receipt)
}

fn read_input(file:&std::path::Path)->R<Vec<u8>>{
    let reader:Box<dyn Read>=if file==std::path::Path::new("-"){Box::new(std::io::stdin())}
        else{Box::new(std::fs::File::open(file).map_err(err)?)};
    let mut data=Vec::new();
    reader.take((MAX_IMPORT+1) as u64).read_to_end(&mut data).map_err(err)?;
    if data.len()>MAX_IMPORT{return Err("Input exceeds 64 MiB; split selected text into smaller JSONL imports".into());}
    Ok(data)
}
fn jsonl(data:&[u8])->R<Vec<Message>>{
    let text=std::str::from_utf8(data).map_err(|_|"Input is not UTF-8")?;
    let mut messages=Vec::new();
    for (i,line) in text.lines().enumerate(){
        if line.trim().is_empty(){continue;}
        if messages.len()==MAX_MESSAGES{return Err("Too many records in one import".into());}
        // Do not include a parser excerpt or message body in error output.
        messages.push(serde_json::from_str(line).map_err(|_|format!("Invalid JSONL record at line {}",i+1))?);
    }
    Ok(messages)
}
#[derive(Default,Deserialize)]
struct ExportIdentity{
    #[serde(default)]
    id:Value,
    #[serde(default)]
    conversation_id:Value,
}
fn export_identity(raw:&RawValue)->R<ExportIdentity>{
    if !raw.get().starts_with('{'){return Ok(ExportIdentity::default());}
    serde_json::from_str(raw.get()).map_err(|_|"Invalid or duplicate export conversation identity".into())
}
fn export_selected(raw:&RawValue)->R<(Vec<Message>,Value)>{
    let selected:Value=serde_json::from_str(raw.get()).map_err(|_|"Unsupported selected conversation JSON")?;
    chatgpt_selected(&selected)
}
fn export_selected_mode(raw:&RawValue,alternates:bool)->R<ExportBatch>{
    if !alternates{return export_selected(raw).map(ExportBatch::active);}
    let selected:Value=serde_json::from_str(raw.get()).map_err(|_|"Unsupported selected conversation JSON")?;
    export_batch(&selected,true)
}
// serde_json reads one byte at a time from an internally buffered source
// in streaming mode. Count bytes consumed, not bytes read ahead by the
// buffer. Per-record limits protect RawValue's temporary allocation.
struct ExportReader<R>{
    inner:R,
    pos:std::rc::Rc<std::cell::Cell<usize>>,
    end:std::rc::Rc<std::cell::Cell<usize>>,
}
impl<R:Read> Read for ExportReader<R>{
    fn read(&mut self,out:&mut [u8])->std::io::Result<usize>{
        if out.is_empty(){return Ok(0);}
        let allowed=self.end.get().saturating_sub(self.pos.get());
        if allowed==0{
            let mut extra=[0];
            return match self.inner.read(&mut extra)?{
                0=>Ok(0),
                _=>Err(std::io::Error::other("Export input exceeds streaming byte limit")),
            };
        }
        let limit=allowed.min(out.len());
        let n=self.inner.read(&mut out[..limit])?;
        self.pos.set(self.pos.get()+n);
        Ok(n)
    }
}
fn scan_large_export(
    reader:impl Read,ids:&[String],total_cap:usize,record_cap:usize,
)->R<(usize,Vec<Box<RawValue>>)>{
    use serde::de::{Error as _,SeqAccess,Visitor};
    use std::{cell::Cell,rc::Rc};
    struct Scan<'a>{
        ids:&'a [String],pos:Rc<Cell<usize>>,end:Rc<Cell<usize>>,total:usize,record:usize,
    }
    impl<'de> Visitor<'de> for Scan<'_>{
        type Value=(usize,Vec<Box<RawValue>>);
        fn expecting(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
            f.write_str("a conversations.json array")
        }
        fn visit_seq<A:SeqAccess<'de>>(self,mut seq:A)->Result<Self::Value,A::Error>{
            let mut wanted=std::collections::BTreeMap::new();
            for (i,id) in self.ids.iter().enumerate(){
                if wanted.insert(id.as_str(),i).is_some(){return Err(A::Error::custom("Duplicate selected conversation"));}
            }
            let mut count=0;
            let mut retained=0usize;
            let mut slots=(0..self.ids.len()).map(|_|None).collect::<Vec<_>>();
            loop{
                let start=self.pos.get();
                self.end.set(self.total.min(start.saturating_add(self.record)));
                let Some(raw)=seq.next_element::<Box<RawValue>>()? else{break;};
                count+=1;
                let identity=export_identity(&raw).map_err(A::Error::custom)?;
                let a=identity.id.as_str().and_then(|s|wanted.get(s)).copied();
                let b=identity.conversation_id.as_str().and_then(|s|wanted.get(s)).copied();
                if a.is_some()&&b.is_some()&&a!=b{return Err(A::Error::custom("Multiple selected aliases refer to one conversation"));}
                if let Some(i)=a.or(b){
                    if slots[i].is_some(){return Err(A::Error::custom("Selected conversation identity is ambiguous"));}
                    retained=retained.saturating_add(raw.get().len());
                    if retained>self.record{return Err(A::Error::custom("Selected conversations exceed the per-transaction byte limit"));}
                    slots[i]=Some(raw);
                }
            }
            self.end.set(self.total);
            let selected=slots.into_iter().collect::<Option<Vec<_>>>().ok_or_else(||A::Error::custom("Selected conversation not found"))?;
            Ok((count,selected))
        }
    }
    let pos=Rc::new(Cell::new(0));let end=Rc::new(Cell::new(total_cap.min(record_cap)));
    let mut de=serde_json::Deserializer::from_reader(ExportReader{inner:BufReader::new(reader),pos:pos.clone(),end:end.clone()});
    let visitor=Scan{ids,pos,end,total:total_cap,record:record_cap};
    let safe_error=|e:serde_json::Error|{
        let rendered=e.to_string();
        let summary=rendered.split(" at line ").next().unwrap_or("");
        match summary{
            "Duplicate selected conversation"|"Multiple selected aliases refer to one conversation"|
            "Selected conversation identity is ambiguous"|"Selected conversations exceed the per-transaction byte limit"|
            "Selected conversation not found"|"Invalid or duplicate export conversation identity"|
            "Export input exceeds streaming byte limit"=>summary.to_owned(),
            _=>format!("Invalid streamed conversations.json near line {}, column {}",e.line(),e.column()),
        }
    };
    let result=serde::de::Deserializer::deserialize_seq(&mut de,visitor).map_err(safe_error)?;
    de.end().map_err(safe_error)?;
    Ok(result)
}
#[cfg(test)]
fn import_large_export(cfg:&AppConfig,file:&std::path::Path,ids:&[String])->R<Value>{
    import_large_export_mode(cfg,file,ids,false)
}
fn import_large_export_mode(cfg:&AppConfig,file:&std::path::Path,ids:&[String],alternates:bool)->R<Value>{
    enabled(cfg)?;
    if ids.is_empty()||ids.len()>MAX_EXPORT_CHATS{return Err("Select 1..256 conversations per transaction".into());}
    for id in ids{
        label(id)?;
        check_export_identity(id)?;
    }
    let reader:Box<dyn Read>=if file==std::path::Path::new("-"){Box::new(std::io::stdin().lock())}
        else{Box::new(std::fs::File::open(file).map_err(err)?)};
    let(count,selected)=scan_large_export(reader,ids,MAX_LARGE_EXPORT,MAX_IMPORT)?;
    commit_export(cfg,ids.iter().map(String::as_str).zip(selected.iter().map(|raw|export_selected_mode(raw,alternates))),count,false,alternates)
}
/// Legacy conversations.json format: import only the explicitly selected
/// active branch, visible user/assistant string parts. No system messages,
/// hidden thoughts, attachments, inactive branches or tool payloads.
fn chatgpt(data:&[u8],conversation:&str)->R<(Vec<Message>,Value)>{
    let all:Value=serde_json::from_slice(data).map_err(|_|"Unsupported ChatGPT export JSON")?;
    let all=all.as_array().ok_or("Expected conversations.json array; use JSONL for other formats")?;
    let mut matches=all.iter().filter(|c|c["id"].as_str()==Some(conversation)||c["conversation_id"].as_str()==Some(conversation));
    let selected=matches.next().ok_or("Selected conversation not found")?;
    if matches.next().is_some(){return Err("Selected conversation identity is ambiguous".into());}
    chatgpt_selected(selected)
}
fn chatgpt_selected(selected:&Value)->R<(Vec<Message>,Value)>{
    let batch=export_batch(selected,false)?;
    Ok((batch.messages,batch.info))
}
struct ExportBatch{messages:Vec<Message>,info:Value,alternates:Vec<Message>}
impl ExportBatch{
    fn active((messages,info):(Vec<Message>,Value))->Self{Self{messages,info,alternates:Vec::new()}}
}
fn export_batch(selected:&Value,include_alternates:bool)->R<ExportBatch>{
    let mapping=selected["mapping"].as_object().ok_or("Unsupported export: mapping is missing")?;
    let mut node=selected["current_node"].as_str().ok_or("Unsupported export: active branch is missing")?;
    let mut chain=Vec::new();
    let mut visited=BTreeSet::new();
    loop{
        if !visited.insert(node)||chain.len()>=MAX_MESSAGES{return Err("Invalid or oversized active branch".into());}
        let entry=mapping.get(node).ok_or("Broken active branch link")?;
        chain.push((node,entry));
        match entry.get("parent"){Some(Value::Null)=>break,Some(v)=>node=v.as_str().ok_or("Invalid parent link")?,None=>return Err("Missing parent link".into())}
    }
    let (messages,skipped,skipped_parts)=visible_export_parts(chain.iter().rev().map(|(id,entry)|(*id,*entry)))?;
    let mut info=json!({"format":"chatgpt-active-branch-text","active_nodes":chain.len(),"inactive_nodes":mapping.len().saturating_sub(chain.len()),
        "skipped_active_nodes":skipped,"skipped_nontext_parts":skipped_parts});
    let mut alternates=Vec::new();
    if include_alternates{
        if mapping.len()>MAX_MESSAGES{return Err("Alternate branch graph exceeds the node limit".into());}
        // Parent links are authoritative. Walk from the active branch's
        // root exactly once; missing parents, cycles and extra roots
        // cannot masquerade as valid alternate history.
        let root=chain.last().ok_or("Missing export root")?.0;
        let mut children=std::collections::BTreeMap::<&str,Vec<&str>>::new();
        for (id,node) in mapping{
            match node.get("parent"){
                Some(Value::Null) if id==root=>{},
                Some(Value::String(parent)) if mapping.contains_key(parent)=>children.entry(parent).or_default().push(id),
                _=>return Err("Invalid alternate branch parent".into()),
            }
        }
        let mut ordered=vec![root];
        let mut index=0;
        while let Some(id)=ordered.get(index).copied(){
            if let Some(kids)=children.get(id){ordered.extend(kids);}
            index+=1;
        }
        if ordered.len()!=mapping.len(){return Err("Disconnected or cyclic alternate branch".into());}
        let (records,skipped,parts)=visible_export_parts(ordered.into_iter().filter(|id|!visited.contains(id)).map(|id|(id,&mapping[id])))?;
        info["alternate_records"]=json!(records.len());
        info["skipped_alternate_nodes"]=json!(skipped);
        info["skipped_alternate_nontext_parts"]=json!(parts);
        alternates=records;
    }
    Ok(ExportBatch{messages,info,alternates})
}
fn visible_export_parts<'a>(nodes:impl IntoIterator<Item=(&'a str,&'a Value)>)->R<(Vec<Message>,usize,usize)>{
    let mut messages=Vec::new();
    let mut skipped=0usize;
    let mut skipped_parts=0usize;
    for (id,entry) in nodes{
        let msg=&entry["message"];
        let role=msg["author"]["role"].as_str().unwrap_or("");
        let visible=|field:&Value,expected:&str|field.is_null()||field.as_str()==Some(expected);
        let hidden=&msg["metadata"]["is_visually_hidden_from_conversation"];
        if !matches!(role,"user"|"assistant")||!(hidden.is_null()||hidden==false)
            ||!visible(&msg["recipient"],"all")
            ||!visible(&msg["channel"],"final"){
            skipped+=1;continue;
        }
        if !matches!(msg["content"]["content_type"].as_str(),Some("text"|"multimodal_text")){
            skipped+=1;continue;
        }
        let Some(parts)=msg["content"]["parts"].as_array() else{skipped+=1;continue;};
        if parts.is_empty(){skipped+=1;continue;}
        for (i,part) in parts.iter().enumerate(){
            if let Some(text)=part.as_str(){
                messages.push(Message{message_id:format!("{id}:{i}"),role:role.to_owned(),text:text.to_owned()});
                if messages.len()>MAX_MESSAGES{return Err("Too many visible text parts".into());}
            }else{skipped_parts+=1;}
        }
    }
    Ok((messages,skipped,skipped_parts))
}
// Parse once, resolve exact IDs (including alias collisions), then commit
// the entire bounded selection atomically. Never auto-import unselected chats.
#[cfg(test)]
fn import_export(cfg:&AppConfig,data:&[u8],ids:&[String],all:bool)->R<Value>{
    import_export_mode(cfg,data,ids,all,false)
}
fn check_export_identity(id:&str)->R<()>{
    label(id)?;
    if id.starts_with("spool:")||id.starts_with(ALTERNATE_PREFIX){return Err("Export cannot target a reserved source identity".into());}
    Ok(())
}
fn import_export_mode(cfg:&AppConfig,data:&[u8],ids:&[String],all:bool,alternates:bool)->R<Value>{
    enabled(cfg)?;
    if all&&alternates{return Err("Alternate branches require explicitly selected conversations".into());}
    if all==!ids.is_empty(){return Err("Select explicit conversation IDs or --all".into());}
    let export:Value=serde_json::from_slice(data).map_err(|_|"Unsupported ChatGPT export JSON")?;
    let chats=export.as_array().ok_or("Expected conversations.json array")?;
    let selected=if all{
        if chats.len()>MAX_EXPORT_CHATS{return Err("Export exceeds 256 conversations per transaction; select smaller groups".into());}
        chats.iter().map(|v|v["id"].as_str().or_else(||v["conversation_id"].as_str())
            .map(str::to_owned).ok_or("Export conversation missing ID")).collect::<Result<Vec<_>,_>>()?
    }else{ids.to_vec()};
    if selected.is_empty()||selected.len()>MAX_EXPORT_CHATS{return Err("Select 1..256 conversations per transaction".into());}
    let mut wanted=std::collections::BTreeMap::new();
    for id in &selected{
        check_export_identity(id)?;
        if wanted.insert(id.as_str(),None).is_some(){return Err("Duplicate selected conversation".into());}
    }
    for (i,chat) in chats.iter().enumerate(){
        let a=chat["id"].as_str();
        let b=chat["conversation_id"].as_str();
        for alias in [a,b].into_iter().flatten(){
            if let Some(slot)=wanted.get_mut(alias){
                if slot.is_some_and(|old|old!=i){return Err("Selected conversation identity is ambiguous".into());}
                *slot=Some(i);
            }
        }
    }
    let mut seen=BTreeSet::new();
    let mut matches=Vec::new();
    for id in &selected{
        let i=wanted[id.as_str()].ok_or("Selected conversation not found")?;
        if !seen.insert(i){return Err("Multiple selected aliases refer to one conversation".into());}
        matches.push(i);
    }
    commit_export(cfg,selected.iter().map(String::as_str).zip(matches.into_iter().map(|i|export_batch(&chats[i],alternates))),chats.len(),all,alternates)
}
fn commit_export<'a>(cfg:&AppConfig,selected:impl IntoIterator<Item=(&'a str,R<ExportBatch>)>,count:usize,all:bool,alternates:bool)->R<Value>{
    let mut conn=archive::open(cfg,true)?.ok_or("Archive unavailable")?;
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
    if !present(&tx)?{tx.execute_batch(SCHEMA).map_err(err)?;}
    let now=chrono::Utc::now().to_rfc3339();
    let mut receipts=Vec::new();
    let mut inserted=0usize;
    let mut records=0usize;
    for (id,record) in selected{
        let ExportBatch{messages,info,alternates:archived}=record?;
        if !messages.is_empty(){validate(&messages)?;}
        if !archived.is_empty(){validate(&archived)?;}
        let record_count=messages.len()+archived.len();
        records=records.checked_add(record_count).ok_or("Export record count overflow")?;
        if records>MAX_MESSAGES{return Err("Selection exceeds 16384 visible records; use smaller groups".into());}
        let mut n=insert_messages(&tx,id,&messages,&now)?;
        let mut receipt=json!({"conversation":id,"source":info});
        if alternates{
            let archived_id=format!("{ALTERNATE_PREFIX}{id}");label(&archived_id)?;
            n+=insert_messages(&tx,&archived_id,&archived,&now)?;
            receipt["alternate_conversation"]=json!(archived_id);
        }
        inserted+=n;
        receipt["inserted"]=json!(n);receipt["unchanged"]=json!(record_count-n);receipt["source_records"]=json!(record_count);
        receipts.push(receipt);
    }
    tx.commit().map_err(err)?;
    Ok(json!({"conversations":receipts,"inserted":inserted,"unchanged":records-inserted,"source_records":records,
        "export_conversations":count,"selected_all":all,"coverage":if alternates{"selected_active_and_alternate_visible_text_only"}else{"selected_active_branch_visible_text_only"}}))
}
pub fn run(cfg:&AppConfig,args:HistoryArgs)->R<()>{
    let maintain_index=matches!(&args.action,HistoryAction::Import{..}|HistoryAction::ImportExport{..}|HistoryAction::Delete{..});
    let receipt=match args.action{
        HistoryAction::ArchiveVerify{confirm}=>{
            if !confirm{return Err("Archive verification requires --confirm (write-locking diagnostic transaction)".into());}
            audit::verify(cfg)?
        },
        HistoryAction::SourceRevisions{conversation,after_id,limit,revision_id}=>source_revisions::inspect(cfg,&conversation,after_id,limit,revision_id)?,
        HistoryAction::BuildSemanticIndex{limit,pages,confirm}=>{
            if !confirm{return Err("Building local sentence embeddings requires --confirm for this project archive".into());}
            semantic::build(cfg,limit,pages)?
        }
        HistoryAction::SemanticIndexStatus=>semantic::status(cfg)?,
        HistoryAction::CompactSemanticIndex{confirm}=>{
            if !confirm{return Err("Compacting derived embeddings requires --confirm".into());}
            semantic::compact_index(cfg)?
        }
        HistoryAction::DropSemanticIndex{confirm}=>{
            if !confirm{return Err("Dropping derived embeddings requires --confirm".into());}
            semantic::drop_index(cfg)?
        }
        HistoryAction::SemanticSearch{file,conversation,limit,minimum_similarity}=>{
            let source:Box<dyn Read>=if file==std::path::Path::new("-"){Box::new(std::io::stdin())}
                else{Box::new(std::fs::File::open(file).map_err(err)?)};
            let mut goal=String::new();
            source.take(4097).read_to_string(&mut goal).map_err(|_|"Invalid UTF-8 semantic search input")?;
            if goal.len()>4096{return Err("Semantic search goal exceeds 4096 bytes".into());}
            let mut query=json!({"scope":"semantic","goal":goal.trim(),"limit":limit});
            if let Some(id)=conversation{query["conversation"]=json!(id);}
            if let Some(threshold)=minimum_similarity{
                if !(0.0..=1.0).contains(&threshold){return Err("Minimum similarity must be between 0 and 1".into());}
                query["minimum_similarity"]=json!(threshold);
            }
            let (result,_)=semantic::recall(cfg,&query)?;
            serde_json::from_str(&result).map_err(err)?
        }
        HistoryAction::BuildStemIndex{limit,pages,confirm}=>{
            if !confirm{return Err("Building the local transcript stem index requires --confirm".into());}
            stem::build_pages(cfg,limit,pages)?
        }
        HistoryAction::StemIndexStatus=>stem::status(cfg)?,
        HistoryAction::DropStemIndex{confirm}=>{
            if !confirm{return Err("Dropping the derived stem index requires --confirm".into());}
            stem::drop_index(cfg)?
        }
        HistoryAction::ChatPreview{conversation,file,context_bytes,include_project_memory,compact_history,metadata_only}=>{
            let preview=host::preview(cfg,&conversation,&file,context_bytes as usize,include_project_memory,compact_history)?;
            if metadata_only{
                host::preview_metadata(&preview,context_bytes)?
            }else{preview}
        }
        HistoryAction::ChatTurn{conversation,turn,model,file,context_bytes,max_output_tokens,include_project_memory,compact_history,streaming,confirm}=>{
            enabled(cfg)?;
            if !confirm{return Err("Chat turn requires explicit --confirm for local storage and a potentially billable API request".into());}
            host::run(cfg,&conversation,&turn,&model,&file,context_bytes as usize,max_output_tokens,include_project_memory,streaming,compact_history)?
        }
        HistoryAction::ChatResult{conversation,turn}=>host::result(cfg,&conversation,&turn)?,
        HistoryAction::ChatAbandon{conversation,turn,confirm}=>{
            if !confirm{return Err("Chat abandonment requires --confirm; stop the original sender first".into());}
            host::abandon(cfg,&conversation,&turn)?
        }
        HistoryAction::SpoolEnqueue{conversation,batch_id,file,confirm}=>{
            enabled(cfg)?;
            if !confirm{return Err("Source queue requires explicit --confirm".into());}
            spool::enqueue_file(cfg,&conversation,&batch_id,&file)?
        }
        HistoryAction::SpoolDrain{conversation,max_batches,confirm}=>{
            enabled(cfg)?;
            if !confirm{return Err("Source queue delivery requires explicit --confirm".into());}
            spool::drain(cfg,&conversation,max_batches)?
        }
        HistoryAction::SpoolStatus{conversation}=>spool::status(cfg,&conversation)?,
        HistoryAction::SpoolVerify{conversation,after_sequence,max_batches}=>spool::verify(cfg,&conversation,after_sequence,max_batches)?,
        HistoryAction::SpoolDiscard{conversation,confirm}=>{
            if !confirm{return Err("Source queue discard requires explicit --confirm".into());}
            spool::discard(cfg,&conversation)?
        }
        HistoryAction::BackfillCodex{thread,codex_bin,max_pages,cursor,resume,restart,confirm}=>{
            enabled(cfg)?;
            if !confirm{return Err("Backfill requires explicit --confirm for the selected local thread".into());}
            return backfill::run(cfg,&thread,&codex_bin,max_pages,cursor,resume||restart,restart);
        }
        HistoryAction::FollowCodex{thread,project,sweep_older,archived_only,include_archived,restart_discovery,thread_limit,codex_bin,interval_seconds,pages_per_poll,polls,restart_sweep,confirm}=>{
            enabled(cfg)?;
            if !confirm{return Err("Following history requires --confirm for the selected Codex thread or exact project".into());}
            return follow::run(cfg,thread.as_deref(),project,sweep_older,archived_only,include_archived,restart_discovery,thread_limit,&codex_bin,interval_seconds,pages_per_poll,polls,restart_sweep);
        }
        HistoryAction::CaptureCodex{thread,file,confirm}=>{
            enabled(cfg)?;
            if !confirm{return Err("Codex event capture requires explicit --confirm for this thread".into());}
            let reader:Box<dyn Read>=if file==std::path::Path::new("-"){Box::new(std::io::stdin())}
                else{Box::new(std::fs::File::open(file).map_err(err)?)};
            return capture_codex(cfg,&thread,BufReader::new(reader),std::io::stdout().lock());
        }
        HistoryAction::Capture{conversation,file,confirm}=>{
            enabled(cfg)?;
            if !confirm{return Err("Capture requires explicit --confirm for this source".into());}
            let reader:Box<dyn Read>=if file==std::path::Path::new("-"){Box::new(std::io::stdin())}
                else{Box::new(std::fs::File::open(file).map_err(err)?)};
            return capture_stream(cfg,&conversation,BufReader::new(reader),std::io::stdout().lock());
        }
        HistoryAction::CaptureStatus{conversation}=>capture_status(cfg,&conversation)?,
        HistoryAction::CaptureStatusBatch{conversations}=>capture_status_batch(cfg,&conversations)?,
        HistoryAction::ArchiveLocation=>archive::locate(cfg)?,
        // Preserve the legacy helper handshake while advertising the
        // larger explicitly negotiated singleton capability.
        HistoryAction::CaptureLimits=>json!({"maxTextBytes":LEGACY_WEB_TEXT,"maxExtendedTextBytes":MAX_WEB_TEXT}),
        HistoryAction::MemoryHealth=>memory_health(cfg,
            std::env::var_os("CODEX_FREE_MEMORY_HEALTH_ARCHIVE_ONLY").as_deref()
                !=Some(std::ffi::OsStr::new("1")))?,
        HistoryAction::CodexHook{confirm}=>{
            enabled(cfg)?;
            if !confirm{return Err("Codex hook capture requires explicit --confirm and trusted hook configuration".into());}
            let mut data=Vec::new();
            std::io::stdin().take((MAX_FRAME+1) as u64).read_to_end(&mut data).map_err(err)?;
            if data.len()>MAX_FRAME{return Err("Codex hook payload exceeds 4 MiB".into());}
            codex_hook(cfg,&data)?;
            // Never emit capture receipts or source text as developer context.
            json!({})
        }
        HistoryAction::Import{conversation,file,format,confirm}=>{
            enabled(cfg)?;
            if !confirm{return Err("Import requires --confirm after reviewing the selected source for sensitive information".into());}
            label(&conversation)?;
            if conversation.starts_with(ALTERNATE_PREFIX){return Err("Use selected export import for alternate branch archives".into());}
            let data=read_input(&file)?;
            let (messages,info)=match format{ImportFormat::Jsonl=>(jsonl(&data)?,json!({"format":"jsonl"})),ImportFormat::Chatgpt=>chatgpt(&data,&conversation)?};
            let mut receipt=import(cfg,&conversation,&messages,&chrono::Utc::now().to_rfc3339())?;
            receipt["source"]=info;receipt
        }
        HistoryAction::ImportExport{conversation,all,file,confirm,stream_large,include_alternates}=>{
            enabled(cfg)?;
            if !confirm{return Err("Export import requires --confirm after reviewing selected chats".into());}
            if stream_large{import_large_export_mode(cfg,&file,&conversation,include_alternates)?}
            else{import_export_mode(cfg,&read_input(&file)?,&conversation,all,include_alternates)?}
        }
        HistoryAction::Supersede{conversation,message_id,replacement_conversation,replacement_message_id,confirm}=>{
            if !confirm{return Err("Supersession requires --confirm for both exact message identities".into());}
            policy::declare(cfg,(&conversation,&message_id),Some((&replacement_conversation,&replacement_message_id)))?
        }
        HistoryAction::ClearSupersession{conversation,message_id,confirm}=>{
            if !confirm{return Err("Clearing supersession requires --confirm".into());}
            policy::declare(cfg,(&conversation,&message_id),None)?
        }
        HistoryAction::Delete{conversation,confirm}=>{
            if !confirm{return Err("Deletion requires --confirm".into());}
            delete(cfg,&conversation)?
        }
        HistoryAction::AllowWebCapture{conversation,confirm}=>{
            if !confirm{return Err("Allowing browser capture again requires --confirm for this conversation".into());}
            allow_web_capture(cfg,&conversation)?
        }
    };
    if maintain_index&&stem::maintain(cfg).is_err(){tracing::warn!("Optional transcript stem index maintenance deferred");}
    println!("{receipt}");
    Ok(())
}

pub(crate) fn recall(cfg:&AppConfig,args:&Value)->R<(String,bool)>{
    enabled(cfg)?;
    if args.get("queries").is_some(){return archive::recall_transcript_batch(cfg,args);}
    let conn=archive::open(cfg,false)?;
    let tx=conn.as_ref().map(|c|c.unchecked_transaction().map_err(err)).transpose()?;
    let result=recall_in(cfg,args,tx.as_deref())?;
    if let Some(tx)=tx{tx.commit().map_err(err)?;}
    Ok(result)
}
fn optional_label<'a>(args:&'a Value,key:&str)->R<Option<&'a str>>{
    args.get(key).map(|v|label(v.as_str().ok_or("Expected string identifier")?)).transpose()
}
// Capture IDs reflect insertion order, which can differ from the sender's
// sequence after imports or replays. This separate view exposes only verified
// sequenced-frame membership, never inventing chronology for legacy imports.
fn source_order_in(cfg:&AppConfig,args:&Value,conn:Option<&Connection>,conversation:&str)->R<(String,bool)>{
    if args["source_order"]!=true||args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),
        "scope"|"conversation"|"source_order"|"after_sequence"|"after_ordinal"|"limit"|"output_tokens"))){
        return Err("source_order=true requires an exact conversation, optional paired cursor and limit".into());
    }
    let after=match (args.get("after_sequence"),args.get("after_ordinal")){
        (None,None)=>(0i64,0i64),
        (Some(s),Some(o))=>(s.as_i64().filter(|v|(1..=MAX_ID).contains(v)).ok_or("Invalid source sequence cursor")?,
            o.as_i64().filter(|v|(0..64).contains(v)).ok_or("Invalid source ordinal cursor")?),
        _=>return Err("Supply both after_sequence and after_ordinal".into())
    };
    let limit=args.get("limit").map(|v|v.as_u64().filter(|v|(1..=64).contains(v)).ok_or("Source order limit must be 1..64")).transpose()?.unwrap_or(8);
    let ceiling=archive::page_budget(cfg);
    let mut text=format!("{{\"scope\":\"transcript\",\"conversation\":{},\"coverage\":\"sequenced_frames_only\",\"messages\":[",json!(conversation));
    let mut units=json_payload_bytes(&text);
    let mut last=after;
    let mut count=0u64;
    let mut more=false;
    let mut complete=false;
    if let Some(conn)=conn{
        if capture_present(conn)?{
            if order_present(conn)?{
                let (_,submitted,ordered)=coverage_totals(conn,conversation,true)?;
                complete=ordered==submitted;
                let mut stmt=conn.prepare_cached("SELECT o.sequence,o.ordinal,o.message_id,m.role,length(CAST(m.body AS BLOB))
                    FROM transcript_capture_order o LEFT JOIN transcript_messages m
                    ON m.conversation=o.conversation AND m.message_id=o.message_id
                    WHERE o.conversation=?1 AND (o.sequence,o.ordinal)>(?2,?3)
                    ORDER BY o.sequence,o.ordinal LIMIT ?4").map_err(err)?;
                let mut rows=stmt.query(params![conversation,after.0,after.1,limit+1]).map_err(err)?;
                while let Some(row)=rows.next().map_err(err)?{
                    if count==limit{more=true;break;}
                    let sequence:i64=row.get(0).map_err(err)?;
                    let ordinal:i64=row.get(1).map_err(err)?;
                    let id:String=row.get(2).map_err(err)?;
                    let role:String=row.get(3).map_err(err)?;
                    let bytes:u64=row.get(4).map_err(err)?;
                    label(&id)?;
                    if !(1..=MAX_ID).contains(&sequence)||!(0..64).contains(&ordinal)||bytes>MAX_TEXT as u64||!matches!(role.as_str(),"user"|"assistant"){
                        return Err("Invalid source order metadata".into());
                    }
                    let entry=json!({"sequence":sequence,"ordinal":ordinal,"message_id":id,"role":role,"bytes":bytes}).to_string();
                    let extra=json_payload_bytes(&entry)+u64::from(count>0);
                    let footer=format!("],\"next_after_sequence\":{sequence},\"next_after_ordinal\":{ordinal},\"source_order_complete\":false}}");
                    let reserve=json_payload_bytes(&footer).max(json_payload_bytes("],\"next_after_sequence\":null,\"next_after_ordinal\":null,\"source_order_complete\":false}"));
                    if units.saturating_add(extra).saturating_add(reserve)>ceiling{
                        if count==0{return Err("Source order record exceeds output budget".into());}
                        more=true;break;
                    }
                    if count>0{text.push(',');}
                    text.push_str(&entry);units+=extra;count+=1;last=(sequence,ordinal);
                }
            }
        }
    }
    let next_sequence=if more{last.0.to_string()}else{"null".into()};
    let next_ordinal=if more{last.1.to_string()}else{"null".into()};
    text.push_str(&format!("],\"next_after_sequence\":{next_sequence},\"next_after_ordinal\":{next_ordinal},\"source_order_complete\":{complete}}}"));
    if json_payload_bytes(&text)>ceiling{return Err("Source order page exceeds output budget".into());}
    Ok((text,more))
}
// Exact original-text excerpts. Prefer exact anchors, then longer terms.
// Map folded UTF-8 offsets to original codepoint boundaries, including
// expanding lowercase mappings.
fn excerpt_span(body:&str,terms:&[String],literal:Option<&str>,quoted_goal:Option<&str>)->Option<(usize,usize)>{
    let mut found=None;
    if !terms.is_empty()||literal.is_some(){
        let ascii=body.is_ascii();
        let folded=transcript_rank::fold_excerpt(body,ascii);
        let hit=terms.iter().map(String::as_str).chain(literal)
            .filter_map(|t|{
                let anchor=transcript_rank::anchor(t,quoted_goal);
                let exact=if anchor{folded.match_indices(t).find(|(i,_)|transcript_rank::anchor_boundary(&folded,*i,*i+t.len())).map(|(i,_)|i)}
                    else{None};
                exact.map(|i|(true,t.len(),i)).or_else(||folded.find(t).map(|i|(false,t.len(),i)))
            })
            .max_by(|a,b|a.0.cmp(&b.0).then_with(||a.1.cmp(&b.1)).then_with(||b.2.cmp(&a.2)));
        if let Some((_,len,offset))=hit{
            if ascii{found=Some((offset,offset+len));}
            else{
                let mut position=0usize;
                let mut first=None;
                let mut last=None;
                for (i,c) in body.char_indices(){
                    let next=position+c.to_lowercase().map(char::len_utf8).sum::<usize>();
                    if first.is_none()&&offset<next{first=Some(i);}
                    if offset+len<=next{last=Some(i+c.len_utf8());break;}
                    position=next;
                }
                if let (Some(a),Some(b))=(first,last){found=Some((a,b));}
            }
        }
    }
    found
}

const EXCERPT_BYTES: usize = 256;

fn excerpt<'a>(body:&'a str,terms:&[String],literal:Option<&str>)->(&'a str,usize,bool){
    bounded_excerpt(body,excerpt_span(body,terms,literal,None))
}

fn bounded_excerpt(body: &str, found: Option<(usize, usize)>) -> (&str, usize, bool) {
    excerpt_with_width(body,found,EXCERPT_BYTES)
}
fn excerpt_with_width(body: &str, found: Option<(usize, usize)>, width:usize) -> (&str, usize, bool) {
    let mut start=found.map(|(a,b)|a.saturating_sub(80.min(width/3)).max(b.saturating_sub(width)).min(a)).unwrap_or(0);
    while !body.is_char_boundary(start){start+=1;}
    let mut end=(start+width).min(body.len());
    while !body.is_char_boundary(end){end-=1;}
    (&body[start..end],start,found.is_some_and(|(a,b)|a>=start&&b<=end))
}
pub(crate) fn recall_in(cfg:&AppConfig,args:&Value,conn:Option<&Connection>)->R<(String,bool)>{
    recall_in_role(cfg,args,conn,false)
}

// Internal owned-host recovery only. Reuse the ranked query, validation,
// revision exclusions, excerpt selection and page budget, while keeping
// user question echoes out of the candidate pool itself.
fn recall_assistant_evidence(cfg:&AppConfig,goal:&str)->R<(String,bool)>{
    let conn=archive::open(cfg,false)?;
    let tx=conn.as_ref().map(|c|c.unchecked_transaction().map_err(err)).transpose()?;
    let args=json!({"goal":goal,"ranked":true,"coverage_ranked":true,"current_only":true,
        "keys_only":false,"limit":2});
    let result=recall_in_role(cfg,&args,tx.as_deref(),true)?;
    if let Some(tx)=tx{tx.commit().map_err(err)?;}
    Ok(result)
}

// An exact conversation has its own ordered row range. For common literals,
// fill the requested page there without walking cross-chat trigram matches.
// Bound the probe for rare literals and large messages before using FTS.
fn scoped_literal_candidates(
    conn: &Connection,
    conversation: &str,
    before: i64,
    literal: &str,
    count: usize,
) -> R<Option<Vec<i64>>> {
    const PROBE_ROWS: usize = 128;
    const PROBE_BYTES: usize = 256 * 1024;
    let mut statement = conn.prepare_cached(
        "SELECT id,body_fold FROM transcript_messages
         WHERE conversation=?1 AND id<?2 ORDER BY id DESC LIMIT ?3",
    ).map_err(err)?;
    let mut rows = statement.query(params![conversation, before, PROBE_ROWS + 1]).map_err(err)?;
    let finder = memchr::memmem::Finder::new(literal.as_bytes());
    let mut remaining = PROBE_BYTES;
    let mut ids = Vec::with_capacity(count);
    for _ in 0..PROBE_ROWS {
        let Some(row) = rows.next().map_err(err)? else { return Ok(Some(ids)); };
        let body = row.get_ref(1).map_err(err)?.as_bytes().map_err(err)?;
        let Some(left) = remaining.checked_sub(body.len()) else { return Ok(None); };
        remaining = left;
        if finder.find(body).is_some() {
            ids.push(row.get(0).map_err(err)?);
            if ids.len() == count {
                return Ok(Some(ids));
            }
        }
    }
    Ok(rows.next().map_err(err)?.is_none().then_some(ids))
}

fn recall_in_role(cfg:&AppConfig,args:&Value,conn:Option<&Connection>,assistant_only:bool)->R<(String,bool)>{
    enabled(cfg)?;
    let conversation=optional_label(args,"conversation")?;
    let message=optional_label(args,"message_id")?;
    if ["source_order","after_sequence","after_ordinal"].iter().any(|k|args.get(k).is_some()){
        return source_order_in(cfg,args,conn,conversation.ok_or("Source order requires conversation")?);
    }
    if let Some(status)=args.get("capture_status"){
        if status!=true||args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"scope"|"conversation"|"capture_status"|"output_tokens"))){
            return Err("capture_status=true requires only an exact conversation and optional output budget".into());
        }
        let info=capture_status_in(conversation.ok_or("Capture status requires conversation")?,conn)?.to_string();
        if json_payload_bytes(&info)>archive::page_budget(cfg){return Err("Capture status exceeds output budget".into());}
        return Ok((info,false));
    }
    if message.is_some()||args.get("value_offset").is_some()||args.get("value_sha256").is_some(){
        if args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"scope"|"conversation"|"message_id"|"value_offset"|"value_sha256"|"output_tokens"))){
            return Err("Exact transcript paging cannot combine with search filters".into());
        }
        let conversation=conversation.ok_or("Exact transcript paging requires conversation")?;
        let message=message.ok_or("Exact transcript paging requires message_id")?;
        let conn=conn.ok_or("Transcript message not found")?;
        if !present(conn)?{return Err("Transcript message not found".into());}
        let (body,time):(String,String)=conn.prepare_cached("SELECT body,captured_at FROM transcript_messages WHERE conversation=?1 AND message_id=?2").map_err(err)?
            .query_row(params![conversation,message],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(err)?.ok_or("Transcript message not found")?;
        if body.len()>text_limit(conversation)||body.contains('\0'){return Err("Invalid stored transcript value".into());}
        return archive::value_chunk_in(cfg,&format!("{conversation}/{message}"),&body,&time,args,None);
    }
    if args.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"scope"|"conversation"|"goal"|"terms"|"query"|"before_message"|"after_message_id"|"limit"|"keys_only"|"ranked"|"coverage_ranked"|"current_only"|"concept_fallback"|"stem_fallback"|"output_tokens"))){
        return Err("Unexpected transcript search argument".into());
    }
    let forward = if let Some(anchor) = optional_label(args,"after_message_id")? {
        if args.as_object().is_some_and(|o| o.keys().any(|k| !matches!(k.as_str(),
            "scope"|"conversation"|"after_message_id"|"limit"|"keys_only"|"output_tokens"))) {
            return Err("after_message_id requires an exact conversation and cannot combine with other filters".into());
        }
        let conversation = conversation.ok_or("after_message_id requires an exact conversation")?;
        let conn = conn.ok_or("Transcript starting message not found in this conversation")?;
        if !present(conn)? { return Err("Transcript starting message not found in this conversation".into()); }
        let row_id: i64 = conn.prepare_cached("SELECT id FROM transcript_messages WHERE conversation=?1 AND message_id=?2")
            .map_err(err)?.query_row(params![conversation,anchor],|r|r.get(0)).optional().map_err(err)?
            .ok_or("Transcript starting message not found in this conversation")?;
        if !(1..=MAX_ID).contains(&row_id) { return Err("Invalid transcript starting message metadata".into()); }
        Some((row_id, browser_revision_ambiguity(conn, conversation, anchor)?))
    } else { None };
    if ["goal","terms","query"].iter().filter(|k|args.get(**k).is_some()).count()>1{return Err("Use one of goal, terms or query".into());}
    let terms=if let Some(v)=args.get("goal"){crate::context_goal::terms(v.as_str().ok_or("goal must be a string")?)?}
        else if let Some(v)=args.get("terms"){archive::parse_terms(v)?}
        else{Vec::new()};
    let literal=args.get("query").map(|v|v.as_str().ok_or("query must be a string")).transpose()?.map(str::to_lowercase);
    if literal.as_ref().is_some_and(|v|v.is_empty()||v.len()>128||v.contains('\0')){return Err("Transcript query must contain 1..128 UTF-8 bytes without NUL".into());}
    if conversation.is_none()&&terms.is_empty()&&literal.is_none(){return Err("Specify a conversation, goal, terms or literal query; no unfiltered transcript dump".into());}
    let limit=args.get("limit").map(|v|v.as_u64().filter(|n|(1..=64).contains(n)).ok_or("Transcript limit must be 1..64")).transpose()?.unwrap_or(8);
    let before=args.get("before_message").map(|v|v.as_i64().filter(|n|(1..=MAX_ID).contains(n)).ok_or("Invalid before_message cursor")).transpose()?.unwrap_or(MAX_ID+1);
    let boundary = forward.map_or(before, |(row_id, _)| row_id);
    let keys_only=args.get("keys_only").map(|v|v.as_bool().ok_or("keys_only must be boolean")).transpose()?.unwrap_or(true);
    let ranked=args.get("ranked").map(|v|v.as_bool().ok_or("ranked must be boolean")).transpose()?.unwrap_or(false);
    let coverage=args.get("coverage_ranked").map(|v|v.as_bool().ok_or("coverage_ranked must be boolean")).transpose()?.unwrap_or(false);
    let current_only=args.get("current_only").map(|v|v.as_bool().ok_or("current_only must be boolean")).transpose()?.unwrap_or(false);
    let concept_fallback=args.get("concept_fallback").map(|v|v.as_bool().ok_or("concept_fallback must be boolean")).transpose()?.unwrap_or(false);
    let stem_fallback=args.get("stem_fallback").map(|v|v.as_bool().ok_or("stem_fallback must be boolean")).transpose()?.unwrap_or(false);
    let alternate=conversation.is_some_and(|c|c.starts_with(ALTERNATE_PREFIX));
    if alternate&&(ranked||current_only||concept_fallback||stem_fallback){
        return Err("Alternate branches support exact-conversation browsing or literal queries, not project ranking".into());
    }
    if (current_only||concept_fallback||coverage||stem_fallback)&&!ranked{return Err("Current-only, coverage and fallback modes require ranked=true".into());}
    if ranked&&(terms.is_empty()||args.get("before_message").is_some()){
        return Err("Ranked transcript search requires goal or terms and no before_message cursor".into());
    }
    let ceiling=archive::page_budget(cfg);
    let mut text=String::from("{\"scope\":\"transcript\"");
    if let Some((_, ambiguous)) = forward {
        text.push_str(",\"order\":\"capture_order_ascending\"");
        if ambiguous { text.push_str(",\"anchor_browser_revision_order_unverified\":true"); }
    }
    if ranked{text.push_str(if coverage{",\"ranking\":\"coverage_bm25\""}else{",\"ranking\":\"bm25\""});}
    if args.get("goal").is_some(){text.push_str(",\"search_terms\":");text.push_str(&serde_json::to_string(&terms).map_err(err)?);}
    text.push_str(",\"messages\":[");
    let mut units=json_payload_bytes(&text);
    let mut count=0u64;
    let mut last=0i64;
    let mut last_after = String::new();
    let mut more=false;
    if let Some(conn)=conn{
        if present(conn)?{
            // Use the existing trigram index for long literal substrings,
            // but preserve the exact folded-body predicate and newest-first
            // cursor. Short strings and unindexed alternatives use a scan.
            let mut phrase=transcript_rank::fts_phrase(&terms," OR ");
            let columns="n.id,n.conversation,n.message_id,n.role,length(CAST(n.body AS BLOB)),n.captured_at,CASE WHEN ?5 THEN '' ELSE n.body END";
            // An OR against a nullable conversation parameter inhibits
            // SQLite's use of the (conversation,id DESC) index. Choose
            // the scoped statement when the conversation is known.
            let scope=if conversation.is_some(){"n.conversation=?2"}else{"?2 IS NULL AND n.conversation NOT GLOB 'export-alternates:*'"};
            let mut revisions=if current_only{policy::current_filter(conn)?}else{String::new()};
            if assistant_only{revisions.push_str(" AND n.role='assistant'");}
            let revisions=revisions.as_str();
            let mut alias_terms=Vec::new();
            let goal=args["goal"].as_str();
            let quoted_goal=goal.filter(|s|s.contains(['"','`']));
            if let Some(anchors)=(concept_fallback&&quoted_goal.is_none()).then(||policy::concept(&terms)).flatten(){
                let sql=format!("SELECT EXISTS(SELECT 1 FROM transcript_fts JOIN transcript_messages n ON n.id=transcript_fts.rowid WHERE transcript_fts MATCH ?1 AND {scope} AND n.id<?3{revisions})");
                let mut probe=conn.prepare_cached(&sql).map_err(err)?;
                let exact:bool=probe.query_row(params![phrase,conversation,before],|r|r.get(0)).map_err(err)?;
                if !exact{
                    let expanded=anchors.iter().map(|a|format!("\"{a}\"")).collect::<Vec<_>>().join(" AND ");
                    let found:bool=probe.query_row(params![expanded,conversation,before],|r|r.get(0)).map_err(err)?;
                    if found{
                        phrase=expanded;
                        alias_terms=anchors.iter().map(|a|(*a).to_owned()).collect();
                    }
                }
            }
            let mut coverage_matches=None;
            let (stem_ids,stem_status)=if stem_fallback&&alias_terms.is_empty()&&stem::suitable(&terms,goal){
                match stem::candidates(conn,&terms,conversation,scope,revisions,limit){
                    Ok((ids,dirty))=>(ids,dirty.then_some("pending_updates")),
                    // Preserve original transcript evidence when the
                    // optional derived word index cannot be searched.
                    Err(_)=>(None,Some("unavailable")),
                }
            }else{(None,None)};
            if let Some(status)=stem_status{
                text.truncate(text.len()-",\"messages\":[".len());
                text.push_str(&format!(",\"stem_status\":\"{status}\",\"messages\":["));
                units=json_payload_bytes(&text);
            }
            let stem_used=stem_ids.is_some();
            let indexed_literal = literal.as_ref()
                .filter(|s| !alternate && s.chars().take(3).count() == 3);
            let scoped_ids = if let (Some(chat), Some(needle)) = (conversation, indexed_literal) {
                scoped_literal_candidates(conn, chat, boundary, needle, (limit + 1) as usize)?
            } else {
                None
            };
            let scoped_literal = scoped_ids.is_some();
            let sql=if forward.is_some() {
                format!("SELECT {columns} FROM transcript_messages n
                    WHERE ?1='' AND n.conversation=?2 AND n.id>?3 ORDER BY n.id ASC LIMIT ?4")
            }else if let Some(ids)=scoped_ids.or(stem_ids){
                phrase=serde_json::to_string(&ids).map_err(err)?;
                format!("SELECT {columns} FROM json_each(?1) pool JOIN transcript_messages n ON n.id=pool.value ORDER BY pool.key")
            }else if coverage&&alias_terms.is_empty(){
                let result=transcript_rank::rank(conn,conversation,&terms,goal,revisions,limit)?;
                more=result.clipped;
                phrase=serde_json::to_string(&result.ids).map_err(err)?;
                coverage_matches=Some(result.matches);
                format!("SELECT {columns} FROM json_each(?1) pool JOIN transcript_messages n ON n.id=pool.value ORDER BY pool.key")
            }else if alternate&&!terms.is_empty(){
                phrase=serde_json::to_string(&terms).map_err(err)?;
                format!("SELECT {columns} FROM transcript_messages n WHERE {scope} AND n.id<?3
                    AND EXISTS(SELECT 1 FROM json_each(?1) WHERE instr(n.body_fold, value)>0)
                    ORDER BY n.id DESC LIMIT ?4")
            }else if !terms.is_empty(){
                let order=if ranked{"transcript_fts.rank ASC,n.id DESC"}else{"n.id DESC"};
                format!("SELECT {columns} FROM transcript_fts JOIN transcript_messages n ON n.id=transcript_fts.rowid WHERE transcript_fts MATCH ?1 AND {scope} AND n.id<?3{revisions} ORDER BY {order} LIMIT ?4")
            }else if let Some(needle)=indexed_literal{
                phrase=transcript_rank::fts_phrase(std::slice::from_ref(needle)," AND ");
                format!("SELECT {columns} FROM transcript_fts JOIN transcript_messages n ON n.id=transcript_fts.rowid
                    WHERE transcript_fts MATCH ?1 AND {scope} AND n.id<?3 AND instr(n.body_fold,?6)>0 ORDER BY n.id DESC LIMIT ?4")
            }else{
                let filter=if literal.is_some(){"instr(n.body_fold,?1)>0"}else{"?1=''"};
                format!("SELECT {columns} FROM transcript_messages n WHERE {filter} AND {scope} AND n.id<?3 ORDER BY n.id DESC LIMIT ?4")
            };
            let mut stmt=conn.prepare_cached(&sql).map_err(err)?;
            let evidence = (coverage_matches.is_some() && !keys_only && terms.len() > 1)
                .then(|| transcript_rank::EvidenceWindows::new(&terms, goal))
                .transpose()?;
            let mut result=if indexed_literal.is_some()&&!scoped_literal{
                stmt.query(params![phrase,conversation,boundary,limit+1,keys_only,literal]).map_err(err)?
            }else{
                stmt.query(params![if terms.is_empty()&&!scoped_literal{literal.as_deref().unwrap_or("")}else{&phrase},conversation,boundary,limit+1,keys_only]).map_err(err)?
            };
            while let Some(row)=result.next().map_err(err)?{
                if count==limit{more=true;break;}
                let id:i64=row.get(0).map_err(err)?;
                let conversation:String=row.get(1).map_err(err)?;
                let message_id:String=row.get(2).map_err(err)?;
                let role:String=row.get(3).map_err(err)?;
                let bytes:u64=row.get(4).map_err(err)?;
                let time:String=row.get(5).map_err(err)?;
                label(&conversation)?;label(&message_id)?;
                if !(1..=MAX_ID).contains(&id)||bytes>text_limit(&conversation) as u64||time.len()>128||!matches!(role.as_str(),"user"|"assistant"){return Err("Invalid transcript metadata".into());}
                let mut item=json!({"id":id,"conversation":conversation,"message_id":message_id,"role":role,"bytes":bytes,"captured_at":time});
                if browser_revision_ambiguity(conn,&conversation,&message_id)?{
                    item["browser_revision_order_unverified"]=json!(true);
                }
                if !alias_terms.is_empty(){item["match_kind"]=json!("concept_fallback");}
                if stem_used{item["match_kind"]=json!("word_stem");}
                let matched_terms = coverage_matches.as_ref().and_then(|m|m.get(&id));
                if let Some(matches)=matched_terms{item["matched_terms"]=json!(matches);}
                let mut evidence_span=None;
                let body=if !keys_only{
                    let body=row.get_ref(6).map_err(err)?.as_str().map_err(err)?;
                    if body.len()!=bytes as usize||body.contains('\0'){return Err("Invalid stored transcript text".into());}
                    let excerpt_terms=if alias_terms.is_empty(){&terms}else{&alias_terms};
                    let joint = evidence.as_ref().filter(|_| matched_terms.is_some_and(|&n| n > 1))
                        .and_then(|windows| windows.best_span_ranked(body, EXCERPT_BYTES,matched_terms.copied()));
                    evidence_span=joint.or_else(||excerpt_span(body,excerpt_terms,literal.as_deref(),quoted_goal));
                    let (part,offset,matched)=bounded_excerpt(body,evidence_span);
                    item["excerpt"]=json!(part);
                    item["excerpt_offset"]=json!(offset);
                    item["excerpt_complete"]=json!(offset==0&&part.len()==body.len());
                    item["excerpt_contains_literal"]=json!(matched);
                    body
                }else{""};
                let mut entry=item.to_string();
                let mut extra=json_payload_bytes(&entry)+u64::from(count>0);
                // label() already restricts cursor IDs to JSON-safe ASCII.
                let footer=if forward.is_some(){format!("],\"next_after_message_id\":\"{message_id}\"}}")}
                    else{format!("],\"next_before_message\":{}}}",id)};
                let reserve=if ranked{json_payload_bytes("],\"next_before_message\":null,\"more_matches\":false}")}
                    else if forward.is_some(){json_payload_bytes(&footer).max(json_payload_bytes("],\"next_after_message_id\":null}"))}
                    else{json_payload_bytes(&footer).max(json_payload_bytes("],\"next_before_message\":null}"))};
                // A first matching record can exceed its page budget merely
                // because the surrounding text needs JSON escaping. Try a
                // bounded set of smaller original-text windows, never drop
                // any part of the selected matching span to force a fit.
                if count==0&&units.saturating_add(extra).saturating_add(reserve)>ceiling{
                    let span = evidence_span.filter(|(a,b)|b>a&&b-a<=EXCERPT_BYTES);
                    if let Some(required)=span.map(|(a,b)|b-a).or_else(|| (forward.is_some()&&!keys_only).then_some(1)){
                        for width in [128,64,32,required]{
                            if width<required||width>=EXCERPT_BYTES{continue;}
                            let (part,offset,matched)=excerpt_with_width(body,span,width);
                            if span.is_some()&&!matched || part.is_empty() && !body.is_empty(){continue;}
                            item["excerpt"]=json!(part);
                            item["excerpt_offset"]=json!(offset);
                            item["excerpt_complete"]=json!(offset==0&&part.len()==body.len());
                            item["excerpt_contains_literal"]=json!(matched);
                            entry=item.to_string();
                            extra=json_payload_bytes(&entry);
                            if units.saturating_add(extra).saturating_add(reserve)<=ceiling{break;}
                        }
                    }
                }
                if units.saturating_add(extra).saturating_add(reserve)>ceiling{
                    if count==0{return Err("Transcript record exceeds output budget; use keys_only or a larger permitted budget".into());}
                    more=true;break;
                }
                if count>0{text.push(',');}
                text.push_str(&entry);units+=extra;count+=1;last=id;
                if forward.is_some(){last_after=message_id;}
            }
        }
    }
    if forward.is_some(){
        let next=if more{format!("\"{last_after}\"")}else{"null".into()};
        text.push_str(&format!("],\"next_after_message_id\":{next}}}"));
    }else if ranked{text.push_str(&format!("],\"next_before_message\":null,\"more_matches\":{more}}}"));}
    else{text.push_str(&format!("],\"next_before_message\":{}}}",if more{last.to_string()}else{"null".into()}));}
    if json_payload_bytes(&text)>ceiling{return Err("Transcript page exceeds output budget".into());}
    Ok((text,more))
}

#[cfg(test)]
mod tests{
    use super::*;
    pub(super) fn fixture()->(tempfile::TempDir,AppConfig){
        let root=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
        cfg.memory.transcripts_enabled=Some(true);
        (root,cfg)
    }
    fn message(id:&str,role:&str,text:&str)->Message{
        Message{message_id:id.into(),role:role.into(),text:text.into()}
    }
    #[test]
    fn memory_health_reports_policy_and_counts_without_bodies(){
        let (_root,mut cfg)=fixture();
        let empty=memory_health(&cfg,true).unwrap();
        assert_eq!(empty["transcript_records"],0);
        assert_eq!(empty["archive"]["exists"],false);
        assert_eq!(empty["database_bytes"],0);
        assert_eq!(empty["over_quota"],false);
        assert_eq!(empty["browser_message_ids"],0);
        import(&cfg,"web-visible:fixture",&[message("m1","user","private fixture body"),message("m2","assistant","reply")],"now").unwrap();
        import(&cfg,"host:fixture",&[message("m3","user","another private body")],"now").unwrap();
        let report=memory_health(&cfg,true).unwrap();
        assert_eq!(report["transcript_records"],3);
        assert_eq!(report["conversations"],2);
        assert_eq!(report["browser_records"],2);
        assert_eq!(report["browser_conversations"],1);
        assert_eq!(report["browser_message_ids"],0);
        assert_eq!(report["browser_unrecognized_records"],2);
        assert!(report["database_bytes"].as_u64().unwrap()>0);
        assert!(report["reusable_page_bytes"].as_u64().unwrap()<=report["database_bytes"].as_u64().unwrap());
        assert_eq!(report["host_completeness_verified"],false);
        assert!(!report.to_string().contains("private fixture body"));
        cfg.memory.transcripts_enabled=None;
        let disabled=memory_health(&cfg,true).unwrap();
        assert_eq!(disabled["recall_allowed"],false);
        assert!(disabled["transcript_records"].is_null());
        assert_eq!(disabled["archive_recall_allowed"],true);
        assert_eq!(disabled["database_bytes"],report["database_bytes"]);
        assert!(disabled["browser_message_ids"].is_null());
        assert_eq!(disabled["archive"]["exists"],true);
    }
    #[test]
    fn memory_health_reports_working_and_archive_capacity_independently(){
        let (_root,mut cfg)=fixture();
        cfg.memory.transcripts_enabled=None;
        let empty=memory_health(&cfg,true).unwrap();
        assert_eq!(empty["working"]["payload_bytes"],0);
        assert_eq!(empty["working"]["recoverable_notes"],0);
        assert_eq!(empty["archive_recall_allowed"],true);
        assert_eq!(empty["database_bytes"],0);
        assert!(!crate::memory::memory_path(&cfg).exists());
        let key="working-fixture";
        let value="private synthetic 🧪 note";
        assert!(crate::memory::remember(&cfg,key,value,"now").ok);
        assert!(crate::memory::save_handoff(&cfg,"private handoff fixture","now").ok);
        archive::remember(&cfg,"archive-fixture","private archive fixture","now").unwrap();
        let report=memory_health(&cfg,true).unwrap();
        assert_eq!(report["working"]["payload_bytes"],key.len()+value.len());
        assert_eq!(report["working"]["recoverable_notes"],1);
        assert_eq!(report["working"]["quota_bytes"],crate::memory::memory_max_bytes(&cfg));
        assert_eq!(report["working"]["has_handoff"],true);
        assert_eq!(report["recall_allowed"],false);
        assert!(report["database_bytes"].as_u64().unwrap()>0);
        assert!(report["transcript_records"].is_null());
        for body in [value,"private handoff fixture","private archive fixture"] {
            assert!(!report.to_string().contains(body));
        }
        cfg.memory.archive_mib=Some(0);
        let no_archive=memory_health(&cfg,true).unwrap();
        assert_eq!(no_archive["archive_recall_allowed"],false);
        assert!(no_archive["database_bytes"].is_null());
        assert_eq!(no_archive["working"]["recoverable_notes"],1);
        cfg.memory.enabled=Some(false);
        let disabled=memory_health(&cfg,true).unwrap();
        assert!(disabled["working"]["payload_bytes"].is_null());
        assert!(disabled["working"]["recoverable_notes"].is_null());
        assert!(disabled["working"]["has_handoff"].is_null());
        cfg.memory.enabled=Some(true);
        std::fs::write(crate::memory::memory_path(&cfg),"invalid fixture").unwrap();
        let corrupt=memory_health(&cfg,true).unwrap();
        assert!(corrupt["working"]["payload_bytes"].is_null());
        assert!(corrupt["working"]["recoverable_notes"].is_null());
    }
    #[test]
    fn memory_health_archive_only_matches_full_archive_metadata(){
        let (_root,mut cfg)=fixture();
        assert!(crate::memory::remember(&cfg,"working-fixture","private synthetic note","now").ok);
        import(&cfg,"web-visible:fixture",&[message("m1","user","private synthetic transcript")],"now").unwrap();
        for (memory,transcripts,quota) in [(true,true,64),(true,false,64),(true,false,0),(false,true,64)] {
            cfg.memory.enabled=Some(memory);
            cfg.memory.transcripts_enabled=Some(transcripts);
            cfg.memory.archive_mib=Some(quota);
            let mut full=memory_health(&cfg,true).unwrap();
            let working=full.as_object_mut().unwrap().remove("working").unwrap();
            assert_eq!(working["recoverable_notes"],if memory{json!(1)}else{Value::Null});
            let scoped=memory_health(&cfg,false).unwrap();
            assert_eq!(scoped,full);
            assert!(scoped.get("working").is_none());
        }
    }
    #[test]
    fn web_capture_status_counts_revisions_not_host_completeness(){
        let (_root,cfg)=fixture();
        let conversation="web-visible:01234567-89ab-cdef-0123-456789abcdef";
        let empty=capture_status(&cfg,conversation).unwrap();
        assert_eq!(empty["web_visible"]["observed_message_ids"],0);
        assert_eq!(empty["web_visible"]["host_completeness_verified"],false);
        let first="abcdef01-2345-6789-abcd-ef0123456789";
        let second="01234567-89ab-cdef-0123-456789abcdef";
        let records=[
            message(&format!("{first}-{}","a".repeat(64)),"user","first"),
            message(&format!("{first}-{}","b".repeat(64)),"user","edited"),
            message(&format!("{second}-{}","c".repeat(64)),"assistant","reply"),
            message("other-import","assistant","unrecognized"),
        ];
        import(&cfg,conversation,&records[..3],"now").unwrap();
        let clean=capture_status(&cfg,conversation).unwrap();
        assert_eq!(clean["messages"],3);
        assert_eq!(clean["hook_prompt_turns"],0);
        assert_eq!(clean["hook_reply_turns"],0);
        assert_eq!(clean["hook_paired_turns"],0);
        import(&cfg,conversation,&records,"now").unwrap();
        import(&cfg,conversation,&records,"now").unwrap();
        let status=capture_status(&cfg,conversation).unwrap();
        assert_eq!(status["messages"],4);
        assert_eq!(status["coverage"],"observed_rendered_text_only");
        assert_eq!(status["web_visible"]["observed_message_ids"],2);
        assert_eq!(status["web_visible"]["stored_revision_records"],3);
        assert_eq!(status["web_visible"]["message_ids_with_multiple_revisions"],1);
        assert_eq!(status["web_visible"]["unrecognized_records"],1);
        assert_eq!(status["web_visible"]["host_completeness_verified"],false);
        assert!(status["web_visible"]["host_message_total"].is_null());
        assert!(!status.to_string().contains("edited"));
        let health=memory_health(&cfg,true).unwrap();
        assert_eq!(health["browser_message_ids"],2);
        assert_eq!(health["browser_edited_ids"],1);
        assert_eq!(health["browser_unrecognized_records"],1);
        // Source UUIDs are scoped by conversation, not globally.
        import(&cfg,"web-visible:another",&records[..1],"now").unwrap();
        let health=memory_health(&cfg,true).unwrap();
        assert_eq!(health["browser_message_ids"],3);
        assert_eq!(health["browser_edited_ids"],1);
        assert_eq!(health["browser_records"],5);
        let (text,_)=recall(&cfg,&json!({"scope":"transcript","conversation":conversation,"limit":8,"keys_only":false})).unwrap();
        let result:Value=serde_json::from_str(&text).unwrap();
        let rows=result["messages"].as_array().unwrap();
        assert_eq!(rows.len(),4);
        for row in rows{
            let is_multiple=row["message_id"].as_str().unwrap().starts_with(first);
            assert_eq!(row["browser_revision_order_unverified"].as_bool(),is_multiple.then_some(true));
        }
    }
    #[test]
    fn web_capture_status_preserves_unrecognized_hook_counts(){
        let (_root,cfg)=fixture();
        let conversation="web-visible:mixed";
        let turn="a".repeat(32);
        let records=[
            message(&format!("hook:{turn}:u:{}","b".repeat(64)),"user","prompt"),
            message(&format!("hook:{turn}:a:{}","c".repeat(64)),"assistant","reply"),
        ];
        import(&cfg,conversation,&records,"now").unwrap();
        let status=capture_status(&cfg,conversation).unwrap();
        assert_eq!(status["messages"],2);
        assert_eq!(status["web_visible"]["unrecognized_records"],2);
        assert_eq!(status["hook_prompt_turns"],1);
        assert_eq!(status["hook_reply_turns"],1);
        assert_eq!(status["hook_paired_turns"],1);
    }
    fn frame(sequence:i64,id:&str,text:&str)->String{
        format!("{}\n",json!({"sequence":sequence,"messages":[{"message_id":id,"role":"user","text":text}]}))
    }
    fn stream(cfg:&AppConfig,conversation:&str,source:&str)->(R<()>,Vec<Value>){
        let mut output=Vec::new();
        let result=capture_stream(cfg,conversation,std::io::Cursor::new(source.as_bytes()),&mut output);
        let receipts=std::str::from_utf8(&output).unwrap().lines().map(|line|serde_json::from_str(line).unwrap()).collect();
        (result,receipts)
    }
    #[test]
    fn stream_replay_gap_conflict_and_delete_are_transactional(){
        let(_root,cfg)=fixture();
        assert_eq!(capture_status(&cfg,"chat").unwrap()["committed_through"],0);
        assert!(!crate::memory::memory_dir(&cfg).exists());
        let f1=frame(1,"a","first");
        let f2=frame(2,"b","second 🚀");
        let f3=frame(3,"c","third");
        let (result,receipts)=stream(&cfg,"chat",&format!("{f1}{f3}"));
        assert!(result.unwrap_err().contains("expected 2"));
        assert_eq!(receipts.len(),1);
        assert_eq!(receipts[0]["committed_through"],1);
        let (result,replay)=stream(&cfg,"chat",&format!("  {}{f2}",f1.trim_end().to_owned()+"\n"));
        result.unwrap();
        assert_eq!(replay[0]["digest"],receipts[0]["digest"]);
        assert_eq!(replay[0]["replayed"],true);
        assert_eq!(replay[1]["committed_through"],2);
        let (result,out)=stream(&cfg,"chat",&frame(1,"a","changed"));
        assert!(result.unwrap_err().contains("replay conflict"));assert!(out.is_empty());
        let bad=format!("{}\n",json!({"sequence":3,"messages":[{"message_id":"c","role":"user","text":"third"},{"message_id":"a","role":"user","text":"changed"}]}));
        assert!(stream(&cfg,"chat",&bad).0.is_err());
        assert_eq!(capture_status(&cfg,"chat").unwrap()["messages"],2);
        assert_eq!(capture_status(&cfg,"chat").unwrap()["committed_through"],2);
        assert!(stream(&cfg,"chat",f3.trim_end()).0.unwrap_err().contains("Incomplete"));
        assert_eq!(capture_status(&cfg,"chat").unwrap()["committed_through"],2);
        stream(&cfg,"chat",&f3).0.unwrap();
        assert_eq!(capture_status(&cfg,"chat").unwrap()["submitted_records"],3);
        assert_eq!(read(&cfg,json!({"conversation":"chat","message_id":"b"}))["value"],"second 🚀");
        assert_eq!(delete(&cfg,"chat").unwrap()["deleted"],3);
        assert_eq!(capture_status(&cfg,"chat").unwrap()["committed_through"],0);
        assert!(stream(&cfg,"chat",&f3).0.is_err());
        stream(&cfg,"chat",&f1).0.unwrap();
        // Model deletion by an earlier archive writer (ordinary SQL
        // trigger resets receipts even though that writer knows no ledger).
        let conn=archive::open(&cfg,true).unwrap().unwrap();
        conn.execute("DELETE FROM transcript_messages WHERE conversation='chat'",[]).unwrap();
        assert_eq!(capture_status(&cfg,"chat").unwrap()["committed_batches"],0);
    }
    #[test]
    fn archive_audit_checks_complete_frame_digest_and_reports_legacy_missing_order(){
        let(_root,cfg)=fixture();
        let f=frame(1,"m","original frame body");
        stream(&cfg,"chat",&f).0.unwrap();
        let r=super::audit::verify(&cfg).unwrap();
        assert_eq!(r["verified_capture_frames"],1);
        let c=archive::open(&cfg,true).unwrap().unwrap();
        c.execute("DELETE FROM transcript_capture_order",[]).unwrap();
        let r=super::audit::verify(&cfg).unwrap();
        assert_eq!(r["verified_capture_frames"],0);
        assert_eq!(r["incomplete_membership_frames"],1);
        stream(&cfg,"chat",&f).0.unwrap();
        c.execute("UPDATE transcript_capture_batches SET digest=?1",["0".repeat(64)]).unwrap();
        assert!(super::audit::verify(&cfg).unwrap_err().contains("frame digest mismatch"));
    }
    #[test]
    fn archive_audit_detects_missing_index_and_fold_corruption_without_repair(){
        let(_root,cfg)=fixture();
        assert_eq!(super::audit::verify(&cfg).unwrap()["exists"],false);
        assert!(!crate::memory::memory_dir(&cfg).exists());
        let m=message("m","assistant","Exact ÉTÉ renderer evidence");
        import(&cfg,"chat",std::slice::from_ref(&m),"now").unwrap();
        let result=super::audit::verify(&cfg).unwrap();
        assert_eq!(result["transcript_fts"],"content_checked");
        let conn=archive::open(&cfg,true).unwrap().unwrap();
        conn.execute("INSERT INTO transcript_fts(transcript_fts,rowid,body_fold) VALUES('delete',1,?1)",[m.text.to_lowercase()]).unwrap();
        assert!(super::audit::verify(&cfg).is_err());
        conn.execute("INSERT INTO transcript_fts(rowid,body_fold) VALUES(1,?1)",[m.text.to_lowercase()]).unwrap();
        conn.execute("UPDATE transcript_messages SET body='different' WHERE id=1",[]).unwrap();
        assert!(super::audit::verify(&cfg).is_err());
        conn.execute("UPDATE transcript_messages SET body=?1 WHERE id=1",[&m.text]).unwrap();
        import(&cfg,"export-alternates:chat",&[message("alt","user","unindexed alternate")],"now").unwrap();
        assert_eq!(super::audit::verify(&cfg).unwrap()["transcript_fts"],"internal_only_alternates_present");
    }
    #[test]
    fn source_revisions_preserve_exact_variants_deduplicate_and_exclude_disputed_current_evidence(){
        let(_root,cfg)=fixture();
        let conversation="codex-items:revision-fixture";
        let original=message("m","assistant","renderer CFX-173 old confirmed value");
        import(&cfg,conversation,std::slice::from_ref(&original),"now").unwrap();
        let revised=message("m","assistant","renderer CFX-173 new value é 🚀");
        let other=message("n","assistant","renderer independent evidence");
        let mut conn=archive::open(&cfg,true).unwrap().unwrap();
        let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        assert_eq!(insert_observations(&tx,conversation,&[revised,other],"later",true).unwrap(),(1,1));
        tx.commit().unwrap();
        let revised=message("m","assistant","renderer CFX-173 new value é 🚀");
        let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        assert_eq!(insert_observations(&tx,conversation,std::slice::from_ref(&revised),"again",true).unwrap(),(0,0));
        tx.commit().unwrap();
        assert!(import(&cfg,conversation,std::slice::from_ref(&revised),"again").is_err());
        assert_eq!(source_revisions::disputed(&conn,conversation).unwrap(),1);
        drop(conn);
        let history=read(&cfg,json!({"conversation":conversation,"goal":"CFX-173","ranked":true,"coverage_ranked":true}));
        assert_eq!(history["messages"].as_array().unwrap().len(),1);
        let current=read(&cfg,json!({"conversation":conversation,"goal":"CFX-173","ranked":true,"coverage_ranked":true,"current_only":true}));
        assert_eq!(current["messages"],json!([]));
        let listed=source_revisions::inspect(&cfg,conversation,0,1,None).unwrap();
        let id=listed["revisions"][0]["revision_id"].as_i64().unwrap();
        assert!(listed["revisions"][0].get("body").is_none());
        let exact=source_revisions::inspect(&cfg,conversation,0,1,Some(id)).unwrap();
        assert_eq!(exact["body"],revised.text);
        assert_eq!(super::audit::verify(&cfg).unwrap()["verified_source_revisions"],1);
        let conn=archive::open(&cfg,true).unwrap().unwrap();
        conn.execute("UPDATE transcript_source_revisions SET body='tampered revision' WHERE id=?1",[id]).unwrap();
        assert!(super::audit::verify(&cfg).unwrap_err().contains("source revision integrity mismatch"));
        conn.execute("UPDATE transcript_source_revisions SET body=?1 WHERE id=?2",params![revised.text,id]).unwrap();
        drop(conn);
        assert!(source_revisions::inspect(&cfg,"codex-items:other",0,1,Some(id)).is_err());
        assert_eq!(read(&cfg,json!({"conversation":conversation,"message_id":"m"}))["value"],original.text);
        assert_eq!(delete(&cfg,conversation).unwrap()["deleted"],2);
        assert_eq!(source_revisions::inspect(&cfg,conversation,0,1,None).unwrap()["revisions"],json!([]));
    }
    #[test]
    fn replay_rejects_extra_order_membership_and_restores_missing_membership(){
        let(_root,cfg)=fixture();
        let first=frame(1,"one","committed");
        stream(&cfg,"chat",&first).0.unwrap();
        let conn=archive::open(&cfg,true).unwrap().unwrap();
        conn.execute("INSERT INTO transcript_capture_order VALUES('chat',1,1,'one')",[]).unwrap();
        assert!(stream(&cfg,"chat",&first).0.is_err());
        conn.execute("DELETE FROM transcript_capture_order WHERE conversation='chat'",[]).unwrap();
        assert!(stream(&cfg,"chat",&first).0.is_ok());
        assert_eq!(capture_status(&cfg,"chat").unwrap()["ordered_records"],1);
    }
    #[test]
    fn capture_acknowledgment_lost_after_commit_can_be_replayed(){
        struct Broken;
        impl Write for Broken{
            fn write(&mut self,_:&[u8])->std::io::Result<usize>{Err(std::io::ErrorKind::BrokenPipe.into())}
            fn flush(&mut self)->std::io::Result<()>{Ok(())}
        }
        let(_root,cfg)=fixture();
        let first=frame(1,"one","committed before reply");
        assert!(capture_stream(&cfg,"chat",std::io::Cursor::new(first.as_bytes()),Broken).is_err());
        let (result,receipts)=stream(&cfg,"chat",&first);
        result.unwrap();
        assert_eq!(receipts[0]["replayed"],true);
        assert_eq!(capture_status(&cfg,"chat").unwrap()["messages"],1);
        assert_eq!(capture_status(&cfg,"chat").unwrap()["committed_through"],1);
    }
    #[test]
    fn stream_rejects_oversized_frames_and_unapproved_projects(){
        let(root,mut cfg)=fixture();
        cfg.memory.transcripts_enabled=Some(false);
        assert!(stream(&cfg,"chat",&frame(1,"a","denied")).0.is_err());
        assert!(!crate::memory::memory_dir(&cfg).exists());
        cfg.memory.transcripts_enabled=Some(true);
        let huge=format!("{}\n"," ".repeat(MAX_FRAME));
        assert!(stream(&cfg,"chat",&huge).0.unwrap_err().contains("exceeds"));
        assert!(!crate::memory::memory_dir(&cfg).exists());
        let first=frame(1,"a","retained");
        stream(&cfg,"chat",&first).0.unwrap();
        let other=root.path().join("other");std::fs::create_dir(&other).unwrap();
        let mut isolated=cfg.clone();isolated.work_dir=other;
        assert_eq!(capture_status(&isolated,"chat").unwrap()["committed_through"],0);
        assert!(stream(&isolated,"chat",&frame(2,"b","no gap")).0.is_err());
        assert_eq!(capture_status(&cfg,"chat").unwrap()["messages"],1);
    }
    #[test]
    fn codex_hooks_capture_visible_text_once_and_report_partial_turns(){
        let(root,mut cfg)=fixture();
        let mut event=json!({"session_id":"s1","turn_id":"t1","cwd":root.path(),"hook_event_name":"UserPromptSubmit",
            "prompt":"user source text","transcript_path":"/do/not/open/secret.jsonl","other_field":"not captured"});
        let run=|cfg:&AppConfig,event:&Value|codex_hook(cfg,&serde_json::to_vec(event).unwrap());
        run(&cfg,&event).unwrap();run(&cfg,&event).unwrap();
        let status=capture_status(&cfg,"codex-hook:s1").unwrap();
        assert_eq!(status["messages"],1);assert_eq!(status["hook_prompt_turns"],1);assert_eq!(status["hook_paired_turns"],0);
        event["hook_event_name"]=json!("Stop");event["last_assistant_message"]=json!("assistant source text");
        run(&cfg,&event).unwrap();run(&cfg,&event).unwrap();
        event["last_assistant_message"]=json!("revised answer");run(&cfg,&event).unwrap();
        assert_eq!(capture_status(&cfg,"codex-hook:s1").unwrap()["hook_paired_turns"],1);
        event["turn_id"]=json!("t2");event["last_assistant_message"]=Value::Null;
        assert!(run(&cfg,&event).is_err());
        event["hook_event_name"]=json!("SubagentStop");assert!(run(&cfg,&event).is_err());
        event["hook_event_name"]=json!("UserPromptSubmit");
        let other=root.path().join("other");std::fs::create_dir(&other).unwrap();
        event["cwd"]=json!(other);assert!(run(&cfg,&event).unwrap_err().contains("authorized project"));
        event["cwd"]=json!(root.path());cfg.memory.transcripts_enabled=Some(false);
        assert!(run(&cfg,&event).is_err());cfg.memory.transcripts_enabled=Some(true);
        assert_eq!(capture_status(&cfg,"codex-hook:s1").unwrap()["messages"],3);
        assert_eq!(read(&cfg,json!({"query":"not captured"}))["messages"],json!([]));
        assert_eq!(read(&cfg,json!({"query":"secret.jsonl"}))["messages"],json!([]));
        assert_eq!(read(&cfg,json!({"query":"revised answer"}))["messages"].as_array().unwrap().len(),1);
        let remote_status=read(&cfg,json!({"conversation":"codex-hook:s1","capture_status":true}));
        assert_eq!(remote_status["hook_paired_turns"],1);
        assert!(recall(&cfg,&json!({"conversation":"codex-hook:s1","capture_status":true,"query":"source"})).is_err());
    }
    #[test]
    fn codex_completed_items_capture_selected_thread_and_replay_without_deltas(){
        let(_root,cfg)=fixture();
        let item=|thread:&str,id:&str,kind:&str,fields:Value|{
            let mut item=json!({"id":id,"type":kind});
            item.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
            json!({"method":"item/completed","params":{"threadId":thread,"turnId":"t1","item":item}})
        };
        let user=item("selected","u1","userMessage",json!({"content":[{"type":"text","text":"user prompt"},{"type":"localImage","path":"/private/image.png"},{"type":"text","text":"more text"}]}));
        let comment=item("selected","a1","agentMessage",json!({"phase":"commentary","text":"visible progress"}));
        let final_item=item("selected","a2","agentMessage",json!({"phase":"final_answer","text":"visible final 🚀"}));
        let unrelated=item("different","a2","agentMessage",json!({"text":"foreign thread"}));
        let reasoning=item("selected","r1","reasoning",json!({"content":["hidden reasoning fixture"]}));
        let delta=json!({"method":"item/agentMessage/delta","params":{"threadId":"selected","delta":"incomplete delta"}});
        let source=[&user,&comment,&final_item,&unrelated,&reasoning,&delta,&final_item]
            .iter().map(|event|format!("{event}\n")).collect::<String>();
        let mut output=Vec::new();
        capture_codex(&cfg,"selected",std::io::Cursor::new(source.as_bytes()),&mut output).unwrap();
        let receipts=std::str::from_utf8(&output).unwrap().lines().map(|line|serde_json::from_str::<Value>(line).unwrap()).collect::<Vec<_>>();
        assert_eq!(receipts.len(),7);
        assert_eq!(receipts[0]["inserted"],2);assert_eq!(receipts[0]["skipped_nontext_parts"],1);
        assert_eq!(receipts[3]["ignored"],true);assert_eq!(receipts[4]["ignored"],true);assert_eq!(receipts[5]["ignored"],true);
        assert_eq!(receipts[6]["unchanged"],1);
        assert_eq!(capture_status(&cfg,"codex-items:selected").unwrap()["messages"],4);
        for excluded in ["private/image","foreign thread","hidden reasoning","incomplete delta"]{
            assert_eq!(read(&cfg,json!({"query":excluded}))["messages"],json!([]));
        }
        let changed=item("selected","a2","agentMessage",json!({"text":"different final"}));
        assert!(capture_codex(&cfg,"selected",std::io::Cursor::new(format!("{changed}\n")),std::io::sink()).is_err());
        assert_eq!(capture_status(&cfg,"codex-items:selected").unwrap()["messages"],4);
        assert!(capture_codex(&cfg,"selected",std::io::Cursor::new(format!("{final_item}")),std::io::sink()).is_err());
    }
    fn read(cfg:&AppConfig,args:Value)->Value{
        serde_json::from_str(&recall(cfg,&args).unwrap().0).unwrap()
    }
    #[test]
    fn tight_budget_keeps_exact_evidence_when_full_excerpt_does_not_fit(){
        let(_root,mut cfg)=fixture();
        let chat="web-visible:01234567-89ab-cdef-0123-456789abcdef";
        let id="abcdef01-2345-6789-abcd-ef0123456789-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let body=format!("{} QZ-096 {}", "\\".repeat(400), "\\".repeat(400));
        import(&cfg,chat,&[message(id,"assistant",&body)],"now").unwrap();
        cfg.output.max_tool_output_tokens=Some(160);
        let (page,_)=recall(&cfg,&json!({"terms":["qz-096"],"keys_only":false,"limit":1})).unwrap();
        assert!(json_payload_bytes(&page)<=archive::page_budget(&cfg));
        let result:Value=serde_json::from_str(&page).unwrap();
        let row=&result["messages"][0];
        assert_eq!(row["message_id"],id);
        assert_eq!(row["excerpt_contains_literal"],true);
        let part=row["excerpt"].as_str().unwrap();
        let offset=row["excerpt_offset"].as_u64().unwrap() as usize;
        assert!(part.contains("QZ-096"));
        assert_eq!(&body[offset..offset+part.len()],part);
    }
    #[test]
    fn excerpts_prioritize_specific_terms_and_map_unicode_to_original_bytes(){
        let body=format!("renderer {}ÉTÉ shader ABI offset 0x1234 confirmed","generic ".repeat(80));
        let terms=vec!["renderer".to_owned(),"été shader abi offset 0x1234".to_owned()];
        let(part,offset,matched)=excerpt(&body,&terms,None);
        assert!(matched);
        assert!(part.contains("ÉTÉ shader ABI offset 0x1234"));
        assert_eq!(&body[offset..offset+part.len()],part);
        let body=format!("{}İSTANBUL final","prefix ".repeat(80));
        let(part,offset,matched)=excerpt(&body,&[],Some("i\u{307}stanbul"));
        assert!(matched&&part.contains("İSTANBUL"));
        assert_eq!(&body[offset..offset+part.len()],part);
        let body=format!("{}ΟΣ final","prefix ".repeat(80));
        let(part,_,matched)=excerpt(&body,&[],Some("ος"));
        assert!(matched&&part.contains("ΟΣ"));
    }
    #[test]
    fn batch_export_is_selected_atomic_idempotent_and_reports_empty_chats(){
        let(_root,cfg)=fixture();
        let chat=|id:&str,alias:&str,text:&str|json!({"id":id,"conversation_id":alias,"current_node":"node",
            "mapping":{"node":{"parent":null,"message":{"author":{"role":"user"},
                "content":{"content_type":"text","parts":[text]}}}}});
        let a=chat("a","alias-a","first");
        let b=chat("b","b","second");
        let empty=json!({"id":"empty","current_node":"root","mapping":{"root":{"parent":null,"message":null}}});
        let data=serde_json::to_vec(&json!([a,b,empty])).unwrap();
        let selected=vec!["a".to_owned(),"empty".to_owned()];
        let receipt=import_export(&cfg,&data,&selected,false).unwrap();
        assert_eq!(receipt["inserted"],1);
        assert_eq!(receipt["conversations"][1]["source_records"],0);
        assert_eq!(read(&cfg,json!({"conversation":"b"}))["messages"],json!([]));
        let all=import_export(&cfg,&data,&[],true).unwrap();
        assert_eq!(all["inserted"],1);assert_eq!(all["unchanged"],1);
        assert_eq!(import_export(&cfg,&data,&[],true).unwrap()["unchanged"],2);
        assert!(import_export(&cfg,&data,&["a".into(),"alias-a".into()],false).is_err());
        assert!(import_export(&cfg,&data,&["a".into(),"missing".into()],false).is_err());
        let conflict=serde_json::to_vec(&json!([chat("new","new","new text"),chat("a","a","changed")])).unwrap();
        assert!(import_export(&cfg,&conflict,&[],true).is_err());
        assert_eq!(read(&cfg,json!({"conversation":"new"}))["messages"],json!([]));
        let ambiguous=serde_json::to_vec(&json!([chat("new","a","one"),chat("a","other","two")])).unwrap();
        assert!(import_export(&cfg,&ambiguous,&["a".into()],false).is_err());
        let broken=serde_json::to_vec(&json!([chat("new","new","new text"),{"id":"broken"}])).unwrap();
        assert!(import_export(&cfg,&broken,&[],true).is_err());
        assert_eq!(read(&cfg,json!({"conversation":"new"}))["messages"],json!([]));
        let mut disabled=cfg.clone();disabled.memory.transcripts_enabled=Some(false);
        assert!(import_export(&disabled,&data,&[],true).is_err());
    }
    #[test]
    fn export_identity_scan_resolves_escaped_aliases_without_importing_other_records(){
        let(_root,cfg)=fixture();
        let data=br#"[{"id":17,"mapping":{"unselected":{"invalid":"schema"}}},null,
            {"id":"opaque","conversation_id":"chat\u002da","current_node":"m",
            "mapping":{"m":{"parent":null,"message":{"author":{"role":"assistant"},
            "content":{"content_type":"text","parts":["original \u00e9"]}}}}}]"#;
        let (messages,_)=chatgpt(data,"chat-a").unwrap();
        assert_eq!(messages[0].text,"original é");
        assert_eq!(import_export(&cfg,data,&["chat-a".into()],false).unwrap()["inserted"],1);
        assert!(import_export(&cfg,data,&[],true).is_err());
        let duplicate=br#"[{"id":"first","id":"second"}]"#;
        assert!(scan_large_export(&duplicate[..],&["first".into()],4096,4096).unwrap_err().contains("duplicate"));
    }
    #[test]
    fn streamed_export_bounds_allocation_and_validates_the_entire_source_before_writing(){
        let(root,cfg)=fixture();
        let make=|id:&str,text:&str|json!({"id":id,"current_node":"m","mapping":{"m":{
            "parent":null,"message":{"author":{"role":"assistant"},"content":{"content_type":"text","parts":[text]}}
        }}});
        let ids=vec!["selected".to_owned()];
        let target=make("selected","retained text");
        let other=make("other",&"x".repeat(180));
        let data=serde_json::to_vec(&json!([other,other,other,target])).unwrap();
        assert!(data.len()>400);
        let (count,selected)=scan_large_export(&data[..],&ids,data.len(),400).unwrap();
        assert_eq!(count,4);
        assert_eq!(export_selected(&selected[0]).unwrap().0[0].text,"retained text");
        assert!(scan_large_export(&data[..],&ids,data.len()-1,400).is_err());
        assert!(scan_large_export(&data[..],&ids,data.len(),200).is_err());
        let duplicate=serde_json::to_vec(&json!([target,target])).unwrap();
        assert!(scan_large_export(&duplicate[..],&ids,4096,4096).unwrap_err().contains("ambiguous"));
        let malformed=root.path().join("chat.json");
        let mut trailing=data.clone();trailing.extend_from_slice(b" invalid PRIVATE_FIXTURE");
        std::fs::write(&malformed,trailing).unwrap();
        assert!(!import_large_export(&cfg,&malformed,&ids).unwrap_err().contains("PRIVATE_FIXTURE"));
        assert!(!crate::memory::memory_dir(&cfg).exists());
        std::fs::write(&malformed,data).unwrap();
        assert_eq!(import_large_export(&cfg,&malformed,&ids).unwrap()["inserted"],1);
        assert_eq!(import_large_export(&cfg,&malformed,&ids).unwrap()["unchanged"],1);
    }
    #[test]
    fn alternate_exports_are_opt_in_isolated_exact_and_atomic(){
        let(root,cfg)=fixture();
        let node=|parent:&str,role:&str,text:&str|json!({"parent":parent,"message":{
            "author":{"role":role},"content":{"content_type":"text","parts":[text]}
        }});
        let chat=json!({"id":"chosen","current_node":"active","mapping":{
            "root":{"parent":null,"message":null},
            "active":node("root","assistant","active-term") ,
            "alternate":node("root","assistant","alternate-term é 🚀"),
            "nested":node("alternate","user","nested alternate"),
            "tool":node("nested","tool","private tool fixture")
        }});
        let ids=vec!["chosen".into()];
        let data=serde_json::to_vec(&json!([chat])).unwrap();
        let first=import_export(&cfg,&data,&ids,false).unwrap();
        assert_eq!(first["inserted"],1);
        assert!(import_export_mode(&cfg,&data,&[],true,true).is_err());
        let enriched=import_export_mode(&cfg,&data,&ids,false,true).unwrap();
        assert_eq!(enriched["inserted"],2);
        assert_eq!(enriched["conversations"][0]["source"]["skipped_alternate_nodes"],1);
        assert_eq!(read(&cfg,json!({"query":"alternate-term"}))["messages"],json!([]));
        assert_eq!(read(&cfg,json!({"terms":["alternate-term"],"ranked":true}))["messages"],json!([]));
        assert_eq!(read(&cfg,json!({"conversation":"export-alternates:chosen","message_id":"alternate:0"}))["value"],"alternate-term é 🚀");
        assert_eq!(read(&cfg,json!({"conversation":"export-alternates:chosen","terms":["alternate-term"]}))["messages"][0]["message_id"],"alternate:0");
        let conn=archive::open(&cfg,false).unwrap().unwrap();
        assert_eq!(conn.query_row("SELECT count(*) FROM transcript_fts_docsize",[],|r|r.get::<_,usize>(0)).unwrap(),1);
        assert_eq!(read(&cfg,json!({"conversation":"export-alternates:chosen","query":"private tool fixture"}))["messages"],json!([]));
        let path=root.path().join("fixture.json");
        std::fs::write(&path,&data).unwrap();
        assert_eq!(import_large_export_mode(&cfg,&path,&ids,true).unwrap()["unchanged"],3);
        let mut changed=chat.clone();
        changed["id"]=json!("broken");changed["mapping"]["alternate"]["parent"]=json!("nested");
        let bad=serde_json::to_vec(&json!([chat,changed])).unwrap();
        assert!(import_export_mode(&cfg,&bad,&["chosen".into(),"broken".into()],false,true).unwrap_err().contains("cyclic"));
        assert_eq!(read(&cfg,json!({"conversation":"broken"}))["messages"],json!([]));
    }
    #[test]
    fn current_recall_filters_declared_revisions_without_destroying_history(){
        let(_root,cfg)=fixture();
        import(&cfg,"original",&[message("old","assistant","renderer offset obsolete")],"now").unwrap();
        import(&cfg,"update",&[message("new","assistant","renderer offset current"),message("final","assistant","renderer offset verified")],"now").unwrap();
        let old=("original","old");
        let new=("update","new");
        let end=("update","final");
        assert_eq!(policy::declare(&cfg,old,Some(new)).unwrap()["changed"],true);
        assert_eq!(policy::declare(&cfg,old,Some(new)).unwrap()["changed"],false);
        assert!(policy::declare(&cfg,old,Some(end)).is_err());
        policy::declare(&cfg,new,Some(end)).unwrap();
        assert!(policy::declare(&cfg,end,Some(old)).unwrap_err().contains("cycle"));
        let search=|current|read(&cfg,json!({"terms":["renderer offset"],"ranked":true,"current_only":current}));
        assert_eq!(search(false)["messages"].as_array().unwrap().len(),3);
        assert_eq!(search(true)["messages"].as_array().unwrap().len(),1);
        assert_eq!(search(true)["messages"][0]["message_id"],"final");
        assert_eq!(read(&cfg,json!({"conversation":"original","message_id":"old"}))["value"],"renderer offset obsolete");
        let unified=archive::recall_context(&cfg,&json!({"terms":["renderer offset"],"include_transcripts":true,
            "transcript_ranked":true,"transcript_current_only":true,"keys_only":true})).unwrap().0;
        let unified:Value=serde_json::from_str(&unified).unwrap();
        assert_eq!(unified["transcript"]["messages"][0]["message_id"],"final");
        assert_eq!(policy::declare(&cfg,old,None).unwrap()["changed"],true);
        assert_eq!(search(true)["messages"].as_array().unwrap().len(),2);
        policy::declare(&cfg,old,Some(new)).unwrap();
        delete(&cfg,"update").unwrap();
        assert_eq!(search(true)["messages"][0]["message_id"],"old");
    }
    #[test]
    fn concept_fallback_stays_offline_scoped_and_subordinate_to_literals(){
        let(_root,cfg)=fixture();
        import(&cfg,"capture",&[message("a","assistant","SSE disconnect recovery in the partial-response journal")],"now").unwrap();
        let mut q=json!({"goal":"safeguard incomplete answers when connection breaks","ranked":true,"concept_fallback":true,"keys_only":false});
        let result=read(&cfg,q.clone());
        assert_eq!(result["messages"][0]["message_id"],"a");
        assert_eq!(result["messages"][0]["match_kind"],"concept_fallback");
        assert!(result["messages"][0]["excerpt"].as_str().unwrap().contains("partial-response journal"));
        q["conversation"]=json!("other");
        assert_eq!(read(&cfg,q.clone())["messages"],json!([]));
        q.as_object_mut().unwrap().remove("conversation");
        q["goal"]=json!("safeguard incomplete answers when connection breaks XYZ123");
        assert_eq!(read(&cfg,q.clone())["messages"],json!([]));
        q["goal"]=json!("safeguard incomplete answers when connection breaks \"unknown phrase\"");
        assert_eq!(read(&cfg,q.clone())["messages"],json!([]));
        q["goal"]=json!("safeguard incomplete answers when connection breaks");
        import(&cfg,"literal",&[message("b","assistant","Safeguard incomplete answers when connection breaks.")],"now").unwrap();
        let exact=read(&cfg,q);
        assert_eq!(exact["messages"][0]["message_id"],"b");
        assert!(exact["messages"][0].get("match_kind").is_none());
    }
    #[test]
    fn exact_goal_requires_every_anchor_but_explicit_terms_keep_broad_lookup(){
        let(_root,cfg)=fixture();
        import(&cfg,"one",&[message("a","assistant","CFX-173 verified renderer")],"now").unwrap();
        import(&cfg,"two",&[message("b","assistant","RC999 verified renderer")],"now").unwrap();
        let q=json!({"goal":"Find CFX-173 and RC999","ranked":true,"coverage_ranked":true});
        assert_eq!(read(&cfg,q.clone())["messages"],json!([]));
        let broad=read(&cfg,json!({"terms":["cfx-173","rc999"],"ranked":true,"coverage_ranked":true}));
        assert_eq!(broad["messages"].as_array().unwrap().len(),2);
        import(&cfg,"both",&[message("c","assistant","CFX-173 and RC999 verified together")],"now").unwrap();
        let rows=read(&cfg,q);
        assert_eq!(rows["messages"].as_array().unwrap().len(),1);
        assert_eq!(rows["messages"][0]["conversation"],"both");
    }
    #[test]
    fn indexed_literal_matches_scan_for_unicode_punctuation_short_queries_and_cursor(){
        let(_root,cfg)=fixture();
        let bodies=["ÉTÉ \"quoted\" test 🚀🚀🚀","prefix été \"quoted\" test","İSTANBUL and a+b","ΟΣ and  x  y",
            "another été \"quoted\" test 🚀🚀🚀","line\nbreak \t end","100% _wildcard*"];
        for (i,body) in bodies.iter().enumerate(){
            import(&cfg,if i%2==0{"a"}else{"b"},&[message(&format!("m{i}"),"assistant",body)],"now").unwrap();
        }
        for needle in ["ÉTÉ","\"quoted\"","🚀","🚀🚀🚀","i\u{307}st","ος","a+b"," x ","\n","line\nbreak","% _","*","missing","  y"]{
            let folded=needle.to_lowercase();
            for chat in [None, Some("a"), Some("b")] {
                let expected = bodies.iter().enumerate().rev()
                    .filter(|(i,b)| chat.is_none_or(|name| name == if i % 2 == 0 { "a" } else { "b" })
                        && b.to_lowercase().contains(&folded))
                    .map(|(i,_)| format!("m{i}")).collect::<Vec<_>>();
                let mut actual = Vec::new();
                let mut q = json!({"query":needle,"limit":1,"keys_only":false});
                if let Some(name) = chat { q["conversation"] = json!(name); }
                loop {
                    let page = read(&cfg, q.clone());
                    for row in page["messages"].as_array().unwrap() {
                        actual.push(row["message_id"].as_str().unwrap().to_owned());
                    }
                    if page["next_before_message"].is_null() { break; }
                    q["before_message"] = page["next_before_message"].clone();
                }
                assert_eq!(actual, expected, "needle {needle:?}, conversation {chat:?}");
            }
        }
    }
    #[test]
    fn coverage_rank_preserves_identifiers_diversity_and_exact_lookup(){
        let(_root,cfg)=fixture();
        let a=(0..6).map(|i|message(&format!("a{i}"),"assistant","renderer ABI uses RS701 clockwise calibration"))
            .collect::<Vec<_>>();
        import(&cfg,"first",&a,"now").unwrap();
        import(&cfg,"second",&[message("b","assistant","renderer ABI uses RS701 clockwise calibration")],"now").unwrap();
        import(&cfg,"wrong",&[message("c","assistant","renderer ABI clockwise calibration")],"now").unwrap();
        import(&cfg,"prefix",&[message("d","assistant","renderer ABI RS7010 clockwise calibration")],"now").unwrap();
        let q=|terms:Value,limit|json!({"terms":terms,"ranked":true,"coverage_ranked":true,"limit":limit});
        let result=read(&cfg,q(json!(["rs701","clockwise calibration"]),2));
        let rows=result["messages"].as_array().unwrap();
        assert_eq!(rows.len(),2);
        assert!(rows.iter().all(|r|r["matched_terms"]==2));
        assert_ne!(rows[0]["conversation"],rows[1]["conversation"]);
        assert!(rows.iter().all(|r|r["conversation"]!="prefix"));
        assert_eq!(result["ranking"],"coverage_bm25");
        let unknown=q(json!(["rc999","clockwise calibration"]),4);
        assert_eq!(read(&cfg,unknown)["messages"],json!([]));
        assert!(read(&cfg,q(json!(["rs701"]),8))["messages"].as_array().unwrap().iter().all(|r|r["conversation"]!="prefix"));
        let quoted=json!({"goal":"Where is the \"unknown shader graph\" for clockwise calibration?",
            "ranked":true,"coverage_ranked":true});
        assert_eq!(read(&cfg,quoted)["messages"],json!([]));
        let unified=archive::recall_context(&cfg,&json!({"goal":"Find \"unknown shader graph\" clockwise calibration",
            "include_transcripts":true,"transcript_ranked":true,"transcript_coverage_ranked":true,"keys_only":true})).unwrap().0;
        assert_eq!(serde_json::from_str::<Value>(&unified).unwrap()["transcript"]["messages"],json!([]));
        assert_eq!(read(&cfg,json!({"conversation":"first","message_id":"a2"}))["value"],"renderer ABI uses RS701 clockwise calibration");
    }
    #[test]
    fn exact_identifier_excerpt_is_not_centered_on_its_prefix_collision(){
        let body=format!("generic extensive calibration RS7010 {} correct RS701.",
            "filler ".repeat(120));
        let terms=vec!["generic extensive calibration".to_owned(),"rs701".to_owned()];
        let (part,offset,matched)=excerpt(&body,&terms,None);
        assert!(offset>300&&matched&&part.contains("correct RS701."));
        assert_eq!(&body[offset..offset+part.len()],part);
    }
    #[test]
    fn quoted_search_excerpt_uses_the_validated_whole_term() {
        let (_root, cfg) = fixture();
        let evidence = "The thumbnail was accepted and the payload digest verified.";
        let body = format!("İstanbul recorded a prethumbnail trace marker. {}{evidence}",
            "A neutral archive line retained a measurement receipt. ".repeat(80));
        import(&cfg, "current", &[message("answer", "assistant", &body)], "now").unwrap();
        import(&cfg, "collision", &[message("log", "assistant", "A prethumbnail trace arrived.")], "now").unwrap();

        for goal in ["\"thumbnail\"", "\u{0060}thumbnail\u{0060}"] {
            let transcript = read(&cfg, json!({"goal":goal,"ranked":true,"coverage_ranked":true,
                "current_only":true,"keys_only":false}));
            let hybrid: Value = serde_json::from_str(&hybrid::recall(&cfg,
                &json!({"scope":"hybrid","goal":goal})).unwrap().0).unwrap();
            for page in [transcript, hybrid] {
                let rows = page["messages"].as_array().unwrap();
                assert_eq!(rows.len(), 1);
                let row = &rows[0];
                assert_eq!(row["message_id"], "answer");
                let part = row["excerpt"].as_str().unwrap();
                let offset = row["excerpt_offset"].as_u64().unwrap() as usize;
                assert!(part.contains(evidence), "{part:?}");
                assert_eq!(&body[offset..offset + part.len()], part);
                assert_eq!(row["excerpt_contains_literal"], true);
            }
        }
        let substring = read(&cfg, json!({"conversation":"current","query":"thumbnail","keys_only":false}));
        assert!(substring["messages"][0]["excerpt"].as_str().unwrap().contains("prethumbnail"));
    }
    #[test]
    fn word_form_index_queries_resume_without_stale_results_or_hidden_branches(){
        let(_root,cfg)=fixture();
        import(&cfg,"work",&[message("a","assistant","The checker compiles modules."),
            message("b","assistant","Tick triggers executed.")],"now").unwrap();
        import(&cfg,"export-alternates:work",&[message("alt","assistant","Compilation compiles modules.")],"now").unwrap();
        let q=|chat:&str|json!({"conversation":chat,"terms":["compiling","module"],"ranked":true,"stem_fallback":true});
        let absent=read(&cfg,q("work"));
        assert!(absent["messages"].as_array().unwrap().iter().all(|r|r.get("match_kind").is_none()));
        assert_eq!(stem::build(&cfg,1).unwrap()["ready"],false);
        import(&cfg,"new",&[message("c","assistant","Another checker compiles modules.")],"now").unwrap();
        assert_eq!(stem::status(&cfg).unwrap()["pending_updates"],true);
        assert_eq!(stem::build_pages(&cfg,1,8).unwrap()["ready"],true);
        let matched=read(&cfg,q("work"));
        assert_eq!(matched["messages"][0]["message_id"],"a");
        assert_eq!(matched["messages"][0]["match_kind"],"word_stem");
        assert_eq!(read(&cfg,q("new"))["messages"][0]["message_id"],"c");
        let report=read(&cfg,json!({"terms":["compiling","module"],"ranked":true,"stem_fallback":true}));
        assert!(report["messages"].as_array().unwrap().iter().all(|entry|entry["conversation"]!="export-alternates:work"));
        assert!(read(&cfg,json!({"goal":"Find \"compiling module\"","ranked":true,"stem_fallback":true}))["messages"]
            .as_array().unwrap().iter().all(|r|r.get("match_kind").is_none()));
        assert_eq!(delete(&cfg,"new").unwrap()["deleted"],1);
        assert_eq!(stem::status(&cfg).unwrap()["ready"],false);
        assert_eq!(read(&cfg,q("new"))["messages"],json!([]));
        assert_eq!(stem::maintain(&cfg).unwrap(),Some(true));
        let conn=archive::open(&cfg,false).unwrap().unwrap();
        let count:i64=conn.query_row("SELECT count(*) FROM transcript_word_fts WHERE transcript_word_fts MATCH 'compiling'",[],|row|row.get(0)).unwrap();
        assert_eq!(count,1);
        import(&cfg,"transport",&[message("recovery","assistant","Replied after the data dropped while saving.")],"now").unwrap();
        assert_eq!(stem::maintain(&cfg).unwrap(),Some(true));
        let combined=read(&cfg,json!({"terms":["reply","drops","save"],"ranked":true,"concept_fallback":true,"stem_fallback":true}));
        assert_eq!(combined["messages"][0]["message_id"],"recovery");
        assert_eq!(combined["messages"][0]["match_kind"],"word_stem");
        assert_eq!(stem::drop_index(&cfg).unwrap()["dropped"],true);
        assert_eq!(read(&cfg,json!({"conversation":"work","message_id":"a"}))["value"],"The checker compiles modules.");
    }
    #[test]
    fn pending_stem_updates_do_not_hide_unchanged_cross_chat_evidence() {
        let (_root,cfg)=fixture();
        import(&cfg,"older",&[message("answer","assistant","The checker compiles modules.")],"earlier").unwrap();
        import(&cfg,"changed",&[message("edited","assistant","The builder compiles modules.")],"earlier").unwrap();
        import(&cfg,"retired",&[message("obsolete","assistant","The prototype compiles modules.")],"earlier").unwrap();
        assert_eq!(stem::build_pages(&cfg,16,4).unwrap()["ready"],true);
        policy::declare(&cfg,("retired","obsolete"),Some(("older","answer"))).unwrap();
        import(&cfg,"unbuilt",&[message("new","assistant","A later checker compiles modules.")],"now").unwrap();
        let conn=archive::open(&cfg,true).unwrap().unwrap();
        // Retain the old derived posting, like an interrupted index
        // writer. The canonical edit marks its ID pending.
        conn.execute("UPDATE transcript_messages SET body='Different output.',body_fold='different output.'
            WHERE conversation='changed'",[]).unwrap();
        assert_eq!(stem::status(&cfg).unwrap()["ready"],false);

        let lookup=|conversation| {
            let mut args=json!({"scope":"hybrid","goal":"compiling module","limit":3});
            if let Some(source)=conversation{args["conversation"]=json!(source);}
            serde_json::from_str::<Value>(&hybrid::recall(&cfg,&args).unwrap().0).unwrap()
        };
        let page=lookup(None);
        assert_eq!(page["stem_status"],"pending_updates");
        let messages=page["messages"].as_array().unwrap();
        assert_eq!(messages.len(),1);
        assert_eq!(messages[0]["conversation"],"older");
        assert_eq!(messages[0]["match_kind"],"word_stem");
        for source in ["changed","retired","unbuilt"] {
            assert_eq!(lookup(Some(source))["messages"],json!([]));
        }
        assert_eq!(lookup(Some("older"))["messages"][0]["message_id"],"answer");
        let exact=read(&cfg,json!({"goal":"compiles modules","ranked":true,
            "coverage_ranked":true,"current_only":true,"stem_fallback":true}));
        assert!(exact.get("stem_status").is_none(),"exact evidence takes priority");
        assert!(exact["messages"].as_array().unwrap().iter().all(|row|row["match_kind"]!="word_stem"));
        assert_eq!(stem::maintain(&cfg).unwrap(),Some(true));
        let rebuilt=lookup(Some("unbuilt"));
        assert!(rebuilt.get("stem_status").is_none());
        assert_eq!(rebuilt["messages"][0]["message_id"],"new");
    }

    #[test]
    fn source_order_tracks_frame_membership_not_insertion_order(){
        let(_root,cfg)=fixture();
        import(&cfg,"chat",&[message("b","assistant","second"),message("a","user","first")],"now").unwrap();
        let mut conn=archive::open(&cfg,true).unwrap().unwrap();
        let f1=CaptureFrame{sequence:1,messages:vec![message("a","user","first"),message("b","assistant","second")]};
        let f2=CaptureFrame{sequence:2,messages:vec![message("a","user","first")]};
        capture_frame(&mut conn,"chat",&f1,"now").unwrap();
        capture_frame(&mut conn,"chat",&f2,"now").unwrap();
        capture_frame(&mut conn,"chat",&f1,"now").unwrap();
        let first=read(&cfg,json!({"conversation":"chat","source_order":true,"limit":1}));
        assert_eq!(first["messages"][0]["message_id"],"a");
        assert_eq!(first["source_order_complete"],true);
        let next=read(&cfg,json!({"conversation":"chat","source_order":true,"after_sequence":first["next_after_sequence"],
            "after_ordinal":first["next_after_ordinal"]}));
        assert_eq!(next["messages"][0]["message_id"],"b");
        assert_eq!(next["messages"][1]["message_id"],"a");
        assert!(next["next_after_sequence"].is_null());
        assert!(recall(&cfg,&json!({"conversation":"chat","source_order":true,"after_sequence":1})).is_err());
        assert!(recall(&cfg,&json!({"conversation":"chat","source_order":true,"query":"first"})).is_err());
        // Model a pre-ordering archive; exact replay restores only the
        // verified memberships, and completeness is reported separately.
        conn.execute("DELETE FROM transcript_capture_order WHERE conversation='chat' AND sequence=1",[]).unwrap();
        assert_eq!(read(&cfg,json!({"conversation":"chat","source_order":true}))["source_order_complete"],false);
        capture_frame(&mut conn,"chat",&f1,"now").unwrap();
        assert_eq!(read(&cfg,json!({"conversation":"chat","source_order":true}))["source_order_complete"],true);
        delete(&cfg,"chat").unwrap();
        assert_eq!(conn.query_row("SELECT count(*) FROM transcript_capture_order",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    }

    #[test]
    fn source_coverage_migrates_on_verified_replay_and_tracks_older_writer_changes() {
        let (_root,cfg)=fixture();
        let frame=|sequence|CaptureFrame{sequence,messages:vec![message("original","assistant","Archived answer.")]};
        import(&cfg,"legacy",&frame(1).messages,"now").unwrap();
        let mut conn=archive::open(&cfg,true).unwrap().unwrap();
        conn.execute_batch(CAPTURE_SCHEMA).unwrap();
        let legacy_receipt=|c:&Connection,frame:&CaptureFrame| {
            c.execute("INSERT INTO transcript_capture_batches VALUES ('legacy',?1,?2,1,0)",
                params![frame.sequence,frame_digest(frame).unwrap()]).unwrap();
        };
        legacy_receipt(&conn,&frame(1));
        assert!(!coverage_present(&conn).unwrap());
        assert_eq!(capture_status(&cfg,"legacy").unwrap()["source_order_complete"],false);
        assert_eq!(read(&cfg,json!({"conversation":"legacy","source_order":true}))["messages"],json!([]));
        assert!(!coverage_present(&conn).unwrap(),"legacy status and cursor reads leave the archive untouched");

        assert_eq!(capture_frame(&mut conn,"legacy",&frame(1),"now").unwrap()["replayed"],true);
        assert_eq!(coverage_row(&conn,"legacy").unwrap(),Some((1,1,1)));
        legacy_receipt(&conn,&frame(2));
        assert_eq!(coverage_row(&conn,"legacy").unwrap(),Some((2,2,1)));
        assert_eq!(read(&cfg,json!({"conversation":"legacy","source_order":true}))["source_order_complete"],false);
        assert_eq!(capture_frame(&mut conn,"legacy",&frame(2),"now").unwrap()["replayed"],true);
        assert_eq!(coverage_row(&conn,"legacy").unwrap(),Some((2,2,2)));
        capture_frame(&mut conn,"legacy",&frame(2),"now").unwrap();
        assert_eq!(coverage_row(&conn,"legacy").unwrap(),Some((2,2,2)), "idempotent replay");

        conn.execute("UPDATE transcript_capture_order SET message_id=message_id WHERE conversation='legacy'",[]).unwrap();
        assert_eq!(coverage_row(&conn,"legacy").unwrap(),None);
        let status=capture_status(&cfg,"legacy").unwrap();
        assert_eq!(status["submitted_records"],2);
        assert_eq!(status["ordered_records"],2);
        assert_eq!(status["committed_batches"],2);
        capture_frame(&mut conn,"legacy",&frame(2),"now").unwrap();
        assert_eq!(coverage_row(&conn,"legacy").unwrap(),Some((2,2,2)));
        delete(&cfg,"legacy").unwrap();
        assert_eq!(coverage_row(&conn,"legacy").unwrap(),None);
    }

    #[test]
    fn forward_capture_paging_seeks_from_a_ranked_message_identity() {
        let (_root, cfg) = fixture();
        import(&cfg, "older", &[
            message("question", "user", "How did CFX-173 fix the upload?"),
            message("answer", "assistant", "A separate staging buffer solved it."),
            message("later-user", "user", "Check the next chart."),
        ], "now").unwrap();
        import(&cfg, "another", &[message("foreign", "assistant", "Different conversation")], "later").unwrap();
        let filler = (0..70).map(|i| message(&format!("newer-{i}"), "assistant", "Unrelated newer same-chat record."))
            .collect::<Vec<_>>();
        import(&cfg, "older", &filler, "later").unwrap();
        let hit = read(&cfg, json!({"goal":"Find CFX-173","ranked":true,"coverage_ranked":true,"limit":1}));
        let cursor = &hit["messages"][0]["message_id"];
        assert_eq!(cursor, "question");
        let page = read(&cfg, json!({"conversation":"older","after_message_id":cursor,"keys_only":false,"limit":1}));
        assert_eq!(page["order"], "capture_order_ascending");
        assert_eq!(page["messages"][0]["role"], "assistant");
        assert_eq!(page["messages"][0]["excerpt"], "A separate staging buffer solved it.");
        assert_eq!(page["next_after_message_id"], "answer");
        let next = read(&cfg, json!({"conversation":"older","after_message_id":page["next_after_message_id"],"limit":1}));
        assert_eq!(next["messages"][0]["message_id"], "later-user");
        assert!(next["messages"][0].get("excerpt").is_none());
        let final_page = read(&cfg, json!({"conversation":"older","after_message_id":"newer-69"}));
        assert_eq!(final_page["messages"], json!([]));
        assert!(final_page["next_after_message_id"].is_null());

        for malformed in [json!({"after_message_id":"question"}),
            json!({"conversation":"older","after_message_id":"foreign"}),
            json!({"conversation":"older","after_message_id":"question","ranked":true}),
            json!({"conversation":"older","after_message_id":"question","before_message":20}),
            json!({"conversation":"older","after_message_id":"question","message_id":"answer"})] {
            assert!(recall(&cfg,&malformed).is_err(), "{malformed}");
        }
    }

    #[test]
    fn forward_browser_paging_keeps_roles_and_marks_revision_order_unverified() {
        let (_root, cfg) = fixture();
        let conversation = "web-visible:01234567-89ab-cdef-0123-456789abcdef";
        let original = format!("01234567-89ab-cdef-0123-456789abcdef-{}", "a".repeat(64));
        let revision = format!("01234567-89ab-cdef-0123-456789abcdef-{}", "b".repeat(64));
        import(&cfg, conversation, &[message(&original, "user", "First visible revision"),
            message(&revision, "user", "Edited visible revision")], "now").unwrap();
        let args = json!({"conversation":conversation,"after_message_id":original});
        let page = read(&cfg, args.clone());
        assert_eq!(page["anchor_browser_revision_order_unverified"], true);
        assert_eq!(page["messages"][0]["message_id"], revision);
        assert_eq!(page["messages"][0]["role"], "user");
        assert_eq!(page["messages"][0]["browser_revision_order_unverified"], true);
        assert!(page["messages"][0].get("excerpt").is_none());
        let batch = read(&cfg, json!({"queries":[args]}));
        assert_eq!(batch["pages"][0], page);
    }

    #[test]
    fn forward_excerpt_shrinks_to_budget_and_keeps_its_continuation() {
        let (_root, mut cfg) = fixture();
        let heavy = "🧭\t\"\n".repeat(300);
        import(&cfg, "older", &[message("start", "user", "Earlier question"),
            message("heavy", "assistant", &heavy), message("next", "user", "Next question")], "now").unwrap();
        cfg.output.max_tool_output_tokens = Some(160);
        let (text, more) = recall(&cfg, &json!({"conversation":"older","after_message_id":"start","keys_only":false,"limit":1})).unwrap();
        assert!(more);
        assert!(json_payload_bytes(&text)<=archive::page_budget(&cfg));
        let page: Value = serde_json::from_str(&text).unwrap();
        let excerpt = page["messages"][0]["excerpt"].as_str().unwrap();
        assert!(!excerpt.is_empty() && excerpt.len()<EXCERPT_BYTES && heavy.starts_with(excerpt));
        assert_eq!(page["messages"][0]["excerpt_complete"], false);
        assert_eq!(page["next_after_message_id"], "heavy");
    }
    #[test]
    fn ranked_recall_recovers_old_specific_evidence_without_invalid_cursor(){
        let(_root,mut cfg)=fixture();
        import(&cfg,"old",&[message("answer","assistant","renderer ABI offset 0x1234 shader layout verified")],"now").unwrap();
        let recent=(0..24).map(|i|message(&format!("m{i}"),"assistant","renderer routine status")).collect::<Vec<_>>();
        import(&cfg,"recent",&recent,"later").unwrap();
        let q=json!({"terms":["renderer","ABI offset 0x1234"],"limit":1});
        let chronological=read(&cfg,q.clone());
        assert_eq!(chronological["messages"][0]["conversation"],"recent");
        let mut ranked=q.clone();ranked["ranked"]=json!(true);
        let result=read(&cfg,ranked.clone());
        assert_eq!(result["messages"][0]["conversation"],"old");
        assert_eq!(result["more_matches"],true);
        assert!(result["next_before_message"].is_null());
        assert_eq!(result["ranking"],"bm25");
        assert_eq!(read(&cfg,json!({"queries":[ranked]}))["pages"][0],result);
        let context=archive::recall_context(&cfg,&json!({"terms":["renderer","ABI offset 0x1234"],"limit":1,
            "include_transcripts":true,"transcript_ranked":true,"keys_only":true})).unwrap().0;
        assert_eq!(serde_json::from_str::<Value>(&context).unwrap()["transcript"]["messages"][0]["conversation"],"old");
        assert!(recall(&cfg,&json!({"terms":["renderer"],"ranked":true,"before_message":2})).is_err());
        assert!(recall(&cfg,&json!({"query":"renderer","ranked":true})).is_err());
        assert!(archive::recall_context(&cfg,&json!({"terms":["renderer"],"transcript_ranked":true})).is_err());
        cfg.output.max_tool_output_tokens=Some(128);
        let (text,_)=recall(&cfg,&json!({"terms":["renderer","ABI offset 0x1234"],"ranked":true})).unwrap();
        assert!(json_payload_bytes(&text)<=archive::page_budget(&cfg));
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["messages"][0]["conversation"],"old");
    }

    #[test]
    fn coverage_recall_recovers_an_older_partial_match_from_single_term_noise() {
        let (_root, cfg) = fixture();
        let body = format!("{}The compiler target selected the wrong pipeline.", "unrelated material ".repeat(1100));
        import(&cfg, "old", &[message("answer", "assistant", &body)], "earlier").unwrap();
        let noise = (0..192)
            .map(|index| {
                let term = if index % 2 == 0 { "compiler " } else { "pipeline " };
                message(&format!("m{index}"), "assistant", &term.repeat(25))
            })
            .collect::<Vec<_>>();
        import(&cfg, "recent", &noise, "later").unwrap();
        let report = read(&cfg, json!({"terms": ["compiler", "pipeline", "telemetry"],
            "ranked": true, "coverage_ranked": true, "limit": 2}));
        assert_eq!(report["messages"][0]["conversation"], "old");
        assert_eq!(report["messages"][0]["matched_terms"], 2);
    }

    #[test]
    fn ranked_excerpt_keeps_joint_evidence_from_a_later_passage() {
        let (_root, cfg) = fixture();
        let body = format!("A renderer pipeline is a concept. {} Verified the renderer pipeline has the corrected shader layout.",
            "Earlier discussion about an unrelated proposal. ".repeat(40));
        import(&cfg, "prior", &[message("answer", "assistant", &body)], "earlier").unwrap();
        let report = read(&cfg, json!({"terms": ["renderer pipeline", "shader layout"],
            "ranked": true, "coverage_ranked": true, "keys_only": false}));
        let row = &report["messages"][0];
        let excerpt = row["excerpt"].as_str().unwrap();
        let start = row["excerpt_offset"].as_u64().unwrap() as usize;
        assert!(excerpt.contains("corrected shader layout"), "{excerpt:?}");
        assert_eq!(excerpt, &body[start..start + excerpt.len()]);
    }
    #[test]
    fn scoped_conversation_search_keeps_cursor_and_literal_parity(){
        let(_root,cfg)=fixture();
        import(&cfg,"old",&[message("a","user","Été renderer"),message("b","assistant","different"),
            message("c","assistant","ÉTÉ renderer")],"now").unwrap();
        let recent=(0..256).map(|i|message(&format!("m{i}"),"assistant","ÉTÉ renderer")).collect::<Vec<_>>();
        import(&cfg,"new",&recent,"later").unwrap();
        let first=read(&cfg,json!({"conversation":"old","limit":1}));
        assert_eq!(first["messages"][0]["message_id"],"c");
        let second=read(&cfg,json!({"conversation":"old","limit":2,"before_message":first["next_before_message"]}));
        assert_eq!(second["messages"][0]["message_id"],"b");
        assert_eq!(second["messages"][1]["message_id"],"a");
        assert!(second["next_before_message"].is_null());
        let scan=read(&cfg,json!({"conversation":"old","query":"ÉTÉ","limit":4}));
        let indexed=read(&cfg,json!({"conversation":"old","terms":["ÉTÉ"],"limit":4}));
        assert_eq!(scan,indexed);
        assert_eq!(scan["messages"].as_array().unwrap().len(),2);
        assert_eq!(read(&cfg,json!({"conversation":"missing","query":"renderer"}))["messages"],json!([]));
        assert_eq!(read(&cfg,json!({"query":"renderer","limit":1}))["messages"][0]["conversation"],"new");
    }
    #[test]
    fn scoped_literal_recall_keeps_older_matches_after_the_probe_budget() {
        let (_root, cfg) = fixture();
        let chat = "web-visible:probe-test";
        import(&cfg, chat, &[
            message("oldest", "user", "ÉTÉ marker first"),
            message("older", "assistant", "ÉTÉ marker second"),
        ], "now").unwrap();
        let noise = (0..129).map(|i| message(&format!("skip-{i}"), "assistant", "unrelated text"))
            .collect::<Vec<_>>();
        import(&cfg, chat, &noise, "now").unwrap();
        import(&cfg, "another-chat", &[message("other", "assistant", "ÉTÉ marker elsewhere")], "now").unwrap();

        let mut query = json!({"conversation":chat,"query":"ÉTÉ marker","limit":1,"keys_only":false});
        let page = read(&cfg, query.clone());
        assert_eq!(page["messages"][0]["message_id"], "older");
        assert_eq!(page["messages"][0]["excerpt"], "ÉTÉ marker second");
        assert!(page["messages"][0]["excerpt_contains_literal"].as_bool().unwrap());
        query["before_message"] = page["next_before_message"].clone();
        let page = read(&cfg, query);
        assert_eq!(page["messages"][0]["message_id"], "oldest");
        assert!(page["next_before_message"].is_null());

        let large = "nested ".repeat(40_000);
        import(&cfg, chat, &[message("large", "assistant", &large)], "now").unwrap();
        let page = read(&cfg, json!({"conversation":chat,"query":"ÉTÉ marker","limit":3}));
        assert_eq!(page["messages"].as_array().unwrap().len(), 2);
        assert_eq!(page["messages"][0]["message_id"], "older");
        assert_eq!(page["messages"][1]["message_id"], "oldest");
        assert!(page["next_before_message"].is_null());
    }
    #[test]
    fn batched_transcript_reads_match_single_reads_and_fail_atomically(){
        let(_root,mut cfg)=fixture();
        import(&cfg,"a",&[message("one","user","renderer ABI 🚀"),message("two","assistant","verified")],"now").unwrap();
        import(&cfg,"b",&[message("one","assistant","renderer ABI older")],"now").unwrap();
        let queries=json!([{"conversation":"a","message_id":"one","value_offset":0},
            {"conversation":"b","terms":["renderer ABI"],"keys_only":false},
            {"conversation":"a","capture_status":true}]);
        let batched=read(&cfg,json!({"queries":queries}));
        for (i,q) in queries.as_array().unwrap().iter().enumerate(){assert_eq!(batched["pages"][i],read(&cfg,q.clone()));}
        assert!(recall(&cfg,&json!({"queries":[queries[0],{"conversation":"a","message_id":"missing"}]})).is_err());
        assert!(recall(&cfg,&json!({"queries":[queries[0]],"conversation":"a"})).is_err());
        assert!(recall(&cfg,&json!({"queries":[{"scope":"working"}]})).is_err());
        cfg.output.max_tool_output_tokens=Some(128);
        assert!(recall(&cfg,&json!({"queries":queries})).is_err());
        cfg.memory.transcripts_enabled=Some(false);
        assert!(recall(&cfg,&json!({"queries":[queries[0]]})).is_err());
    }
    #[test]
    fn import_is_opt_in_atomic_idempotent_and_project_scoped(){
        let(root,mut cfg)=fixture();
        let notes=[message("m1","user","renderer ABI verified"),message("m2","assistant","é🚀 exact history")];
        cfg.memory.transcripts_enabled=None;
        assert!(import(&cfg,"chat1",&notes,"now").is_err());
        assert!(recall(&cfg,&json!({"conversation":"chat1"})).is_err());
        assert!(!crate::memory::memory_dir(&cfg).exists());
        cfg.memory.transcripts_enabled=Some(true);
        assert_eq!(read(&cfg,json!({"conversation":"chat1"}))["messages"],json!([]));
        assert!(!crate::memory::memory_dir(&cfg).exists());
        assert_eq!(import(&cfg,"chat1",&notes,"now").unwrap()["inserted"],2);
        assert_eq!(import(&cfg,"chat1",&notes,"later").unwrap()["unchanged"],2);
        let changed=[message("m3","user","new but rolled back"),message("m1","user","different")];
        assert!(import(&cfg,"chat1",&changed,"later").is_err());
        assert_eq!(read(&cfg,json!({"conversation":"chat1"}))["messages"].as_array().unwrap().len(),2);
        assert_eq!(read(&cfg,json!({"query":"rolled back"}))["messages"],json!([]));
        assert!(import(&cfg,"chat1",&[message("x","system","hidden")],"now").is_err());
        assert!(import(&cfg,"../other",&notes,"now").is_err());
        let other=root.path().join("other");std::fs::create_dir(&other).unwrap();
        let mut isolated=cfg.clone();isolated.work_dir=other;
        assert_eq!(read(&isolated,json!({"conversation":"chat1"}))["messages"],json!([]));
        assert!(recall(&isolated,&json!({"conversation":"chat1","message_id":"m1"})).is_err());
        cfg.memory.transcripts_enabled=Some(false);
        assert!(recall(&cfg,&json!({"terms":["renderer"]})).is_err());
    }
    #[test]
    fn legacy_export_import_selects_one_visible_branch_and_reports_omissions(){
        let node=|parent:Value,role:&str,text:&str,channel:Value,recipient:Value,hidden:bool|json!({
            "parent":parent,"message":{"author":{"role":role},"channel":channel,"recipient":recipient,
                "metadata":{"is_visually_hidden_from_conversation":hidden},"content":{"content_type":"text","parts":[text]}}});
        let export=json!([{"id":"other","current_node":"unrelated","mapping":{}},
            {"id":"chosen","current_node":"answer","mapping":{
                "root":{"parent":null,"message":null},
                "ask":node(json!("root"),"user","question",Value::Null,json!("all"),false),
                "thought":node(json!("ask"),"assistant","private analysis",json!("analysis"),json!("all"),false),
                "tool":node(json!("thought"),"assistant","tool arguments",Value::Null,json!("tool"),false),
                "hidden":node(json!("tool"),"assistant","hidden text",Value::Null,json!("all"),true),
                "answer":node(json!("hidden"),"assistant","visible reply",json!("final"),json!("all"),false),
                "branch":node(json!("ask"),"assistant","inactive alternative",json!("final"),json!("all"),false)
            }}]);
        let (messages,report)=chatgpt(&serde_json::to_vec(&export).unwrap(),"chosen").unwrap();
        assert_eq!(messages.iter().map(|m|m.text.as_str()).collect::<Vec<_>>(),["question","visible reply"]);
        assert_eq!(messages[0].message_id,"ask:0");
        assert_eq!(report["inactive_nodes"],1);
        assert_eq!(report["skipped_active_nodes"],4);
        assert!(chatgpt(&serde_json::to_vec(&export).unwrap(),"missing").is_err());
        let mut cycle=export;cycle[1]["mapping"]["root"]["parent"]=json!("answer");
        assert!(chatgpt(&serde_json::to_vec(&cycle).unwrap(),"chosen").is_err());
    }
    #[test]
    fn indexed_search_cursor_excerpts_and_unified_context_preserve_source_identity(){
        let(_root,mut cfg)=fixture();
        let body=format!("{} renderer ABI {}", "older prefix ".repeat(40),"tail ".repeat(200));
        import(&cfg,"old-chat",&[message("m1","user",&body),message("m2","assistant","ÉTÉ verified renderer ABI")],"now").unwrap();
        import(&cfg,"new-chat",&[message("m1","assistant","renderer ABI final")],"later").unwrap();
        let scan=read(&cfg,json!({"query":"renderer ABI","limit":1}));
        let indexed=read(&cfg,json!({"terms":["RENDERER ABI"],"limit":1}));
        assert_eq!(scan,indexed);
        assert_eq!(indexed["messages"][0]["conversation"],"new-chat");
        assert!(indexed["messages"][0].get("excerpt").is_none());
        let rest=read(&cfg,json!({"terms":["renderer ABI"],"before_message":indexed["next_before_message"],"limit":8,"keys_only":false}));
        assert_eq!(rest["messages"].as_array().unwrap().len(),2);
        assert!(rest["next_before_message"].is_null());
        let entry=&rest["messages"][1];
        let excerpt=entry["excerpt"].as_str().unwrap();
        let start=entry["excerpt_offset"].as_u64().unwrap() as usize;
        assert_eq!(&body[start..start+excerpt.len()],excerpt);
        assert!(excerpt.contains("renderer ABI"));
        assert_eq!(entry["excerpt_complete"],false);
        assert_eq!(read(&cfg,json!({"terms":["ÉTÉ"]}))["messages"][0]["message_id"],"m2");
        let ordinary=archive::recall_context(&cfg,&json!({"terms":["renderer ABI"]})).unwrap().0;
        assert!(!ordinary.contains("old-chat"));
        let combined=archive::recall_context(&cfg,&json!({"goal":"Find \"renderer ABI\"","include_transcripts":true})).unwrap().0;
        let combined:Value=serde_json::from_str(&combined).unwrap();
        assert_eq!(combined["transcript"]["messages"][0]["conversation"],"new-chat");
        assert_eq!(combined["transcript"]["messages"][0]["excerpt"],"renderer ABI final");
        let batch=archive::recall_context(&cfg,&json!({"queries":[{"terms":["renderer ABI"],"include_transcripts":true},{"terms":["ÉTÉ"],"include_transcripts":true,"keys_only":true}]})).unwrap().0;
        let batch:Value=serde_json::from_str(&batch).unwrap();
        assert_eq!(batch["pages"][0]["transcript"]["messages"].as_array().unwrap().len(),3);
        assert_eq!(batch["pages"][1]["transcript"]["messages"][0]["message_id"],"m2");
        assert!(batch["pages"][1]["transcript"]["messages"][0].get("excerpt").is_none());
        cfg.output.max_tool_output_tokens=Some(128);
        let (page,_)=recall(&cfg,&json!({"conversation":"old-chat","limit":8})).unwrap();
        assert!(json_payload_bytes(&page)+14<=512);
        assert!(read(&cfg,json!({"conversation":"old-chat","limit":8}))["messages"].as_array().unwrap().len()>=1);
        cfg.output.max_tool_output_tokens=None;
        assert_eq!(delete(&cfg,"old-chat").unwrap()["deleted"],2);
        assert_eq!(read(&cfg,json!({"terms":["ÉTÉ"]}))["messages"],json!([]));
        assert_eq!(read(&cfg,json!({"terms":["renderer ABI"]}))["messages"].as_array().unwrap().len(),1);
        assert!(recall(&cfg,&json!({"conversation":"old-chat","message_id":"m1"})).is_err());
    }
    #[test]
    fn larger_browser_record_preserves_exact_text_and_ordinary_import_limit(){
        let(_root,mut cfg)=fixture();
        let chat="web-visible:01234567-89ab-cdef-0123-456789abcdef";
        let body=format!("{} receipt QZ-095", "é中🚀 lower-case logs ".repeat(60000));
        assert!(body.len()>LEGACY_WEB_TEXT&&body.len()<=MAX_WEB_TEXT);
        let id="abcdef01-2345-6789-abcd-ef0123456789-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let row=message(id,"assistant",&body);
        assert!(import(&cfg,"ordinary",std::slice::from_ref(&row),"now").is_err());
        assert!(import(&cfg,chat,&[message("oversize","assistant",&"x".repeat(MAX_WEB_TEXT+1))],"now").is_err());
        assert_eq!(import(&cfg,chat,std::slice::from_ref(&row),"now").unwrap()["inserted"],1);
        assert_eq!(import(&cfg,chat,&[row],"now").unwrap()["unchanged"],1);
        let found=read(&cfg,json!({"goal":"Find QZ-095","ranked":true,"coverage_ranked":true,"keys_only":false}));
        assert_eq!(found["messages"][0]["message_id"],id);
        assert_eq!(found["messages"][0]["bytes"],body.len());
        assert!(found["messages"][0]["excerpt"].as_str().unwrap().contains("QZ-095"));
        assert!(super::audit::verify(&cfg).is_ok());
        cfg.output.max_tool_output_tokens=Some(4096);
        let mut args=json!({"conversation":chat,"message_id":id,"value_offset":0});
        let mut restored=String::new();
        for _ in 0..512{
            let (text,more)=recall(&cfg,&args).unwrap();
            let page:Value=serde_json::from_str(&text).unwrap();
            assert_eq!(page["value_offset"],restored.len());
            restored.push_str(page["value"].as_str().unwrap());
            if !more{break;}
            args["value_offset"]=page["next_value_offset"].clone();
            args["value_sha256"]=page["value_sha256"].clone();
        }
        assert_eq!(restored,body);
    }
    #[test]
    fn long_transcript_recovers_exact_bytes_and_rejects_changed_continuation(){
        let(_root,mut cfg)=fixture();
        let body="\"\\\u{0001}\né中🚀 ".repeat(9000);
        assert!(body.len()>100000&&body.len()<=MAX_TEXT);
        import(&cfg,"long",&[message("m","assistant",&body)],"now").unwrap();
        cfg.output.max_tool_output_tokens=Some(4096);
        let mut args=json!({"conversation":"long","message_id":"m","value_offset":0});
        let mut restored=String::new();
        for _ in 0..128{
            let (text,more)=recall(&cfg,&args).unwrap();
            assert!(json_payload_bytes(&text)+14<=16384);
            let page:Value=serde_json::from_str(&text).unwrap();
            assert_eq!(page["value_offset"],restored.len());
            restored.push_str(page["value"].as_str().unwrap());
            if !more{break;}
            args["value_offset"]=page["next_value_offset"].clone();
            args["value_sha256"]=page["value_sha256"].clone();
        }
        assert_eq!(restored,body);
        let stale=args.clone();
        delete(&cfg,"long").unwrap();
        import(&cfg,"long",&[message("m","assistant",&"x".repeat(body.len()))],"later").unwrap();
        assert!(recall(&cfg,&stale).is_err());
        let mut small=cfg.clone();small.memory.archive_mib=Some(1);
        let before=read(&cfg,json!({"conversation":"long"}));
        let long=(0..10).map(|i|message(&format!("bulk-{i}"),"user",&"x".repeat(MAX_TEXT))).collect::<Vec<_>>();
        assert!(import(&small,"new",&long,"now").is_err());
        assert_eq!(read(&cfg,json!({"conversation":"new"}))["messages"],json!([]));
        assert_eq!(read(&cfg,json!({"conversation":"long"})),before);
    }
}

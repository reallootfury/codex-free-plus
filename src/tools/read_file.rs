use async_trait::async_trait;
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use crate::exec_sessions::SessionState;
use crate::output_budget::{FileBudget, file_budget, tool_output_token_budget};
use crate::safe_path::resolve_safe_path;
use crate::tool::{Tool, ToolRequestContext, arg_f64, arg_str};
use crate::types::{AppConfig, ToolResult};
use tokio_util::sync::CancellationToken;

pub struct ReadFile;

#[async_trait]
impl Tool for ReadFile {
    fn name(&self) -> &'static str {
        "read_file"
    }

    fn description(&self) -> String {
        "Read a text file with bounded memory, even when the file is several gigabytes. Paths are relative to the project root. Line mode prefixes line numbers and reports the next offset. For huge single-line files or direct seeking, supply byte_offset and optionally byte_limit; follow the exact next byte_offset in the result. Use read_files to inspect several files in one call.".into()
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "File path relative to work-dir, or an absolute file path in a locally configured readOnlyRoots directory (ordinary reads only)" },
                "offset": { "type": "number", "description": "Start reading from this line (0-based). Default: 0" },
                "limit": { "type": "number", "description": "Maximum number of lines to return. Capped by the server's own line and byte budget." },
                "count_total": { "type": "boolean", "description": "Count all lines in line mode (default true). Set false to return the requested page without scanning the remaining file; continuation offsets are still exact." },
                "byte_offset": { "type": "integer", "minimum": 0, "description": "Seek directly to this byte position instead of using line mode. Do not combine with offset or limit." },
                "byte_limit": { "type": "integer", "minimum": 1, "description": "Maximum bytes in byte mode, capped by server policy. Requires byte_offset." },
                "native_async": { "type": "boolean", "description": "Experimental native asynchronous byte read (macOS libdispatch, Linux io_uring, Windows overlapped). Requires byte_offset and independent read (not shared_snapshots). Default false; unsupported kernels return an error." }
            },
            "required": ["path"]
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "content": { "type": "string", "description": "File content with line numbers prefixed (e.g. '1\\tline text')" }
            }
        }))
    }

    async fn call(&self, args: Value, config: &AppConfig, _session: &SessionState) -> ToolResult {
        read_file(args, config, CancellationToken::new()).await
    }

    async fn call_with_context(&self, args: Value, config: &AppConfig, _session: &SessionState, context: &ToolRequestContext) -> ToolResult {
        read_file(args, config, context.cancellation.child_token()).await
    }
}

pub(super) async fn read_file(args: Value, config: &AppConfig, cancellation: CancellationToken) -> ToolResult {
    let _cancel_on_drop = cancellation.clone().drop_guard();
    if cancellation.is_cancelled() { return ToolResult::error("File read cancelled"); }
    match args.get("native_async").map(Value::as_bool) {
        Some(None)=>return ToolResult::error("native_async must be a boolean"),
        Some(Some(true))=>{
            #[cfg(any(target_os="macos",target_os="linux",windows))]
            return read_native(args,config,cancellation).await;
            #[cfg(not(any(target_os="macos",target_os="linux",windows)))]
            return ToolResult::error("Native asynchronous byte reads are unavailable on this platform");
        }
        _=>{}
    }
    let permit=match config.scan_scheduler.acquire(1,&cancellation).await {
        Ok(permit)=>permit,
        Err(error)=>return ToolResult::error(error),
    };
    let config=config.clone();
    match tokio::task::spawn_blocking(move || {
        let _permit=permit;
        read_file_sync(&args,&config,&cancellation)
    }).await {
        Ok(result)=>result,
        Err(error)=>ToolResult::error(format!("File reader failed: {error}")),
    }
}

pub(super) fn read_file_sync(args:&Value,config:&AppConfig,cancellation:&CancellationToken)->ToolResult {
    if cancellation.is_cancelled() { return ToolResult::error("File read cancelled"); }
    if args.get("native_async").is_some_and(|v| v.as_bool()!=Some(false)) {return ToolResult::error("native_async requires an independent asynchronous byte read");}
    let Some(path) = arg_str(&args, "path") else {
        return ToolResult::error("path must be a string");
    };

    let (file_path, mut reference) = match resolve_safe_path(path, &config.work_dir, false) {
        Ok(p) => (p, None),
        Err(e) if config.read_only_roots.is_empty() => return ToolResult::error(e),
        Err(_) => match crate::safe_path::open_reference_file(path, &config.work_dir, &config.read_only_roots) {
            Ok(file) => (std::path::PathBuf::from(path), Some(file)),
            Err(e) => return ToolResult::error(e),
        },
    };

    let file_len=match reference.as_ref(){
        Some((_, len)) => *len,
        None => match std::fs::metadata(&file_path) {
            Ok(meta) if meta.is_file()=>meta.len(),
            _=>return ToolResult::error(format!("File not found: {path}")),
        },
    };

    let (byte_offset,byte_limit)=match byte_args(args){Ok(v)=>v,Err(e)=>return ToolResult::error(e)};
    // `offset`/`limit` accept any JSON number: truncated toward zero, and a
    // negative value floors to zero, matching the TS `Math.trunc` / clamp.
    let offset = arg_f64(&args, "offset")
        .map(|f| f.trunc())
        .filter(|f| *f >= 0.0)
        .map(|f| f as usize)
        .unwrap_or(0);
    let limit = arg_f64(&args, "limit").map(|f| if f <= 0.0 { 0 } else { f.trunc() as usize });
    let count_total = args.get("count_total").and_then(Value::as_bool).unwrap_or(true);
    let budget = file_budget(config);
    // Reserve space for continuation metadata and its JSON escaping. Count
    // serialized UTF-8 bytes, as the connector's structured mirror does.
    let units = output_units(config);
    let result = (|| {
        check_cancelled(cancellation)?;
        if let Some((file, _)) = reference.take() {
            return if let Some(start) = byte_offset {
                read_bytes_opened(file, start, byte_limit, budget, units, cancellation)
            } else {
                read_lines_opened(file, file_len, offset, limit, budget, units, count_total, cancellation)
            };
        }
        if let Some(result)=super::project_context::with_retained_snapshot(config,&file_path,|snapshot| {
            if let Some(start)=byte_offset {
                let bytes=snapshot.bytes();
                let total=bytes.len() as u64;
                let start=start.min(total);
                let max=byte_limit.unwrap_or(budget.max_bytes).min(budget.max_bytes).min(units);
                let end=(start as usize).saturating_add(max.saturating_add(4)).min(bytes.len());
                format_byte_window(&bytes[start as usize..end],start,total,max,units,cancellation)
            }else{
                let (mut bytes,base,total)=snapshot.line_window(offset,count_total);
                render_line_page(&mut bytes,offset,limit,budget,units,count_total,total,base,cancellation)
            }
        }) {return result;}
        if let Some(start) = byte_offset {
            read_bytes(&file_path, start, byte_limit, budget, units, cancellation)
        } else {
            read_lines(&file_path, file_len, offset, limit, budget, units, count_total, cancellation)
        }
    })();
    match result {
        Ok((body, truncated)) => ToolResult::text(body).with_truncation(truncated),
        Err(error) => ToolResult::error(error.to_string()),
    }
}

fn byte_args(args:&Value)->Result<(Option<u64>,Option<usize>),&'static str>{
    if args.get("byte_limit").is_some() && args.get("byte_offset").is_none(){return Err("byte_limit requires byte_offset");}
    let offset=args.get("byte_offset").map(|v|v.as_u64().ok_or("byte_offset must be a non-negative integer")).transpose()?;
    if offset.is_some() && (args.get("offset").is_some() || args.get("limit").is_some()){return Err("Use byte_offset or line offset/limit, not both");}
    let limit=args.get("byte_limit").map(|v|v.as_u64().filter(|n|*n>0).map(|n|usize::try_from(n).unwrap_or(usize::MAX)).ok_or("byte_limit must be a positive integer")).transpose()?;
    Ok((offset,limit))
}
fn output_units(config:&AppConfig)->usize {
    usize::try_from(tool_output_token_budget(config).saturating_mul(4)).unwrap_or(usize::MAX).saturating_sub(384).max(1)
}

#[cfg(any(target_os="macos",target_os="linux",windows))]
async fn read_native(args:Value,config:&AppConfig,cancellation:CancellationToken)->ToolResult {
    if config.inspection_snapshots.is_some(){return ToolResult::error("native_async cannot be combined with shared_snapshots");}
    let (offset,requested)=match byte_args(&args){Ok((Some(o),n))=>(o,n),Ok(_)=>return ToolResult::error("native_async requires byte_offset"),Err(e)=>return ToolResult::error(e)};
    let Some(name)=arg_str(&args,"path").map(str::to_owned) else{return ToolResult::error("path must be a string");};
    let budget=file_budget(config);
    let units=output_units(config);
    // Keep the same output cap. Limit experimental native allocations to
    // 4 MiB including lookahead; larger windows use the ordinary reader.
    let limit=requested.unwrap_or(budget.max_bytes).min(budget.max_bytes).min(units);
    if limit>4*1024*1024-4 {return ToolResult::error("native_async byte window exceeds 4 MiB; use the ordinary reader");}
    let permit=match config.scan_scheduler.acquire(1,&cancellation).await {Ok(p)=>p,Err(e)=>return ToolResult::error(e)};
    let root=config.work_dir.clone();
    let worker=cancellation.clone();
    // Path resolution, open and metadata remain synchronous, on a bounded
    // blocking worker. The platform backend owns actual data transfer.
    let prepared=tokio::task::spawn_blocking(move || -> Result<_,String>{
        check_cancelled(&worker).map_err(|e|e.to_string())?;
        let path=resolve_safe_path(&name,&root,false)?;
        let file=super::native_file_io::open(&path).map_err(|e|e.to_string())?;
        let meta=file.metadata().map_err(|e|e.to_string())?;
        if !meta.is_file(){return Err(format!("File not found: {name}"));}
        let total=meta.len();
        let start=offset.min(total);
        if limit==0 && start<total{return Err("The file byte budget is zero".into());}
        let length=limit.saturating_add(4).min(usize::try_from(total-start).unwrap_or(usize::MAX));
        check_cancelled(&worker).map_err(|e|e.to_string())?;
        let receiver=super::native_file_io::submit(file,start,length,permit).map_err(|e|e.to_string())?;
        Ok((receiver,start,total))
    }).await;
    let (receiver,start,total)=match prepared {Ok(Ok(v))=>v,Ok(Err(e))=>return ToolResult::error(e),Err(e)=>return ToolResult::error(e.to_string())};
    let result=tokio::select! { biased; _=cancellation.cancelled()=>return ToolResult::error("File read cancelled"), result=receiver=>result };
    let (bytes,_permit)=match result{Ok(Ok(v))=>v,Ok(Err(e))=>return ToolResult::error(e.to_string()),Err(e)=>return ToolResult::error(e.to_string())};
    // Large UTF-8/JSON formatting is CPU work; don't monopolize an async
    // reactor worker after the native I/O callback completes.
    if bytes.len()>256*1024 {
        return match tokio::task::spawn_blocking(move||{
            let _permit=_permit;
            match format_byte_window(&bytes,start,total,limit,units,&cancellation){Ok((body,truncated))=>ToolResult::text(body).with_truncation(truncated),Err(e)=>ToolResult::error(e.to_string())}
        }).await{Ok(v)=>v,Err(e)=>ToolResult::error(e.to_string())};
    }
    match format_byte_window(&bytes,start,total,limit,units,&cancellation){Ok((body,truncated))=>ToolResult::text(body).with_truncation(truncated),Err(e)=>ToolResult::error(e.to_string())}
}

pub(super) fn check_cancelled(cancellation: &CancellationToken) -> io::Result<()> {
    if cancellation.is_cancelled() {
        Err(io::Error::other("File read cancelled"))
    } else { Ok(()) }
}

fn escaped_bytes(text: &str) -> usize {
    // Count the JSON representation without allocating an escaped copy.
    usize::try_from(crate::output_accounting::json_payload_bytes(text))
        .unwrap_or(usize::MAX).saturating_add(2)
}

// Preserve UTF-8 boundaries when possible, while keeping lossy decoding for
// non-UTF-8 files. The returned count always refers to source bytes.
fn prefix_len(bytes: &[u8], limit: usize) -> usize {
    let mut end = bytes.len().min(limit);
    if let Err(error) = std::str::from_utf8(&bytes[..end]) {
        if error.error_len().is_none() {
            end = error.valid_up_to();
        }
    }
    end
}

fn fitting_prefix(bytes: &[u8], units: usize) -> usize {
    // Most requested pages fit whole. Validate UTF-8 and use the existing
    // vectorized JSON size accounting instead of decoding each character.
    // Clip valid pages in SIMD-accounted blocks; invalid input retains lossy semantics.
    if let Ok(text)=std::str::from_utf8(bytes) {
        return fitting_text_prefix(text,units);
    }
    // Walk complete characters rather than binary-searching arbitrary bytes:
    // an incomplete UTF-8 prefix can encode to more JSON bytes than the full
    // character, so that search predicate would not be monotone.
    let mut used = 2usize; // JSON string quotes.
    let mut consumed = 0usize;
    while consumed < bytes.len() {
        let remaining = &bytes[consumed..];
        let (valid, invalid) = match std::str::from_utf8(remaining) {
            Ok(text) => (text, 0),
            Err(error) => (
                std::str::from_utf8(&remaining[..error.valid_up_to()]).unwrap(),
                error
                    .error_len()
                    .unwrap_or(remaining.len() - error.valid_up_to()),
            ),
        };
        for character in valid.chars() {
            let cost = match character {
                '"' | '\\' | '\u{8}' | '\t' | '\n' | '\u{c}' | '\r' => 2,
                '\0'..='\u{1f}' => 6,
                _ => character.len_utf8(),
            };
            if used.saturating_add(cost) > units {
                return consumed;
            }
            used += cost;
            consumed += character.len_utf8();
        }
        if invalid > 0 {
            // from_utf8_lossy replaces each invalid sequence with U+FFFD.
            if used.saturating_add(3) > units {
                return consumed;
            }
            used += 3;
            consumed += invalid;
        }
    }
    consumed
}

fn fitting_text_prefix(text: &str, units: usize) -> usize {
    if escaped_bytes(text)<=units {return text.len();}
    fitting_valid_prefix(text,units.saturating_sub(2))
}

// Scan complete UTF-8 blocks with existing SIMD accounting, then walk the
// final partially fitting block. The budget excludes JSON string quotes.
fn fitting_valid_prefix(text: &str, mut remaining: usize) -> usize {
    const BLOCK: usize = 4096;
    let mut pos=0;
    while pos<text.len() {
        let mut end=pos.saturating_add(BLOCK).min(text.len());
        while !text.is_char_boundary(end) {end-=1;}
        let part=&text[pos..end];
        let cost=usize::try_from(crate::output_accounting::json_payload_bytes(part)).unwrap_or(usize::MAX);
        if cost<=remaining {
            remaining-=cost;
            pos=end;
            continue;
        }
        for c in part.chars() {
            let cost=match c {
                '"' | '\\' | '\u{8}' | '\t' | '\n' | '\u{c}' | '\r' => 2,
                '\0'..='\u{1f}' => 6,
                _ => c.len_utf8(),
            };
            if cost>remaining {return pos;}
            remaining-=cost;
            pos+=c.len_utf8();
        }
        return pos;
    }
    pos
}

// Native offset reads avoid a separate seek syscall and do not depend on the
// current file cursor. Keep the async scheduler's blocking worker boundary:
// regular files are not readiness-driven sockets on Unix.
fn read_window(file: &mut File, start:u64, length:usize, cancellation:&CancellationToken)->io::Result<Vec<u8>> {
    check_cancelled(cancellation)?;
    let mut bytes=Vec::new();
    bytes.try_reserve_exact(length).map_err(|_|io::Error::other("Cannot allocate byte window"))?;
    bytes.resize(length,0);
    let mut filled=0;
    #[cfg(not(any(unix,windows)))]
    file.seek(SeekFrom::Start(start))?;
    while filled<length {
        check_cancelled(cancellation)?;
        let end=filled.saturating_add(64*1024).min(length);
        let offset=start.checked_add(filled as u64).ok_or_else(||io::Error::other("Byte offset overflow"))?;
        #[cfg(unix)]
        let read=std::os::unix::fs::FileExt::read_at(file,&mut bytes[filled..end],offset);
        #[cfg(windows)]
        let read=std::os::windows::fs::FileExt::seek_read(file,&mut bytes[filled..end],offset);
        #[cfg(not(any(unix,windows)))]
        let read={let _=offset;file.read(&mut bytes[filled..end])};
        match read {
            Ok(0)=>break,
            Ok(n)=>filled+=n,
            Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
            Err(e)=>return Err(e),
        }
    }
    check_cancelled(cancellation)?;
    bytes.truncate(filled);
    Ok(bytes)
}

fn read_bytes(
    path: &Path,
    offset: u64,
    requested: Option<usize>,
    budget: FileBudget,
    units: usize,
    cancellation: &CancellationToken,
) -> io::Result<(String, bool)> {
    read_bytes_opened(File::open(path)?, offset, requested, budget, units, cancellation)
}

fn read_bytes_opened(
    mut file: File,
    offset: u64,
    requested: Option<usize>,
    budget: FileBudget,
    units: usize,
    cancellation: &CancellationToken,
) -> io::Result<(String, bool)> {
    let total = file.metadata()?.len();
    let start = offset.min(total);
    let limit = requested
        .unwrap_or(budget.max_bytes)
        .min(budget.max_bytes)
        .min(units);
    if limit == 0 && start < total {
        return Err(io::Error::other("The file byte budget is zero"));
    }
    // Look ahead by one UTF-8 codepoint, so pages do not split valid characters.
    let length=limit.saturating_add(4).min(usize::try_from(total-start).unwrap_or(usize::MAX));
    let bytes=read_window(&mut file,start,length,cancellation)?;
    format_byte_window(&bytes,start,total,limit,units,cancellation)
}

fn format_byte_window(bytes:&[u8],start:u64,total:u64,limit:usize,units:usize,cancellation:&CancellationToken)->io::Result<(String,bool)> {
    check_cancelled(cancellation)?;
    if limit==0 && start<total {return Err(io::Error::other("The file byte budget is zero"));}
    // Keep the validated string through budget fitting and rendering. Only
    // malformed source or a split scalar at the requested edge needs the
    // original byte-oriented fallback.
    let candidate = &bytes[..bytes.len().min(limit)];
    let (count, text) = match std::str::from_utf8(candidate) {
        Ok(text) => {
            let count = fitting_text_prefix(text, units);
            (count, std::borrow::Cow::Borrowed(&text[..count]))
        }
        Err(error) => {
            let count = if error.error_len().is_none() {
                error.valid_up_to()
            } else {
                candidate.len()
            };
            let count = fitting_prefix(&candidate[..count], units);
            (count, String::from_utf8_lossy(&candidate[..count]))
        }
    };
    if count == 0 && !bytes.is_empty() {
        return Err(io::Error::other(
            "The output budget cannot fit the next character; increase byte_limit or the server output budget",
        ));
    }
    let end = start + count as u64;
    let more = end < total;
    let next = if more {
        format!("; next byte_offset={end}")
    } else {
        String::new()
    };
    Ok((
        format!(
            "{}\n\n(showing bytes {start}-{end} of {total}{next})",
            text
        ),
        more,
    ))
}

struct ScannedLine {
    length: usize,
    newline: bool,
    partial: bool,
}

// read_until/read_line can allocate an entire minified line. This scanner
// consumes fixed-size buffers and retains only the requested prefix in a
// scratch buffer shared by all lines in a page.
fn scan_line(
    reader: &mut impl BufRead,
    prefix: &mut Vec<u8>,
    retain: usize,
    stop_after_prefix: bool,
    cancellation: &CancellationToken,
) -> io::Result<Option<ScannedLine>> {
    prefix.clear();
    let mut line = ScannedLine {
        length: 0,
        newline: false,
        partial: false,
    };
    loop {
        check_cancelled(cancellation)?;
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok((line.length > 0).then_some(line));
        }
        // One byte beyond the retained prefix proves this line cannot
        // fit. For uncounted pages, never read the rest of a huge line
        // merely to produce a continuation pointing into its prefix.
        let chunk = if stop_after_prefix {
            &chunk[..chunk.len().min(retain.saturating_sub(prefix.len()).saturating_add(1))]
        } else { chunk };
        let end = memchr::memchr(b'\n', chunk);
        let length = end.unwrap_or(chunk.len());
        let keep = length.min(retain.saturating_sub(prefix.len()));
        prefix.extend_from_slice(&chunk[..keep]);
        line.length = line.length.saturating_add(length);
        line.newline = end.is_some();
        reader.consume(length + usize::from(line.newline));
        if line.newline {
            return Ok(Some(line));
        }
        if stop_after_prefix && line.length>retain {
            line.partial=true;
            return Ok(Some(line));
        }
    }
}

// At a line boundary, the remaining split count is the number of newlines
// plus one. An empty suffix only contributes a line after a trailing newline.
fn count_remaining_lines(reader: &mut impl BufRead, trailing_empty: bool, cancellation: &CancellationToken) -> io::Result<usize> {
    let mut count = 0usize;
    let mut any_bytes = false;
    loop {
        check_cancelled(cancellation)?;
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok(count.saturating_add(usize::from(any_bytes || trailing_empty)));
        }
        any_bytes = true;
        count = count.saturating_add(memchr::memchr_iter(b'\n', chunk).count());
        let len = chunk.len();
        reader.consume(len);
    }
}

// The caller already counted the current buffer. For deep offsets, use
// bulk newline counts to narrow the search before walking individual hits.
fn newline_position(mut chunk: &[u8], mut ordinal: usize) -> usize {
    let mut base = 0;
    while ordinal >= 128 && chunk.len() > 1024 {
        let middle = chunk.len() / 2;
        let (left, right) = chunk.split_at(middle);
        let before = memchr::memchr_iter(b'\n', left).count();
        if ordinal < before {
            chunk = left;
        } else {
            chunk = right;
            ordinal -= before;
            base += middle;
        }
    }
    base + memchr::memchr_iter(b'\n', chunk).nth(ordinal).unwrap()
}

// Skip complete lines in buffered blocks; account for the final logical
// line (including an empty trailing line) if the offset is beyond EOF.
fn skip_lines(reader: &mut impl BufRead, offset: usize, cancellation: &CancellationToken) -> io::Result<(usize, u64, bool)> {
    let mut skipped = 0usize;
    let mut position = 0u64;
    while skipped < offset {
        check_cancelled(cancellation)?;
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok((skipped.saturating_add(1), position, false));
        }
        let remaining = offset - skipped;
        let newlines = memchr::memchr_iter(b'\n', chunk).count();
        let len = if newlines >= remaining {
            newline_position(chunk, remaining - 1) + 1
        } else {
            chunk.len()
        };
        skipped += newlines.min(remaining);
        position = position.saturating_add(len as u64);
        reader.consume(len);
    }
    Ok((skipped, position, true))
}

fn read_lines(
    path: &Path,
    file_len:u64,
    offset: usize,
    requested: Option<usize>,
    budget: FileBudget,
    units: usize,
    count_total: bool,
    cancellation: &CancellationToken,
) -> io::Result<(String, bool)> {
    read_lines_opened(File::open(path)?, file_len, offset, requested, budget, units, count_total, cancellation)
}

fn read_lines_opened(
    mut file: File,
    file_len: u64,
    offset: usize,
    requested: Option<usize>,
    budget: FileBudget,
    units: usize,
    count_total: bool,
    cancellation: &CancellationToken,
) -> io::Result<(String, bool)> {
    // A fresh descriptor starts at zero. Small files need neither the
    // checkpoint cache's metadata probe nor a separate seek syscall.
    // If a file grows after stat, the ordinary reader still reads to EOF.
    if file_len<1024*1024 {
        let capacity=file_len.clamp(4096,64*1024) as usize;
        let mut reader=BufReader::with_capacity(capacity,&mut file);
        return render_line_page(&mut reader,offset,requested,budget,units,count_total,None,(0,0),cancellation);
    }
    let index = super::line_index::lookup(&mut file, count_total, cancellation)?;
    let result = read_lines_from(&mut file, offset, requested, budget, units, count_total, index.as_deref(), cancellation)?;
    if let Some(index) = index
        && !index.still_current(&file)?
    {
        // A writer changed the file during this read. Retry without offsets
        // from the old snapshot rather than returning stale line numbers.
        return read_lines_from(&mut file, offset, requested, budget, units, count_total, None, cancellation);
    }
    Ok(result)
}

fn read_lines_from(
    file: &mut (impl Read + Seek),
    offset: usize,
    requested: Option<usize>,
    budget: FileBudget,
    units: usize,
    count_total: bool,
    index: Option<&super::line_index::LineIndex>,
    cancellation: &CancellationToken,
) -> io::Result<(String, bool)> {
    let (base_line, base_pos) = index.map(|i| i.checkpoint(offset)).unwrap_or((0, 0));
    file.seek(SeekFrom::Start(base_pos))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    render_line_page(&mut reader,offset,requested,budget,units,count_total,index.map(|i|i.total),(base_line,base_pos),cancellation)
}

fn render_line_page(
    mut reader:&mut impl BufRead,offset:usize,requested:Option<usize>,budget:FileBudget,units:usize,
    count_total:bool,known_total:Option<usize>,(base_line,base_pos):(usize,u64),
    cancellation:&CancellationToken,
)->io::Result<(String,bool)>{
    let limit = requested.unwrap_or(budget.max_lines).min(budget.max_lines);
    let (skipped, bytes_skipped, mut trailing_empty) = skip_lines(&mut reader, offset - base_line, cancellation)?;
    let mut total = base_line.saturating_add(skipped);
    let mut position = base_pos.saturating_add(bytes_skipped);
    let mut kept = 0;
    let mut numbered = String::new();
    let mut prefix = Vec::new();
    let mut bytes = 0usize;
    let mut used_units = 0usize;
    let mut cut = false;
    let mut partial_byte = None;
    let mut total_known = true;
    loop {
        check_cancelled(cancellation)?;
        if cut || (total >= offset && kept >= limit) {
            if count_total {
                total = if let Some(known) = known_total {
                    known
                } else {
                    total.saturating_add(count_remaining_lines(&mut reader, trailing_empty, cancellation)?)
                };
            } else {
                total_known = reader.fill_buf()?.is_empty() && !trailing_empty;
            }
            break;
        }
        let selected = total >= offset && kept < limit && !cut;
        let retain = if selected {
            budget
                .max_bytes
                .saturating_sub(bytes)
                .min(units)
                .saturating_add(4)
        } else {
            0
        };
        // Most source lines are complete within the existing read buffer.
        // Render those directly instead of copying each into the long-line
        // scratch buffer. Leave the reader untouched on a non-fitting line
        // so the original bounded continuation path handles it.
        if selected {
            let chunk=reader.fill_buf()?;
            if let Some(end)=memchr::memchr(b'\n',&chunk[..chunk.len().min(retain.saturating_add(1)).min(64*1024)]) {
                let text=String::from_utf8_lossy(&chunk[..end]);
                let line_number=total+1;
                let overhead=line_number.max(1).ilog10() as usize+5;
                let cost=escaped_bytes(&text).saturating_add(overhead);
                if bytes.saturating_add(text.len()).saturating_add(1)<=budget.max_bytes &&
                    used_units.saturating_add(cost)<=units {
                    bytes+=text.len()+1;
                    used_units+=cost;
                    if kept>0{numbered.push('\n');}
                    write!(numbered,"{line_number}\t{text}").unwrap();
                    kept+=1;
                    total+=1;
                    position=position.saturating_add(end as u64+1);
                    trailing_empty=true;
                    reader.consume(end+1);
                    continue;
                }
            }
        }
        let line = match scan_line(&mut reader, &mut prefix, retain, selected && (!count_total || known_total.is_some()), cancellation)? {
            Some(line) => {
                trailing_empty = line.newline;
                line
            }
            None if trailing_empty => {
                trailing_empty = false;
                ScannedLine {
                    length: 0,
                    newline: false,
                    partial: false,
                }
            }
            None => break,
        };
        if selected {
            let line_number = total + 1;
            // Decimal digits, the escaped tab, and the existing two-byte
            // per-row allowance in addition to the escaped body string.
            let overhead = line_number.max(1).ilog10() as usize + 5;
            let fitting = if line.length == prefix.len() {
                let text = String::from_utf8_lossy(&prefix);
                let cost = escaped_bytes(&text).saturating_add(overhead);
                (bytes.saturating_add(text.len()).saturating_add(1) <= budget.max_bytes
                    && used_units.saturating_add(cost) <= units).then_some((text, cost))
            } else {
                None
            };
            if let Some((text, cost)) = fitting {
                bytes += text.len() + 1;
                used_units += cost;
                if kept > 0 {
                    numbered.push('\n');
                }
                write!(numbered, "{line_number}\t{text}").unwrap();
                kept += 1;
            } else {
                cut = true;
                if kept == 0 {
                    let count = prefix_len(&prefix, budget.max_bytes);
                    let count = fitting_prefix(&prefix[..count], units.saturating_sub(overhead));
                    if count == 0 && line.length > 0 {
                        return Err(io::Error::other(
                            "The file byte or model output budget cannot fit the next character; increase the server budget",
                        ));
                    }
                    write!(numbered, "{line_number}\t{}", String::from_utf8_lossy(&prefix[..count])).unwrap();
                    kept += 1;
                    partial_byte = Some(position + count as u64);
                }
            }
        }
        total += 1;
        position = position
            .saturating_add(line.length as u64)
            .saturating_add(u64::from(line.newline));
        if line.partial {
            debug_assert!(cut);
            if count_total {
                total=known_total.expect("partial line requires a known total or an uncounted page");
            } else { total_known=false; }
            break;
        }
    }
    let start = offset.min(total);
    let end = start + kept;
    if start == 0 && end == total && !cut && total_known {
        return Ok((numbered, false));
    }
    write!(numbered, "\n\n(showing lines {}-{end}", start + 1).unwrap();
    if total_known {
        write!(numbered, " of {total}").unwrap();
    } else {
        numbered.push_str("; total not counted");
    }
    if cut {
        numbered.push_str(", cut at the byte budget or model output budget");
    }
    if let Some(next) = partial_byte {
        write!(numbered, " — line is partial; call again with byte_offset={next} for the rest").unwrap();
    } else if end < total || !total_known {
        write!(numbered, " — call again with offset={end} for the rest").unwrap();
    }
    numbered.push(')');
    Ok((numbered, true))
}

#[cfg(test)]
mod tests {
    use super::{count_remaining_lines, escaped_bytes, fitting_prefix};

    #[tokio::test]
    async fn reference_reads_are_opt_in_and_do_not_grant_writes() {
        use super::*;
        use crate::tools::write_file::WriteFile;
        use crate::tools::apply_patch::ApplyPatch;
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        let reference = root.path().join("reference");
        std::fs::create_dir(&work).unwrap();
        std::fs::create_dir(&reference).unwrap();
        let file = reference.join("fixture.txt");
        std::fs::write(&file, "hello\nworld\n").unwrap();
        let mut config = crate::config::default_config(work);
        let session = SessionState::new();
        let request = json!({"path": file});
        assert!(ReadFile.call(request.clone(), &config, &session).await.is_error);
        config.read_only_roots = crate::safe_path::open_read_only_roots(vec![reference.to_string_lossy().into_owned()]).unwrap();
        let result = ReadFile.call(request.clone(), &config, &session).await;
        assert!(!result.is_error, "{}", result.joined_text());
        assert!(result.joined_text().contains("1\thello"));
        let result = ReadFile.call(json!({"path": file, "byte_offset": 6, "byte_limit": 5}), &config, &session).await;
        assert!(!result.is_error, "{}", result.joined_text());
        assert!(result.joined_text().starts_with("world"));
        let batch = crate::tools::read_files::ReadFiles.call(json!({"files":[request]}), &config, &session).await;
        assert!(!batch.is_error, "{}", batch.joined_text());
        assert!(batch.joined_text().contains("1\thello"));
        let listing = crate::tools::list_directory::ListDirectory.call(json!({"path":reference}), &config, &session).await;
        assert!(!listing.is_error, "{}", listing.joined_text());
        assert_eq!(listing.joined_text(), "file\t12B\tfixture.txt");
        assert!(WriteFile.call(json!({"path":file,"content":"replacement"}), &config, &session).await.is_error);
        assert!(ApplyPatch.call(json!({"input":format!("*** Begin Patch\n*** Update File: {}\n@@\n-hello\n+replacement\n*** End Patch\n", file.display())}), &config, &session).await.is_error);
        assert_eq!(std::fs::read_to_string(file).unwrap(), "hello\nworld\n");
    }

    #[test]
    fn dense_line_seek_retains_exact_buffer_offsets() {
        use super::skip_lines;
        use std::io::{BufRead, BufReader};
        use tokio_util::sync::CancellationToken;

        let mut source = b"line\r\n\n".repeat(25_000);
        source.extend_from_slice(b"last");
        let mut expected = source.iter().enumerate().filter_map(|(i, &byte)|
            (byte == b'\n').then_some(i + 1)).collect::<Vec<_>>();
        expected.insert(0, 0);
        for capacity in [1023, 1024, 1025, 8193, 65_536] {
            for offset in [0, 1, 128, 129, 170, 171, 2048, 18_724, 18_725, 32_768, 50_000] {
                let mut reader = BufReader::with_capacity(capacity, source.as_slice());
                let byte = expected[offset];
                assert_eq!(skip_lines(&mut reader, offset, &CancellationToken::new()).unwrap(),
                    (offset, byte as u64, true));
                assert_eq!(reader.fill_buf().unwrap()[0], source[byte]);
            }
        }
    }

    #[cfg(any(target_os="macos",target_os="linux",windows))]
    #[tokio::test]
    async fn native_async_byte_windows_match_portable_and_validate_arguments() {
        use super::*;
        let root=tempfile::tempdir().unwrap();
        let bytes=b"abc\r\n\xc3\xa9\xff\nlast".repeat(32768);
        std::fs::write(root.path().join("a"),&bytes).unwrap();
        std::fs::write(root.path().join("empty"),[]).unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.output.max_file_bytes=Some(256*1024);
        cfg.output.max_tool_output_tokens=Some(65536);
        for (path,offset,limit) in [("a",0,1),("a",4,3),("a",5,2),("a",7,8),("a",12345,131072),("a",bytes.len() as u64-1,100),("a",u64::MAX,8),("empty",0,1)] {
            let args=json!({"path":path,"byte_offset":offset,"byte_limit":limit});
            let normal=read_file(args.clone(),&cfg,CancellationToken::new()).await;
            let mut native_args=args;
            native_args["native_async"]=json!(true);
            let native=tokio::time::timeout(std::time::Duration::from_secs(5),read_file(native_args,&cfg,CancellationToken::new())).await.unwrap();
            #[cfg(target_os="linux")]
            if native.is_error&&super::super::native_file_io::unavailable_may_skip(&native.joined_text()){eprintln!("Native io_uring unavailable in this test environment");return;}
            assert!(!native.is_error,"{}",native.joined_text());
            assert_eq!(native.joined_text(),normal.joined_text());
            assert_eq!(native.audit.truncated,normal.audit.truncated);
        }
        for args in [json!({"path":"a","native_async":true}),json!({"path":"a","byte_offset":0,"limit":1,"native_async":true}),json!({"path":"../outside","byte_offset":0,"native_async":true}),json!({"path":"a","byte_offset":0,"byte_limit":0,"native_async":true}),json!({"path":"a","byte_offset":0,"native_async":1})] {
            assert!(read_file(args,&cfg,CancellationToken::new()).await.is_error);
        }
        let token=CancellationToken::new();token.cancel();
        assert!(read_file(json!({"path":"a","byte_offset":0,"native_async":true}),&cfg,token).await.is_error);
        cfg.inspection_snapshots=Some(std::sync::Arc::new(super::super::project_context::SharedSnapshots::new(cfg.work_dir.clone())));
        assert!(read_file(json!({"path":"a","byte_offset":0,"native_async":true}),&cfg,CancellationToken::new()).await.is_error);
    }

    #[test]
    fn escaped_size_matches_serde_for_controls_and_unicode() {
        let controls: String = (0..=127).map(|c| char::from_u32(c).unwrap()).collect();
        for text in ["", controls.as_str(), "é漢😀\n\t\\\""] {
            assert_eq!(escaped_bytes(text), serde_json::to_string(text).unwrap().len());
        }
    }

    #[test]
    fn remaining_count_handles_line_boundaries_and_small_buffers() {
        for text in ["", "x", "x\n", "\n", "\n\n", "x\ny\n", "x\ny"] {
            for trailing in [false, true] {
                let mut reader = std::io::BufReader::with_capacity(2, text.as_bytes());
                let expected = if text.is_empty() { usize::from(trailing) } else { text.split('\n').count() };
                assert_eq!(count_remaining_lines(&mut reader, trailing, &tokio_util::sync::CancellationToken::new()).unwrap(), expected);
            }
        }
    }

    #[test]
    fn uncounted_oversized_line_stops_at_the_page_budget(){
        use super::*;
        let token=CancellationToken::new();
        let mut body=b"first\n".to_vec();
        body.extend_from_slice("é🚀".repeat(300_000).as_bytes());
        body.extend_from_slice(b"\nlast\n");
        let budget=FileBudget{max_lines:3,max_bytes:128};
        let mut reader=io::Cursor::new(&body);
        let (actual,cut)=render_line_page(&mut reader,1,Some(1),budget,256,false,None,(0,0),&token).unwrap();
        assert!(cut);
        let (prefix,footer)=actual.split_once("\n\n(showing lines ").unwrap();
        let payload=prefix.strip_prefix("2\t").unwrap();
        assert_eq!(payload.as_bytes(),&body[6..6+payload.len()]);
        assert!(footer.contains("total not counted"));
        assert!(footer.contains(&format!("byte_offset={}",6+payload.len())));
        assert!(reader.position()<=6+133,"read {} bytes for a 128 byte page",reader.position());
        let mut complete=io::Cursor::new(&body);
        let (exact,_)=render_line_page(&mut complete,1,Some(1),budget,256,true,None,(0,0),&token).unwrap();
        assert!(exact.contains("of 4"));
        assert_eq!(complete.position(),body.len() as u64);
        // When a prior line fits, the continuation is a line offset, not
        // a partial byte window inside a line that wasn't emitted.
        let mut reader=io::Cursor::new(&body);
        let (page,cut)=render_line_page(&mut reader,0,Some(3),budget,256,false,None,(0,0),&token).unwrap();
        assert!(cut&&page.starts_with("1\tfirst\n\n")&&page.contains("offset=1 for the rest"));
        assert!(reader.position()<=139);
    }

    #[test]
    fn small_file_and_retained_slice_pages_match_original_reader(){
        use super::*;
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("source");let token=CancellationToken::new();
        for bytes in [Vec::new(),b"a\r\n\xff\nlast\n".to_vec(),b"line\n".repeat(1700),vec![b'x';131072]]{
            std::fs::write(&path,&bytes).unwrap();
            for offset in [0,1,12,1699,4000]{for total in [false,true]{for limit in [0,1,4]{
                let budget=FileBudget{max_lines:4,max_bytes:128};
                let expected=read_lines_from(&mut io::Cursor::new(&bytes),offset,Some(limit),budget,256,total,None,&token).unwrap();
                let actual=read_lines(&path,bytes.len() as u64,offset,Some(limit),budget,256,total,&token).unwrap();
                let retained=render_line_page(&mut &bytes[..],offset,Some(limit),budget,256,total,None,(0,0),&token).unwrap();
                assert_eq!(actual,expected);assert_eq!(retained,expected);
            }}}
        }
    }

    #[test]
    fn borrowed_lines_match_fragmented_reader_across_budgets(){
        use super::*;
        let token=CancellationToken::new();
        let input=b"\nplain\n\xff\xe2\x82\xac\r\nquote\"\\\t\nlonger line that may be cut\nlast\n";
        for offset in [0,1,2,4,6,7,20]{
            for limit in [0,1,3,10]{
                for max_bytes in [1,4,12,64,128]{
                    for units in [8,16,27,100,512]{
                        for count_total in [false,true]{
                            let run=|capacity|{
                                let mut reader=io::BufReader::with_capacity(capacity,&input[..]);
                                render_line_page(&mut reader,offset,Some(limit),FileBudget{max_lines:10,max_bytes},
                                    units,count_total,None,(0,0),&token).map_err(|e|e.to_string())
                            };
                            assert_eq!(run(128),run(1),"offset={offset} limit={limit} bytes={max_bytes} units={units} total={count_total}");
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn numbered_pages_keep_exact_escaped_budget_and_continuation() {
        use super::{CancellationToken, FileBudget, read_lines_from};

        let input = "\n".repeat(8) + "😀\t\"\nCafé\nlast";
        let file_budget = FileBudget { max_lines: 2, max_bytes: input.len() };
        let quote_size = |row| serde_json::to_vec(&row).unwrap().len() + 2;
        let units = quote_size("9\t😀\t\"") + quote_size("10\tCafé");
        let token = CancellationToken::new();
        let read = |units| {
            read_lines_from(
                &mut std::io::Cursor::new(input.as_bytes()),
                8, Some(2), file_budget, units, true, None, &token,
            ).unwrap()
        };

        assert_eq!(read(units), (
            "9\t😀\t\"\n10\tCafé\n\n(showing lines 9-10 of 11 — call again with offset=10 for the rest)".into(),
            true,
        ));
        assert_eq!(read(units - 1), (
            "9\t😀\t\"\n\n(showing lines 9-9 of 11, cut at the byte budget or model output budget — call again with offset=9 for the rest)".into(),
            true,
        ));
    }

    #[test]
    fn utf8_prefix_fitting_does_not_reject_a_complete_character_that_fits() {
        assert_eq!(fitting_prefix("é".as_bytes(), 4), 2);
        assert_eq!(fitting_prefix("é".as_bytes(), 3), 0);
        assert_eq!(fitting_prefix("😀".as_bytes(), 6), 4);
        assert_eq!(fitting_prefix(b"\xffx", 5), 1);
        assert_eq!(fitting_prefix(b"\t", 4), 1);
    }
    #[test]
    fn fitting_prefix_matches_independent_json_encoding_for_all_budgets() {
        for bytes in [b"abc\t\n\"\\\x01".as_slice(),"é漢😀\t\n".as_bytes(),b"a\xff\xe2\x82\xac\x80z".as_slice()] {
            for units in 0..=64 {
                let count=fitting_prefix(bytes,units);
                assert!(count<=bytes.len());
                if count>0 {assert!(serde_json::to_string(&String::from_utf8_lossy(&bytes[..count])).unwrap().len()<=units);}
                if let Ok(text)=std::str::from_utf8(bytes) {
                    let expected=(0..=bytes.len()).filter(|&end|text.is_char_boundary(end))
                        .filter(|&end|serde_json::to_string(&text[..end]).unwrap().len()<=units).max().unwrap_or(0);
                    assert_eq!(count,expected);
                }
            }
        }
    }
    #[test]
    fn clipped_pages_match_serde_across_simd_blocks() {
        let text="x".repeat(4095)+&"🦀é漢\t\n\u{0001}\\\"".repeat(1200);
        for units in [0,1,2,3,4094,4095,4096,4097,4098,4099,4100,4101,4102,8191,8192,8193,12000,16000,32768,65536] {
            let count=fitting_prefix(text.as_bytes(),units);
            assert!(text.is_char_boundary(count));
            if count>0 {assert!(serde_json::to_string(&text[..count]).unwrap().len()<=units);}
            if let Some(next)=text[count..].chars().next(){assert!(serde_json::to_string(&text[..count+next.len_utf8()]).unwrap().len()>units);}
        }
        let mut invalid=text.into_bytes();invalid.extend_from_slice(b"\xff\xe2\x82z");
        for units in [4097,8192,16000,65536]{
            let count=fitting_prefix(&invalid,units);
            assert!(serde_json::to_string(&String::from_utf8_lossy(&invalid[..count])).unwrap().len()<=units);
        }
    }
    #[test]
    fn byte_window_preserves_reference_rendering_for_valid_and_invalid_bytes() {
        let token = tokio_util::sync::CancellationToken::new();
        for bytes in [
            b"".as_slice(),
            b"plain ASCII\t\n\x01".as_slice(),
            "aé漢🦀\n\t\"".as_bytes(),
            b"a\xff\xe2\x82z".as_slice(),
            b"\xf0\x9f\xa6".as_slice(),
        ] {
            for limit in 1..=bytes.len()+1 {
                for units in 0..=64 {
                    let count = super::prefix_len(bytes, limit);
                    let count = fitting_prefix(&bytes[..count], units);
                    let actual = super::format_byte_window(bytes, 7, 7+bytes.len() as u64, limit, units, &token);
                    if count == 0 && !bytes.is_empty() {
                        assert!(actual.is_err());
                        continue;
                    }
                    let end = 7+count as u64;
                    let total = 7+bytes.len() as u64;
                    let more = end < total;
                    let next = if more { format!("; next byte_offset={end}") } else { String::new() };
                    let expected = format!("{}\n\n(showing bytes 7-{end} of {total}{next})", String::from_utf8_lossy(&bytes[..count]));
                    assert_eq!(actual.unwrap(), (expected, more));
                }
            }
        }
    }

    #[test]
    fn positional_window_handles_short_reads_offsets_and_cancellation() {
        let mut file=tempfile::tempfile().unwrap();
        let body:Vec<u8>=(0..150_000).map(|i|(i%251) as u8).collect();
        use std::io::Write;
        file.write_all(&body).unwrap();
        let token=tokio_util::sync::CancellationToken::new();
        assert_eq!(super::read_window(&mut file,17,70_000,&token).unwrap(),body[17..70_017]);
        assert_eq!(super::read_window(&mut file,149_990,40,&token).unwrap(),body[149_990..]);
        assert!(super::read_window(&mut file,160_000,4,&token).unwrap().is_empty());
        token.cancel();
        assert!(super::read_window(&mut file,0,1,&token).is_err());
    }
}

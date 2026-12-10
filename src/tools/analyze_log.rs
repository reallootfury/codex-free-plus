//! Bounded, evidence-preserving triage of compiler, linker and crash logs.
use crate::{
    exec_sessions::SessionState,
    output_budget::{compact_json_bytes, tool_output_token_budget},
    safe_path::resolve_safe_path,
    tool::{Tool, ToolRequestContext},
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    path::Path,
    sync::OnceLock,
};
use tokio_util::sync::CancellationToken;

pub struct AnalyzeLog;
const MAX_SCAN: u64 = 64 * 1024 * 1024;
const MAX_LINE: usize = 8192;
const MAX_DIAGNOSTICS: usize = 128;
const MAX_PREVIEW: usize = 2048;

struct Patterns {
    compiler: regex::Regex,
    set: regex::RegexSet,
    ascii_admission: aho_corasick::AhoCorasick,
}
const DIAGNOSTIC_PATTERNS: [&str; 7] = [
    r"(?i)^(.+?):([0-9]+)(?::([0-9]+))?:\s*(?:fatal\s+)?error:",
    r"^error(?:\[E[0-9]+\])?:\s",
    r"(?i)(undefined reference to|undefined symbols for architecture|unresolved external symbol|duplicate symbol|multiple definition of|cannot find -l|library not found for|symbol\(s\) not found|relocation truncated to fit|relocation .* against|ld: (?:error:|file not found)|dyld(?:\[[0-9]+\])?:)",
    r"(?i)^(?:ninja: (?:build stopped|error:)|(?:g?make)(?:\[[0-9]+\])?: \*\*\*|error: (?:could not compile|aborting due to)|collect2: error:|clang(?:\+\+)?: error: linker command failed|ld: symbol\(s\) not found|BUILD FAILED|CMake Error:|CMake Error at )",
    r#"(?i)^\s*(?:Exception Type:|Exception Codes:|Termination Reason:|Triggered by Thread:|Crashed Thread:|Thread [0-9]+ Crashed:|Fatal signal [0-9]+|panic(?:\([^)]*\))?:|thread .* panicked at|(?:segmentation fault|bus error)(?:\s|$)|"exception"\s*:|"termination"\s*:)"#,
    r"^\s*(?:#[0-9]+\s+(?:0x[0-9a-fA-F]+|pc\s)|[0-9]+\s+\S+\s+0x[0-9a-fA-F]+)",
    r"(?i)(?:^warning(?:\[[^]]+\])?:|:[0-9]+(?::[0-9]+)?:\s*warning:|^CMake Warning)",
];
// Each ASCII diagnostic alternative above requires at least one of
// these literals. A hit is only permission to run the exact regex set,
// never a diagnostic classification. Non-ASCII lines retain the full
// Unicode-aware regex path (case folding and whitespace can differ).
const ASCII_DIAGNOSTIC_MARKERS: &[&str] = &[
    "error", "reference", "symbol", "definition", "cannot find",
    "library not found", "file not found", "relocation", "dyld", "build stopped", "***",
    "build failed", "exception", "termination", "thread", "fatal signal",
    "panic", "segmentation fault", "0x", "pc", "warning",
];
fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(||Patterns{
        compiler: regex::Regex::new(DIAGNOSTIC_PATTERNS[0]).unwrap(),
        set: regex::RegexSet::new(DIAGNOSTIC_PATTERNS).unwrap(),
        ascii_admission: aho_corasick::AhoCorasick::builder()
            .ascii_case_insensitive(true).build(ASCII_DIAGNOSTIC_MARKERS).unwrap(),
    })
}
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum DiagnosticKind {
    Compiler,
    Summary,
    Linker,
    Crash,
    Frame,
    Warning,
}

impl DiagnosticKind {
    const ALL: [Self; 6] = [Self::Compiler, Self::Summary, Self::Linker, Self::Crash, Self::Frame, Self::Warning];

    fn label(self) -> &'static str {
        match self {
            Self::Compiler => "compiler_error",
            Self::Summary => "build_summary",
            Self::Linker => "linker_error",
            Self::Crash => "crash",
            Self::Frame => "stack_frame",
            Self::Warning => "warning",
        }
    }
}

fn classify(line: &str) -> Option<(DiagnosticKind, Option<Value>)> {
    let p = patterns();
    if !p.ascii_admission.is_match(line) && line.is_ascii() {
        return None;
    }
    let matched=p.set.matches(line);
    if matched.matched(0) && let Some(c) = p.compiler.captures(line) {
        return Some((
            DiagnosticKind::Compiler,
            Some(
                json!({"file":&c[1],"line":c[2].parse::<u64>().ok(),"column":c.get(3).and_then(|v|v.as_str().parse::<u64>().ok())}),
            ),
        ));
    }
    // The generic shutdown markers are deliberately distinguished from
    // the underlying compiler or linker errors. CMake Error is a primary diagnostic.
    if matched.matched(3) && !line.starts_with("CMake Error") {
        return Some((DiagnosticKind::Summary, None));
    }
    if matched.matched(2) {
        return Some((DiagnosticKind::Linker, None));
    }
    if matched.matched(1) || line.starts_with("CMake Error") {
        return Some((DiagnosticKind::Compiler, None));
    }
    if matched.matched(4) {
        return Some((DiagnosticKind::Crash, None));
    }
    if matched.matched(5) {
        return Some((DiagnosticKind::Frame, None));
    }
    if matched.matched(6) {
        return Some((DiagnosticKind::Warning, None));
    }
    None
}

#[cfg(test)]
mod combined_classifier_tests {
    use super::*;
    #[test]
    fn ascii_prefilter_never_rejects_known_regex_alternatives(){
        let p=patterns();
        let witnesses=[
            "a.c:1:2: fatal error: test","error[E1234]: bad","error: aborting due to errors",
            "undefined reference to foo","undefined symbols for architecture arm64",
            "unresolved external symbol foo","duplicate symbol foo","multiple definition of foo",
            "cannot find -lfoo","library not found for -lfoo","symbol(s) not found",
            "relocation truncated to fit","relocation bad against foo","ld: error: nope",
            "ld: file not found","dyld[123]: failed","dyld: failed",
            "ninja: build stopped","ninja: error: failed","gmake[2]: *** Error 1",
            "make: *** stop","collect2: error: ld returned","clang++: error: linker command failed",
            "ld: symbol(s) not found","BUILD FAILED","CMake Error: x","CMake Error at CMakeLists.txt:42",
            "Exception Type: test","Exception Codes: x","Termination Reason: x","Triggered by Thread: 1",
            "Crashed Thread: 1","Thread 1 Crashed:","Fatal signal 11","panic(foo): x",
            "thread 'main' panicked at x","segmentation fault","bus error","\"exception\": x","\"termination\": x",
            "#1 0x123","  #1 pc\t123","1 image 0x123","warning: x","warning[abc]: x",
            "a.c:1:2: warning: x","CMake Warning at x",
        ];
        for line in witnesses{
            assert!(p.set.is_match(line),"{line}");
            assert!(p.ascii_admission.is_match(line),"{line}");
            assert!(classify(line).is_some(),"{line}");
        }
        for line in ["ſegmentation fault","\u{2003}Thread 1 Crashed:","EXCEPTION TYPE: x","panic(K): x"]{
            assert!(p.set.is_match(line),"{line}");
            assert!(classify(line).is_some(),"{line}");
        }
    }
    #[test]
    fn borrowed_log_lines_preserve_fragmented_evidence_and_truncation(){
        let mut body=vec![b'x';65530];
        body.push(b'\n');
        let offset=body.len();
        body.extend_from_slice(b"src/a.c:7:2: error: x\xff\r\n");
        body.extend_from_slice(&vec![b'a';65530]);
        body.push(b'\n');
        let warning=body.len();
        body.extend_from_slice(b"warning: last");
        let page=scan_reader(io::Cursor::new(&body),body.len() as u64,0,MAX_SCAN,8,&CancellationToken::new()).unwrap();
        assert_eq!(page["diagnostic_counts"]["compiler_error"],1);
        assert_eq!(page["diagnostic_counts"]["warning"],1);
        assert_eq!(page["first_candidate"]["byte_offset"],offset);
        assert_eq!(page["first_candidate"]["line"],2);
        assert_eq!(page["diagnostics"][1]["byte_offset"],warning);
        assert_eq!(page["diagnostics"][1]["line"],4);
    }
    #[test]
    fn combined_classifier_matches_sequential_reference() {
        let re:Vec<_>=DIAGNOSTIC_PATTERNS.iter().map(|p|regex::Regex::new(p).unwrap()).collect();
        let reference=|line:&str|->Option<(&'static str,Option<Value>)>{
            if let Some(c)=re[0].captures(line) {
                return Some(("compiler_error",Some(json!({"file":&c[1],"line":c[2].parse::<u64>().ok(),"column":c.get(3).and_then(|v|v.as_str().parse::<u64>().ok())}))));
            }
            if re[3].is_match(line)&&!line.starts_with("CMake Error"){return Some(("build_summary",None));}
            if re[2].is_match(line){return Some(("linker_error",None));}
            if re[1].is_match(line)||line.starts_with("CMake Error"){return Some(("compiler_error",None));}
            for (i,kind) in [(4,"crash"),(5,"stack_frame"),(6,"warning")]{if re[i].is_match(line){return Some((kind,None));}}
            None
        };
        let cases=["ordinary build output", "", "CMake Error extra", "cmake error: x", "CMake Error: undefined reference to foo", "error: aborting due to other errors", "error[E0123]: x", "ERROR: x", "src/é.c:42:7: FATAL ERROR: x", "C:\\src\\main.cpp:7: error: duplicate symbol", "ld: error: undefined reference to foo", "clang++: error: linker command failed", "ninja: error: x", "warning: unused", "warning[foo]: x", "\u{2003}Thread 3 Crashed:", "panic(foo): x", "#0 pc 0000", "3 test 0x0123", "\"exception\": x", "segmentation fault", "warning: undefined reference to foo", "src/x.c:123: warning: x", "src/x.c:18446744073709551616: error: x"];
        for a in cases {for b in cases {for separator in ["", " ", "\t", "\n"] {
            let line=format!("{a}{separator}{b}");assert_eq!(classify(&line).map(|(kind,loc)|(kind.label(),loc)),reference(&line),"{line:?}");
        }}}
    }
    #[test]
    fn first_candidate_survives_full_display_budget_and_duplicates(){
        let text="warning: unused\nwarning: unused\nwarning: other\nsrc/a.c:4:2: error: missing\nsrc/a.c:4:2: error: missing\n";
        let v=scan_reader(io::Cursor::new(text.as_bytes()),text.len() as u64,0,MAX_SCAN,1,&CancellationToken::new()).unwrap();
        assert_eq!(v["diagnostic_counts"]["warning"],3);
        assert_eq!(v["diagnostic_counts"]["compiler_error"],2);
        assert_eq!(v["diagnostics"].as_array().unwrap().len(),1);
        assert_eq!(v["diagnostics"][0]["occurrences"],2);
        assert_eq!(v["omitted_unretained_occurrences"],3);
        assert_eq!(v["first_candidate"]["byte_offset"],text.find("src/a.c").unwrap());
        assert_eq!(v["first_candidate"]["source"]["line"],4);
    }
    #[test]
    fn recent_line_cache_is_exact_bounded_and_adaptive() {
        let mut c=RecentLines::new();
        let (slot,hit)=c.probe(b"warning: repeated",1);assert!(hit.is_none());
        c.remember(slot,b"warning: repeated",LineOutcome::Diagnostic(DiagnosticKind::Warning,Some(7)));
        assert!(matches!(c.probe(b"warning: repeated",2).1,Some(LineOutcome::Diagnostic(DiagnosticKind::Warning,Some(7)))));
        let idx=slot.unwrap();
        c.slots[idx]=Some((b"different".to_vec(),LineOutcome::Noise));
        assert!(c.probe(b"warning: repeated",3).1.is_none());
        assert!(c.probe(&[b'x';513],4).0.is_none());
        let mut c=RecentLines::new();
        for i in 1..=256 {let bytes=i.to_string();let (slot,hit)=c.probe(bytes.as_bytes(),i);assert!(hit.is_none());c.remember(slot,bytes.as_bytes(),LineOutcome::Noise);}
        assert!(c.probe(b"new",257).0.is_none());
        assert!(c.probe(b"new",4352).0.is_some());
    }
    #[test]
    fn repeated_invalid_utf8_and_noise_preserve_counts_and_offsets() {
        let group=b"ordinary\r\nwarning: repeated\r\nsrc/a.c:7: error: \xff\n";
        let bytes=group.repeat(2048);
        let v=scan_reader(io::Cursor::new(&bytes),bytes.len() as u64,0,MAX_SCAN,2,&CancellationToken::new()).unwrap();
        assert_eq!(v["diagnostic_counts"]["warning"],2048);
        assert_eq!(v["diagnostic_counts"]["compiler_error"],2048);
        assert_eq!(v["diagnostics"][0]["occurrences"],2048);
        assert_eq!(v["diagnostics"][1]["occurrences"],2048);
        assert_eq!(v["first_candidate"]["line"],3);
        assert_eq!(v["first_candidate"]["byte_offset"],b"ordinary\r\nwarning: repeated\r\n".len());
        assert_eq!(v["omitted_unretained_occurrences"],0);
    }
}

pub(super) fn first_text_candidate(text: &str) -> Value {
    let mut fallback = None;
    for (index, line) in text.lines().enumerate() {
        if let Some((kind, source)) = classify(line) {
            let result = json!({"line":index+1,"kind":kind.label(),"source":source,"text":line.chars().take(512).collect::<String>(),"scope":"First 16 KiB of retained output; candidate only"});
            if matches!(kind, DiagnosticKind::Compiler | DiagnosticKind::Linker | DiagnosticKind::Crash) {
                return result;
            }
            if kind == DiagnosticKind::Summary && fallback.is_none() {
                fallback = Some(result)
            }
        }
    }
    fallback.unwrap_or(Value::Null)
}
fn preview(text: &str) -> String {
    if text.len() <= MAX_PREVIEW {
        return text.to_owned();
    }
    let mut end = MAX_PREVIEW;
    while !text.is_char_boundary(end) {
        end -= 1
    }
    format!("{} [line preview truncated]", &text[..end])
}
fn open_regular(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Log must be a regular file"));
    }
    Ok(file)
}

// Only scan-local, exact raw-line matches may reuse outcomes. The first
// occurrence always goes through the normal classifier and evidence path.
#[derive(Clone, Copy)]
enum LineOutcome {
    Noise,
    Diagnostic(DiagnosticKind, Option<usize>),
}
struct RecentLines {
    slots: [Option<(Vec<u8>, LineOutcome)>; 64],
    hash: std::collections::hash_map::RandomState,
    attempts: u16,
    hits: u16,
    skip_until: u64,
}
impl RecentLines {
    fn new() -> Self {
        Self { slots: std::array::from_fn(|_| None), hash: Default::default(), attempts: 0, hits: 0, skip_until: 0 }
    }
    fn probe(&mut self, bytes: &[u8], ordinal: u64) -> (Option<usize>, Option<LineOutcome>) {
        use std::hash::BuildHasher;
        if bytes.len() > 512 || ordinal < self.skip_until { return (None, None); }
        let slot = self.hash.hash_one(bytes) as usize % self.slots.len();
        let hit = self.slots[slot].as_ref().filter(|(key, _)| key.as_slice() == bytes).map(|(_, outcome)| *outcome);
        self.attempts += 1;
        self.hits += u16::from(hit.is_some());
        // Avoid repeatedly allocating or hashing mostly unique build lines.
        // Resample later in the same page in case the workload changes.
        if self.attempts == 256 {
            if self.hits < 16 { self.skip_until = ordinal.saturating_add(4096); }
            self.attempts = 0;
            self.hits = 0;
        }
        (Some(slot), hit)
    }
    fn remember(&mut self, slot: Option<usize>, bytes: &[u8], outcome: LineOutcome) {
        if let Some(slot) = slot {
            let entry = self.slots[slot].get_or_insert_with(|| (Vec::new(), LineOutcome::Noise));
            entry.0.clear();
            entry.0.extend_from_slice(bytes);
            entry.1 = outcome;
        }
    }
}
fn scan(
    path: &Path,
    start: u64,
    limit: u64,
    max: usize,
    token: &CancellationToken,
) -> io::Result<Value> {
    let file = open_regular(path)?;
    let size = file.metadata()?.len();
    scan_reader(file,size,start,limit,max,token)
}
fn scan_reader(
    mut file: impl Read+Seek,
    size:u64,
    start:u64,
    limit:u64,
    max:usize,
    token:&CancellationToken,
) -> io::Result<Value>{
    if start > size {
        return Err(io::Error::other("byte_offset outside file"));
    }
    let mut skip_partial = false;
    if start > 0 {
        file.seek(SeekFrom::Start(start - 1))?;
        let mut previous = [0u8; 1];
        file.read_exact(&mut previous)?;
        skip_partial = previous[0] != b'\n';
    }
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file.take(limit));
    let mut offset = start;
    let mut line_start = start;
    let mut retained = Vec::new();
    let mut counts = [0u64; DiagnosticKind::ALL.len()];
    // Accumulate exact counts in a typed slot. Repeated diagnostic
    // lines need not perform two string-keyed JSON map lookups.
    let mut records: Vec<(Value,u64)> = Vec::new();
    let mut seen: HashMap<(DiagnosticKind, String), usize> = HashMap::new();
    let mut first_primary = None;
    let mut first_fallback = None;
    let mut omitted = 0u64;
    let mut lines = 0u64;
    let mut recent = RecentLines::new();
    let mut process = |bytes: &[u8], at: u64, full_len: u64| {
        lines += 1;
        let (slot, cached) = recent.probe(bytes, lines);
        if let Some(outcome) = cached {
            if let LineOutcome::Diagnostic(kind, index) = outcome {
                counts[kind as usize] += 1;
                if let Some(i) = index {
                    records[i].1 += 1;
                } else {
                    omitted += 1;
                }
            }
            return;
        }
        let text = String::from_utf8_lossy(bytes);
        let line = text.trim_end_matches('\r');
        let Some((kind, location)) = classify(line) else {
            recent.remember(slot, bytes, LineOutcome::Noise);
            return;
        };
        counts[kind as usize] += 1;
        let key = (kind, preview(line));
        // Repeated retained diagnostics already supplied their first evidence.
        if let Some(&i) = seen.get(&key) {
            records[i].1 += 1;
            recent.remember(slot, bytes, LineOutcome::Diagnostic(kind, Some(i)));
            return;
        }
        let needs_primary = first_primary.is_none() && matches!(kind, DiagnosticKind::Compiler | DiagnosticKind::Linker | DiagnosticKind::Crash);
        let needs_fallback = first_fallback.is_none() && kind == DiagnosticKind::Summary;
        if records.len() >= max && !needs_primary && !needs_fallback {
            omitted += 1;
            recent.remember(slot, bytes, LineOutcome::Diagnostic(kind, None));
            return;
        }
        let mut record = json!({"kind":kind.label(),"byte_offset":at,"text":key.1,"occurrences":1,"line_truncated":full_len>bytes.len() as u64});
        if start == 0 {
            record["line"] = json!(lines)
        }
        if let Some(location) = location {
            record["source"] = location
        }
        if needs_primary {
            first_primary = Some(record.clone())
        }
        if needs_fallback {
            first_fallback = Some(record.clone())
        }
        if records.len() < max {
            recent.remember(slot, bytes, LineOutcome::Diagnostic(kind, Some(records.len())));
            seen.insert(key, records.len());
            records.push((record,1));
        } else {
            omitted += 1;
            recent.remember(slot, bytes, LineOutcome::Diagnostic(kind, None));
        }
    };
    loop {
        if token.is_cancelled() {
            return Err(io::Error::other("Log analysis cancelled"));
        }
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let mut begin = 0;
        for end in memchr::memchr_iter(b'\n', chunk) {
            if !skip_partial {
                let segment = &chunk[begin..end];
                let full_len = offset + end as u64 - line_start;
                if retained.is_empty() {
                    // Complete lines already live in the reader buffer.
                    process(&segment[..segment.len().min(MAX_LINE)],line_start,full_len);
                } else {
                    retained.extend_from_slice(
                        &segment[..segment.len().min(MAX_LINE.saturating_sub(retained.len()))],
                    );
                    process(&retained,line_start,full_len);
                }
            }
            skip_partial = false;
            retained.clear();
            line_start = offset + end as u64 + 1;
            begin = end + 1;
        }
        if !skip_partial {
            let rest = &chunk[begin..];
            retained.extend_from_slice(
                &rest[..rest.len().min(MAX_LINE.saturating_sub(retained.len()))],
            );
        }
        let len = chunk.len();
        offset += len as u64;
        reader.consume(len);
    }
    // When a page ends inside a line, resume from that line's beginning
    // unless it alone consumed the entire page. In that case skip its tail
    // explicitly on the next page, so even enormous malformed lines progress.
    let mut skipped_oversized = false;
    let next = if offset < size {
        if line_start > start {
            Some(line_start)
        } else {
            skipped_oversized = true;
            Some(offset)
        }
    } else {
        if !skip_partial && line_start < offset {
            process(&retained, line_start, offset - line_start)
        }
        None
    };
    let primary = first_primary.or(first_fallback);
    let counts = DiagnosticKind::ALL.into_iter().filter_map(|kind| {
        let count = counts[kind as usize];
        (count != 0).then(|| (kind.label().to_owned(), json!(count)))
    }).collect::<serde_json::Map<_, _>>();
    let records:Vec<_>=records.into_iter().map(|(mut record,count)|{
        record["occurrences"]=json!(count);
        record
    }).collect();
    Ok(
        json!({"file_bytes":size,"scanned_from":start,"scanned_to":offset,"next_byte_offset":next,"skipped_oversized_line":skipped_oversized,"diagnostic_counts":counts,"first_candidate":primary,"diagnostics":records,"omitted_unretained_occurrences":omitted,"scope":"heuristic text triage; first candidate is not a proven root cause; read original offsets for evidence"}),
    )
}
// Cache only bounded, stable snapshots. Hash and parse the same bytes.
// Source correlation is deliberately performed after cache lookup.
fn scan_cached(path:&Path,start:u64,limit:u64,max:usize,cfg:&AppConfig,token:&CancellationToken,requested:bool)->io::Result<Value>{
    const MAX_CACHE_INPUT:u64=8*1024*1024;
    let cancelled=||io::Error::other("Log analysis cancelled");
    if token.is_cancelled(){return Err(cancelled());}
    if requested && cfg.performance.repository_index {
        let file=open_regular(path)?;
        let before=file.metadata()?;
        if before.len()<=MAX_CACHE_INPUT{
            let mut bytes=Vec::new();
            (&file).take(MAX_CACHE_INPUT+1).read_to_end(&mut bytes)?;
            let after=file.metadata()?;
            if bytes.len() as u64!=before.len() || after.len()!=before.len() || after.modified()?!=before.modified()?{
                return Err(io::Error::other("Log changed during snapshot; retry"));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if before.ctime()!=after.ctime() || before.ctime_nsec()!=after.ctime_nsec(){
                    return Err(io::Error::other("Log changed during snapshot; retry"));
                }
            }
            if token.is_cancelled(){return Err(cancelled());}
            let sha=crate::util::sha256_hex(&bytes);
            let key=crate::util::sha256_hex(json!(["log-analysis-v1",sha,start,limit,max]).to_string().as_bytes());
            if let Ok(Some(mut value))=super::repository_index::log_cache_get(cfg,&key)
                && value["sha256"]==sha && value["file_bytes"]==bytes.len()
                && value["scanned_from"]==start && value["diagnostics"].is_array(){
                if token.is_cancelled(){return Err(cancelled());}
                value["cache_hit"]=json!(true);
                value["cache_stored"]=json!(true);
                return Ok(value);
            }
            let mut value=scan_reader(io::Cursor::new(&bytes),bytes.len() as u64,start,limit,max,token)?;
            value["sha256"]=json!(sha);
            let stored=super::repository_index::log_cache_put(cfg,&key,&value,token).unwrap_or(false);
            if token.is_cancelled(){return Err(cancelled());}
            value["cache_hit"]=json!(false);
            value["cache_stored"]=json!(stored);
            return Ok(value);
        }
    }
    let mut value=scan(path,start,limit,max,token)?;
    if requested{
        value["cache_hit"]=json!(false);
        value["cache_stored"]=json!(false);
    }
    Ok(value)
}
fn render_report(mut value: Value, budget: u64) -> ToolResult {
    // Preserve valid JSON and the input continuation under smaller budgets.
    let bytes = crate::output_budget::approx_bytes_for_tokens(budget);
    let truncated = !value["next_byte_offset"].is_null()
        || value["omitted_unretained_occurrences"]
            .as_u64()
            .unwrap_or(0)
            > 0;
    let text = serde_json::to_string(&value).unwrap();
    if text.len() <= bytes {
        return ToolResult::text(text).with_truncation(truncated);
    }

    // Track the serialized length without the omission count. Each pop
    // removes the record and its separating comma when another record remains.
    const OMITTED_FIELD: &str = "omitted_output_records";
    let mut remaining_bytes = match value.get(OMITTED_FIELD) {
        Some(previous) => text.len() as u64 - compact_json_bytes(previous),
        None => text.len() as u64 + OMITTED_FIELD.len() as u64 + 4,
    };
    drop(text);
    if let Some(diagnostics) = value["diagnostics"].as_array_mut() {
        let mut dropped = 0usize;
        while let Some(record) = diagnostics.pop() {
            dropped += 1;
            remaining_bytes -= compact_json_bytes(&record) + u64::from(!diagnostics.is_empty());
            let report_bytes = remaining_bytes + u64::from(dropped.ilog10() + 1);
            if report_bytes <= bytes as u64 {
                value[OMITTED_FIELD] = json!(dropped);
                let text = serde_json::to_string(&value).unwrap();
                debug_assert_eq!(text.len() as u64, report_bytes);
                return ToolResult::text(text).with_truncation(true);
            }
        }
    }
    let compact = json!({"next_byte_offset":value["next_byte_offset"],"scanned_from":value["scanned_from"],"scanned_to":value["scanned_to"],"first_candidate_byte_offset":value["first_candidate"]["byte_offset"],"truncated":true,"hint":"Increase output_tokens or read_file at the candidate offset."});
    let text = serde_json::to_string(&compact).unwrap();
    if text.len() <= bytes {
        return ToolResult::text(text).with_truncation(true);
    }
    ToolResult::error("Output budget too small to preserve diagnostic continuation")
}
async fn run(args: Value, cfg: &AppConfig, token: CancellationToken) -> ToolResult {
    let _guard = token.clone().drop_guard();
    let Some(path) = args.get("path").and_then(Value::as_str) else {
        return ToolResult::error("path is required");
    };
    let path = match resolve_safe_path(path, &cfg.work_dir, false) {
        Ok(p) => p,
        Err(e) => return ToolResult::error(e),
    };
    let start = args.get("byte_offset").and_then(Value::as_u64).unwrap_or(0);
    let limit = args
        .get("scan_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(MAX_SCAN);
    let max = args
        .get("max_diagnostics")
        .and_then(Value::as_u64)
        .unwrap_or(24);
    if !(1024..=MAX_SCAN).contains(&limit) || !(1..=MAX_DIAGNOSTICS as u64).contains(&max) {
        return ToolResult::error(
            "scan_bytes must be 1024..67108864; max_diagnostics must be 1..128",
        );
    }
    let permit = match cfg.scan_scheduler.acquire(1, &token).await {
        Ok(p) => p,
        Err(e) => return ToolResult::error(e),
    };
    let worker = token.clone();
    let scoped=cfg.clone();
    let requested=args["cache"]==true;
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        scan_cached(&path,start,limit,max as usize,&scoped,&worker,requested)
    })
    .await;
    match result {
        Ok(Ok(mut v)) => {
            if args["correlate_source"] == true {
                let mut seen = std::collections::BTreeSet::new();
                let locations = v["diagnostics"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .chain(std::iter::once(&v["first_candidate"]))
                    .filter_map(|d| {
                        Some((
                            d["source"]["file"].as_str()?.to_owned(),
                            d["source"]["line"].as_u64()?,
                        ))
                    })
                    .filter(|(path, line)| *line > 0 && seen.insert((path.clone(), *line)))
                    .take(4)
                    .collect::<Vec<_>>();
                let mut excerpts = Vec::new();
                let mut scoped = cfg.clone();
                scoped.output.max_tool_output_tokens = Some(tool_output_token_budget(cfg).min(512));
                for (path, line) in locations {
                    if token.is_cancelled() {
                        return ToolResult::error("Log correlation cancelled");
                    }
                    if resolve_safe_path(&path, &cfg.work_dir, false).is_err() {
                        continue;
                    }
                    let r=super::read_file::read_file(json!({"path":path,"offset":line.saturating_sub(3),"limit":5,"count_total":false}),&scoped,token.child_token()).await;
                    excerpts.push(json!({"path":path,"diagnostic_line":line,"error":r.is_error,"current_source":r.joined_text()}));
                }
                v["source_excerpts"] = json!(excerpts);
                v["correlation_scope"] = json!(
                    "Current source excerpts at reported file and line; source may differ from the build that produced the log."
                );
            }
            render_report(v, tool_output_token_budget(cfg))
        }
        Ok(Err(e)) => ToolResult::error(e.to_string()),
        Err(e) => ToolResult::error(e.to_string()),
    }
}
#[async_trait]
impl Tool for AnalyzeLog {
    fn name(&self) -> &'static str {
        "analyze_log"
    }
    fn description(&self) -> String {
        "Analyze an existing text compiler/linker/build/crash log without executing commands. Returns first candidate diagnostic, counts, deduplicated examples and exact original byte offsets for read_file. Optional cache=true stores bounded diagnostic metadata in the enabled private repository index for stable logs up to 8 MiB. Source correlation remains fresh. Heuristic only; bounded scan with next_byte_offset continuation.".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"path":{"type":"string"},"byte_offset":{"type":"integer","minimum":0},"scan_bytes":{"type":"integer","minimum":1024,"maximum":67108864},"max_diagnostics":{"type":"integer","minimum":1,"maximum":128},"cache":{"type":"boolean","description":"Opt in to storing diagnostic text metadata locally for logs up to 8 MiB; hashes current input on each lookup"},"correlate_source":{"type":"boolean","description":"Include current scoped source excerpts for up to four reported file/line locations"}},"required":["path"]})
    }
    async fn call(&self, args: Value, cfg: &AppConfig, _: &SessionState) -> ToolResult {
        run(args, cfg, CancellationToken::new()).await
    }
    async fn call_with_context(
        &self,
        args: Value,
        cfg: &AppConfig,
        _: &SessionState,
        ctx: &ToolRequestContext,
    ) -> ToolResult {
        run(args, cfg, ctx.cancellation.child_token()).await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn log_cache_reuses_content_and_refreshes_source_correlation() {
        let dir=tempfile::tempdir().unwrap();
        let state=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir=Some(state.path().to_string_lossy().into_owned());
        cfg.performance.repository_index=true;
        let log="a.c:1:2: error: old\nException Type: EXC_BAD_ACCESS\n";
        std::fs::write(dir.path().join("build.log"),log).unwrap();
        std::fs::write(dir.path().join("copy.log"),log).unwrap();
        std::fs::write(dir.path().join("a.c"),"int original;\n").unwrap();
        let call=|path:&str,cache:bool|{
            let args=json!({"path":path,"cache":cache,"correlate_source":true});
            async {let r=run(args,&cfg,CancellationToken::new()).await;assert!(!r.is_error,"{}",r.joined_text());serde_json::from_str::<Value>(&r.joined_text()).unwrap()}
        };
        let a=call("build.log",true).await;
        assert_eq!(a["cache_hit"],false);
        assert_eq!(a["cache_stored"],true);
        std::fs::write(dir.path().join("a.c"),"int updated;\n").unwrap();
        let b=call("copy.log",true).await;
        assert_eq!(b["cache_hit"],true);
        assert_eq!(a["sha256"],b["sha256"]);
        assert!(b["source_excerpts"][0]["current_source"].as_str().unwrap().contains("int updated"));
        std::fs::write(dir.path().join("copy.log"),log.replace("old","new")).unwrap();
        let c=call("copy.log",true).await;
        assert_eq!(c["cache_hit"],false);
        assert_ne!(c["sha256"],b["sha256"]);
        assert!(c["first_candidate"]["text"].as_str().unwrap().ends_with("new"));
        assert!(call("build.log",false).await.get("cache_hit").is_none());
        let r=super::super::repository_index::RepositoryIndex.call(json!({"action":"clear_log_cache"}),&cfg,&SessionState::new()).await;
        assert!(!r.is_error,"{}",r.joined_text());
        assert_eq!(call("build.log",true).await["cache_hit"],false);
    }
    #[tokio::test]
    async fn source_correlation_reads_only_scoped_reported_locations() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.c"),
            "int a;\nint bad = missing;\nint b;\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("build.log"),
            "a.c:2:11: error: unknown identifier\n../outside.c:1:2: error: missing\n",
        )
        .unwrap();
        let cfg = crate::config::default_config(dir.path().to_path_buf());
        let r = run(
            json!({"path":"build.log","correlate_source":true}),
            &cfg,
            CancellationToken::new(),
        )
        .await;
        let v: Value = serde_json::from_str(&r.joined_text()).unwrap();
        assert_eq!(v["source_excerpts"].as_array().unwrap().len(), 1);
        assert!(
            v["source_excerpts"][0]["current_source"]
                .as_str()
                .unwrap()
                .contains("int bad = missing")
        );
    }
    #[test]
    fn primary_and_dedup_and_original_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("build.log");
        let log = "ninja: build stopped: subcommand failed.\nsrc/main.c:42:7: error: missing symbol\nsrc/main.c:42:7: error: missing symbol\nld: error: undefined reference to foo\n";
        std::fs::write(&path, log).unwrap();
        let v = scan(&path, 0, MAX_SCAN, 24, &CancellationToken::new()).unwrap();
        assert_eq!(v["first_candidate"]["source"]["line"], 42);
        assert_eq!(
            v["first_candidate"]["byte_offset"],
            log.find("src/main").unwrap()
        );
        assert_eq!(v["diagnostic_counts"]["compiler_error"], 2);
        assert_eq!(v["diagnostics"][1]["occurrences"], 2);
        assert_eq!(v["diagnostic_counts"]["linker_error"], 1);
    }
    #[test]
    fn paging_and_oversized_lines_progress() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crash.log");
        let log = format!(
            "{}\nException Type: EXC_BAD_ACCESS\nThread 3 Crashed:\n",
            "x".repeat(3000)
        );
        std::fs::write(&path, &log).unwrap();
        let token = CancellationToken::new();
        let mut offset = 0;
        let mut found = false;
        for _ in 0..8 {
            let v = scan(&path, offset, 1024, 24, &token).unwrap();
            found |= v["diagnostic_counts"]["crash"].as_u64().unwrap_or(0) > 0;
            let Some(next) = v["next_byte_offset"].as_u64() else {
                break;
            };
            assert!(next > offset);
            offset = next;
        }
        assert!(found);
    }
    #[test]
    fn bounded_report_preserves_prefix_and_two_digit_omission_count() {
        let diagnostics = (0..12)
            .map(|line| json!({"line":line,"text":"escaped \"quotes\"\tinside 😺"}))
            .collect::<Vec<_>>();
        let value = json!({"diagnostics":diagnostics,"next_byte_offset":4096,"scanned_from":0,"scanned_to":4096,"first_candidate":{"byte_offset":0}});
        let mut expected = value.clone();
        expected["diagnostics"].as_array_mut().unwrap().truncate(2);
        expected["omitted_output_records"] = json!(10);
        let expected = serde_json::to_string(&expected).unwrap();
        let budget = (expected.len() as u64).div_ceil(4);
        let result = render_report(value, budget);
        assert!(!result.is_error);
        assert_eq!(result.joined_text(), expected);
        assert_eq!(result.audit.truncated, Some(true));
    }
    #[test]
    fn small_budget_keeps_valid_json_and_candidate_offset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("build.log");
        std::fs::write(&path, format!("src/a.c:1:2: error: {}\n", "x".repeat(3000))).unwrap();
        let v = scan(&path, 0, MAX_SCAN, 24, &CancellationToken::new()).unwrap();
        let result = render_report(v, 128);
        assert!(!result.is_error);
        let v: Value = serde_json::from_str(&result.joined_text()).unwrap();
        assert_eq!(v["first_candidate_byte_offset"], 0);
        assert_eq!(result.audit.truncated, Some(true));
    }
}

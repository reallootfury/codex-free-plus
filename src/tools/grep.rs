use std::cell::OnceCell;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use memchr::memmem::Finder;
use regex::{Regex, RegexBuilder, RegexSetBuilder};
use serde_json::{Value, json};

use crate::exec_sessions::SessionState;
use crate::ignore_rules::{IgnoreMatcher, build_ignore, to_rel_posix};
use crate::output_budget::{
    approx_bytes_for_tokens, entry_budget, tool_output_token_budget, truncate_text,
};
use crate::safe_path::resolve_safe_path;
use crate::tool::{Tool, ToolRequestContext, arg_bool, arg_str, arg_u64};
use tokio_util::sync::CancellationToken;
use crate::types::{AppConfig, ToolResult};

pub struct Grep;

const DEFAULT_MAX_RESULTS: usize = 500;
const MAX_CONTEXT_LINES: usize = 20;
const MAX_RENDERED_LINE_BYTES: usize = 4_096;
const OUTPUT_NOTICE_RESERVE_BYTES: usize = 256;
const REGEX_CACHE_ENTRIES: usize = 8;
const REGEX_CACHE_PATTERN_BYTES: usize = 2048;

type RegexCache = VecDeque<(String, bool, Regex)>;
static REGEX_CACHE: OnceLock<Mutex<RegexCache>> = OnceLock::new();
// A full fused batch can contain 16 distinct patterns. Keep its stricter
// compilation limit separate from the ordinary regex cache, so a cached
// unrestricted regex can never bypass the fused admission limit.
const FUSED_REGEX_CACHE_ENTRIES: usize = 16;
const FUSED_REGEX_SIZE_LIMIT: usize = 512 * 1024;
static FUSED_REGEX_CACHE: OnceLock<Mutex<RegexCache>> = OnceLock::new();

fn compile_regex(pattern: &str, ignore_case: bool) -> Result<Regex, regex::Error> {
    compile_cached_regex(pattern, ignore_case, false)
}

fn compile_cached_regex(pattern: &str, ignore_case: bool, fused: bool) -> Result<Regex, regex::Error> {
    let (cache, capacity) = if fused {
        (&FUSED_REGEX_CACHE, FUSED_REGEX_CACHE_ENTRIES)
    } else { (&REGEX_CACHE, REGEX_CACHE_ENTRIES) };
    let cache = cache.get_or_init(|| Mutex::new(VecDeque::new()));
    let cacheable = pattern.len() <= REGEX_CACHE_PATTERN_BYTES;
    if cacheable {
        let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = entries.iter().position(|(p, ic, _)| p == pattern && *ic == ignore_case) {
            let entry = entries.remove(i).unwrap();
            let regex = entry.2.clone();
            entries.push_front(entry);
            return Ok(regex);
        }
    }
    let mut builder = RegexBuilder::new(pattern);
    builder.case_insensitive(ignore_case);
    if fused { builder.size_limit(FUSED_REGEX_SIZE_LIMIT); }
    let regex = builder.build()?;
    if cacheable {
        let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|(p, ic, _)| p != pattern || *ic != ignore_case);
        entries.push_front((pattern.to_owned(), ignore_case, regex.clone()));
        entries.truncate(capacity);
    }
    Ok(regex)
}

/// File extensions treated as binary and never searched.
const BINARY_EXTENSIONS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".bmp", ".ico", ".svg", ".woff", ".woff2", ".ttf", ".eot",
    ".zip", ".tar", ".gz", ".br", ".7z", ".jar", ".aar", ".war", ".exe", ".dll", ".so", ".dylib",
    ".pdf", ".doc", ".docx", ".mp3", ".mp4", ".avi", ".mov", ".wasm", ".class", ".o", ".obj", ".a",
    ".lib", ".bc", ".apk", ".xapk", ".aab", ".dex", ".arsc", ".obb", ".ipa", ".deb", ".swf", ".abc",
    ".vpk", ".elf", ".self", ".velf", ".suprx", ".prx", ".psp2dmp", ".dmp",
];

const BINARY_SNIFF_BYTES: usize = 8 * 1024;
const MAX_SEARCH_WORKERS: usize = 8;

fn is_binary_extension(ext: &str) -> bool {
    // Fixed short ASCII extension set. Stack normalization avoids a heap
    // allocation per entry; long/non-ASCII extensions cannot match.
    const MAX_LEN: usize = 8;
    static LOOKUP: OnceLock<std::collections::HashSet<&'static [u8]>> = OnceLock::new();
    if ext.len() > MAX_LEN || !ext.is_ascii() { return false; }
    let mut lower = [0u8; MAX_LEN];
    let key = &mut lower[..ext.len()];
    key.copy_from_slice(ext.as_bytes());
    key.make_ascii_lowercase();
    LOOKUP.get_or_init(|| BINARY_EXTENSIONS.iter().map(|ext| ext.as_bytes()).collect()).contains(&*key)
}

// Shared traversal preserves ignore rules and ordering. Skip nonregular
// entries rather than following file symlinks or opening pipes/devices.
fn walk_files(dir: &Path, matcher: &IgnoreMatcher, ext_match: Option<&str>, cancellation: &CancellationToken, indexed: bool,
              visit: &mut impl FnMut(&Path) -> bool) -> bool {
    let mut inspect = |name: &std::ffi::OsStr, kind: std::fs::FileType| {
        if cancellation.is_cancelled() { return false; }
        if kind.is_dir() {
            let path = dir.join(name);
            let name = name.to_string_lossy();
            return matcher.should_prune(&name, &path) || walk_files(&path, matcher, ext_match, cancellation, indexed, visit);
        }
        if !kind.is_file() {
            return true;
        }
        let filename = name.to_string_lossy();
        let ext = filename.rfind('.').map(|i| &filename[i..]).unwrap_or("");
        if ext_match.is_some_and(|em| ext != em) || is_binary_extension(ext) {
            return true;
        }
        // Binary and extension-filtered entries do not need a PathBuf.
        let path = dir.join(name);
        if matcher.is_ignored(&path, false) { return true; }
        visit(&path)
    };
    if indexed && let Ok(Some(entries)) = super::directory_index::entries(dir, cancellation) {
        for entry in entries.iter() {
            if !inspect(&entry.name, entry.kind) { return false; }
        }
    } else {
        let Ok(entries) = std::fs::read_dir(dir) else { return true; };
        for entry in entries.flatten() {
            if cancellation.is_cancelled() { return false; }
            let Ok(kind) = entry.file_type() else { continue; };
            if !inspect(&entry.file_name(), kind) { return false; }
        }
    }
    true
}

// Borrow complete lines directly from the buffered input. Only a line
// spanning buffer boundaries needs scratch space. Preserve split('\n')
// semantics, including empty files, CRLF and the final empty line.
fn scan_text_lines(path: &Path, cancellation: &CancellationToken, needle: Option<&[Finder<'_>]>, visit: impl FnMut(usize, &str) -> bool) {
    scan_text_lines_prefilter(path, cancellation, |chunk| {
        needle.is_none_or(|finders| finders.iter().any(|finder| finder.find(chunk).is_some()))
    }, visit);
}

fn open_search_file(path:&Path)->Option<(std::fs::File,u64)>{
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(path);
    let file=file.ok()?;
    let meta=file.metadata().ok()?;
    meta.is_file().then_some((file,meta.len()))
}

fn scan_text_lines_prefilter(path: &Path, cancellation: &CancellationToken, may_match: impl Fn(&[u8]) -> bool, visit: impl FnMut(usize, &str) -> bool) {
    if cancellation.is_cancelled() { return; }
    let Some((file,len))=open_search_file(path) else{return;};
    let mut visit=visit;
    scan_open_text_lines(file,len,cancellation,may_match,|number,bytes|visit(number,&String::from_utf8_lossy(bytes)));
}

fn scan_open_text_lines(file:std::fs::File,len:u64,cancellation:&CancellationToken,may_match:impl Fn(&[u8])->bool,mut visit:impl FnMut(usize,&[u8])->bool){
    // Ordinary line/regex scans used to allocate 64 KiB even for tiny
    // source files. Retain the full binary sniff window and large-file
    // throughput; a growing file is still read through EOF.
    let capacity=len.clamp(BINARY_SNIFF_BYTES as u64,64*1024) as usize;
    let mut reader = BufReader::with_capacity(capacity, file);
    let Ok(prefix) = reader.fill_buf() else { return; };
    if memchr::memchr(0, &prefix[..prefix.len().min(BINARY_SNIFF_BYTES)]).is_some() {
        return;
    }
    let mut scratch = Vec::new();
    let mut number = 1usize;
    loop {
        if cancellation.is_cancelled() { return; }
        let Ok(chunk) = reader.fill_buf() else { return; };
        if chunk.is_empty() {
            visit(number, &scratch);
            return;
        }
        let mut start = 0;
        // A case-sensitive ASCII literal cannot be introduced by lossy UTF-8
        // conversion. If no complete occurrence exists in this buffer, only
        // the line carried over from the preceding buffer could match.
        // Count skipped newlines without decoding or running regex per line.
        if !may_match(chunk) {
            if !scratch.is_empty() {
                if let Some(end) = memchr::memchr(b'\n', chunk) {
                    scratch.extend_from_slice(&chunk[..end]);
                    if !visit(number, &scratch) { return; }
                    scratch.clear();
                    number = number.saturating_add(1);
                    start = end + 1;
                } else {
                    scratch.extend_from_slice(chunk);
                    let len = chunk.len();
                    reader.consume(len);
                    continue;
                }
            }
            if let Some(last) = memchr::memrchr(b'\n', &chunk[start..]) {
                let end = start + last + 1;
                number = number.saturating_add(memchr::memchr_iter(b'\n', &chunk[start..end]).count());
                start = end;
            }
            scratch.extend_from_slice(&chunk[start..]);
            let len = chunk.len();
            reader.consume(len);
            continue;
        }
        for end in memchr::memchr_iter(b'\n', chunk) {
            let line = &chunk[start..end];
            let keep_going = if scratch.is_empty() {
                visit(number, line)
            } else {
                scratch.extend_from_slice(line);
                let keep = visit(number, &scratch);
                scratch.clear();
                keep
            };
            if !keep_going {
                return;
            }
            number = number.saturating_add(1);
            start = end + 1;
        }
        scratch.extend_from_slice(&chunk[start..]);
        let len = chunk.len();
        reader.consume(len);
    }
}

fn file_has_match(path: &Path, regex: &Regex, needle: Option<&[Finder<'_>]>, cancellation: &CancellationToken) -> bool {
    // These finders represent only exact, nonempty ASCII alternatives, not
    // arbitrary required substrings of regexes. ASCII survives lossy UTF-8
    // decoding unchanged, and no needle can span a newline. File existence
    // does not require line numbers or a complete matching line.
    if let Some(finders)=needle {
        let longest=finders.iter().map(|f|f.needle().len()).max().unwrap_or(0);
        if (1..=4096).contains(&longest) {
            return file_has_ascii_match(path,longest-1,cancellation,|bytes|finders.iter().any(|f|f.find(bytes).is_some()));
        }
    }
    let mut found = false;
    scan_text_lines(path, cancellation, needle, |_, line| {
        found = regex.is_match(line);
        !found
    });
    found
}

fn file_has_ascii_match(path:&Path,overlap:usize,cancellation:&CancellationToken,may_match:impl Fn(&[u8])->bool)->bool{
    if cancellation.is_cancelled(){return false;}
    let Some((mut file,len))=open_search_file(path) else{return false;};
    ascii_match_reader(&mut file,len,overlap,cancellation,may_match).unwrap_or(false)
}

fn ascii_match_reader(file:&mut std::fs::File,len:u64,overlap:usize,cancellation:&CancellationToken,mut may_match:impl FnMut(&[u8])->bool)->io::Result<bool>{
    const CHUNK:usize=64*1024;
    // A small file needs only the sniff window; keep reading until EOF
    // even if the file grows after metadata was sampled.
    let mut chunk=len.clamp(BINARY_SNIFF_BYTES as u64,CHUNK as u64) as usize;
    // Exact-literal files-only searches are common during coding. Avoid
    // one heap allocation per small source file, without keeping buffers
    // resident between searches. Long/growing files keep the old path.
    let mut stack=[0u8;BINARY_SNIFF_BYTES+4095];
    let mut heap=Vec::new();
    let mut buffer=if chunk+overlap<=stack.len(){&mut stack[..chunk+overlap]}else{
        heap.resize(chunk+overlap,0);heap.as_mut_slice()
    };
    let mut carry=0;
    let mut first=true;
    let mut scanned=0u64;
    loop {
        if cancellation.is_cancelled(){return Ok(false);}
        let n=file.read(&mut buffer[carry..carry+chunk])?;
        if n==0{return Ok(false);}
        if first {
            if memchr::memchr(0,&buffer[..n.min(BINARY_SNIFF_BYTES)]).is_some(){return Ok(false);}
            first=false;
        }
        let total=carry+n;
        if may_match(&buffer[..total]){return Ok(!cancellation.is_cancelled());}
        carry=total.min(overlap);
        buffer.copy_within(total-carry..total,0);
        scanned=scanned.saturating_add(n as u64);
        // Preserve early-match latency. Only grow after the first MiB of
        // a long scan, and only if enough bytes remain to amortize it.
        if chunk==CHUNK && len.saturating_sub(scanned)>=8*1024*1024 && scanned>=1024*1024 {
            chunk=1024*1024;
            heap.resize(chunk+overlap,0);
            // The carry was in the previous heap allocation for CHUNK.
            buffer=heap.as_mut_slice();
        }
    }
}

// Exact byte patterns only: ASCII cannot be introduced by lossy UTF-8
// decoding, and no accepted needle can cross a line boundary. Build once
// per request, share across workers, and retain the regex fallback.
#[derive(Clone)]
struct MultiLiteral {
    matcher: LiteralMatcher,
    overlap: usize,
}
#[derive(Clone)]
enum LiteralMatcher {
    Single(Finder<'static>,usize),
    Many(aho_corasick::AhoCorasick),
}
impl LiteralMatcher {
    fn find(&self,bytes:&[u8])->Option<(usize,usize)>{
        match self {
            Self::Single(finder,len)=>finder.find(bytes).map(|start|(start,start+len)),
            Self::Many(matcher)=>matcher.find(bytes).map(|m|(m.start(),m.end())),
        }
    }
    fn is_match(&self,bytes:&[u8])->bool{
        match self{Self::Single(finder,_)=>finder.find(bytes).is_some(),Self::Many(matcher)=>matcher.is_match(bytes)}
    }
}
impl MultiLiteral {
    fn new(pattern: &str, ignore_case: bool, rendered:bool) -> Option<Self> {
        if ignore_case || pattern.len()>64*1024 {return None;}
        let parts:Vec<_>=pattern.split('|').take(65).collect();
        if !((if rendered{1}else{9})..=64).contains(&parts.len()) || !parts.iter().all(|p|!p.is_empty()&&p.len()<=1024&&p.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'_')) {return None;}
        let overlap=parts.iter().map(|p|p.len()).max()?.saturating_sub(1);
        if parts.len()==1{return Some(Self{matcher:LiteralMatcher::Single(Finder::new(parts[0].as_bytes()).into_owned(),parts[0].len()),overlap});}
        let kind=if rendered{aho_corasick::MatchKind::LeftmostFirst}else{aho_corasick::MatchKind::Standard};
        let matcher=aho_corasick::AhoCorasick::builder().kind(Some(aho_corasick::AhoCorasickKind::ContiguousNFA)).match_kind(kind).build(parts).ok()?;
        Some(Self{matcher:LiteralMatcher::Many(matcher),overlap})
    }
    fn file_matches(&self,path:&Path,token:&CancellationToken)->bool {
        file_has_ascii_match(path,self.overlap,token,|bytes|self.matcher.is_match(bytes))
    }
    fn scan_rendered(&self,path:&Path,token:&CancellationToken,fallback:Option<(&[Finder<'_>],&Regex)>,mut visit:impl FnMut(usize,&str,(usize,usize))->bool){
        if token.is_cancelled(){return;}
        let Some((mut file,len))=open_search_file(path)else{return;};
        // Generated single-line ASCII files need only the first match and
        // the bounded rendering window. Other text retains the canonical
        // scanner (including all lossy UTF-8 and multiline semantics).
        if len>=1024*1024{
            match self.single_ascii_line(&mut file,token){
                Ok(Some(Some((line,range))))=>{if !token.is_cancelled(){visit(1,&line,range);}return;}
                Ok(Some(None))=>return,
                _=>{if token.is_cancelled()||file.seek(SeekFrom::Start(0)).is_err(){return;}}
            }
        }
        // Preserve the fast memmem/regex path on ordinary source files
        // with a small number of alternatives.
        if let Some((finders,regex))=fallback{
            scan_open_text_lines(file,len,token,|b|finders.iter().any(|f|f.find(b).is_some()),|n,bytes|{
                let line=String::from_utf8_lossy(bytes);
                regex.find(&line).is_none_or(|m|visit(n,&line,(m.start(),m.end())))
            });return;
        }
        // Complete lines are matched as bytes before UTF-8 decoding.
        // For newline-free buffers the pending line will be searched once
        // on completion, so don't scan it repeatedly as well.
        scan_open_text_lines(file,len,token,|b|memchr::memchr(b'\n',b).is_none()||self.matcher.is_match(b),|n,bytes|{
            let Some(found)=self.matcher.find(bytes)else{return true;};
            let line=String::from_utf8_lossy(bytes);
            let range=if matches!(line,std::borrow::Cow::Borrowed(_)){found}else{
                // Invalid UTF-8 expands on decoding, so recompute the range.
                let Some(found)=self.matcher.find(line.as_bytes())else{return true;};
                found
            };
            visit(n,&line,range)
        });
    }

    // None: use the general scanner. Some(None): no match. A hit returns
    // a window equivalent for render_result_line_range at every supported
    // output budget, not the entire logical line. No reread of the hit.
    fn single_ascii_line(&self,file:&mut std::fs::File,token:&CancellationToken)->io::Result<Option<Option<(String,(usize,usize))>>>{
        const CHUNK:usize=64*1024;
        const SIDE:usize=MAX_RENDERED_LINE_BYTES;
        const CARRY:usize=SIDE+1024;
        let mut buffer=vec![0u8;CHUNK+CARRY];
        let mut carry=0usize;
        let mut consumed=0usize;
        let mut prefix=[0u8;8];
        let mut trailing_newline=false;
        let mut hit:Option<(Vec<u8>,(usize,usize),bool)>=None;
        loop{
            if token.is_cancelled(){return Ok(Some(None));}
            let n=file.read(&mut buffer[carry..carry+CHUNK])?;
            let eof=n==0;
            let mut total=carry+n;
            if !eof{
                if trailing_newline{return Ok(None);}
                let fresh=&buffer[carry..total];
                if consumed==0&&memchr::memchr(0,&fresh[..fresh.len().min(BINARY_SNIFF_BYTES)]).is_some(){return Ok(Some(None));}
                if !fresh.is_ascii(){return Ok(None);}
                if let Some(newline)=memchr::memchr(b'\n',fresh){
                    if newline+1!=fresh.len(){return Ok(None);}
                    trailing_newline=true;total-=1;
                }
                let keep=(8usize.saturating_sub(consumed)).min(total-carry);
                if keep>0{prefix[consumed..consumed+keep].copy_from_slice(&buffer[carry..carry+keep]);}
            }
            if let Some((window,(_,end),_))=&mut hit{
                let keep=(end.saturating_add(SIDE).saturating_sub(window.len())).min(total-carry);
                window.extend_from_slice(&buffer[carry..carry+keep]);
            }else if let Some((match_start,match_end))=self.matcher.find(&buffer[..total]){
                // Do not commit a short alternative at the end of a chunk:
                // a longer, higher-priority alternative may cross it.
                if eof||trailing_newline||match_start.saturating_add(self.overlap)<total{
                    let start=match_start.saturating_sub(SIDE);
                    let end=match_end.saturating_add(SIDE).min(total);
                    let clipped=consumed.saturating_sub(carry).saturating_add(start)>0;
                    hit=Some((buffer[start..end].to_vec(),(match_start-start,match_end-start),clipped));
                }
            }
            if eof{break;}
            consumed=consumed.saturating_add(total-carry);
            carry=if hit.is_some(){0}else{total.min(CARRY)};
            buffer.copy_within(total-carry..total,0);
        }
        Ok(Some(hit.map(|(mut window,range,clipped)|{
            // For a tiny output budget, the original renderer uses the
            // leading bytes of the line, not the focus. These eight bytes
            // are outside the focus window for every larger budget.
            if clipped{window[..8].copy_from_slice(&prefix);}
            (String::from_utf8(window).expect("validated ASCII"),range)
        })))
    }
}

struct GrepSearch<'a> {
    cancellation: &'a CancellationToken,
    indexed: bool,
    literal_index: Option<&'a [String]>,
    tuning: &'a crate::types::PerformanceTuning,
    parallel_render: bool,
    regex: &'a Regex,
    needle: Option<&'a [Finder<'a>]>,
    multi_literal: Option<&'a MultiLiteral>,
    ext_match: Option<&'a str>,
    matcher: &'a IgnoreMatcher,
    work_dir: &'a Path,
    context_lines: usize,
    max_results: usize,
    files_only: bool,
    results: OutputCollector,
    match_count: usize,
    match_limit_reached: bool,
    output_limit_reached: bool,
    line_content_truncated: bool,
}

impl GrepSearch<'_> {
    /// Walk and search in one pass so a bounded grep can stop traversing the
    /// repository as soon as it has enough matches. The previous two-pass
    /// implementation first retained every searchable path, which made small
    /// `maxResults` queries pay the full directory-walk cost on large repos.
    fn walk(&mut self, dir: &Path) {
        walk_files(dir, self.matcher, self.ext_match, self.cancellation, self.indexed, &mut |path| {
            self.search_file(path);
            !self.match_limit_reached && !self.output_limit_reached
        });
    }

    fn record_matching_file(&mut self, path: &Path) {
        self.match_count += 1;
        if self.match_count > self.max_results {
            self.match_limit_reached = true;
            return;
        }
        let rel = to_rel_posix(path, self.work_dir)
            .unwrap_or_else(|| path.to_string_lossy().replace('\\', "/"));
        if !self.results.push_line(&rel) {
            self.output_limit_reached = true;
        }
    }

    // Search bounded batches concurrently, merge in traversal order.
    fn walk_parallel_files(&mut self, dir: &Path, workers: usize) {
        if workers <= 1 {
            self.walk(dir);
            return;
        }
        let needle = self.needle.map(|v| v.iter().cloned().map(Finder::into_owned).collect::<Vec<_>>());
        let multi_literal = self.multi_literal.cloned();
        let cancellation = self.cancellation.clone();
        let literals = self.literal_index.map(<[String]>::to_vec);
        let tuning = self.tuning.clone();
        if self.parallel_render && !self.files_only {
            let matcher = self.matcher.clone();
            let work_dir = self.work_dir.to_path_buf();
            let context_lines = self.context_lines;
            let local_limit = self.max_results.min(256);
            let local_bytes = self.results.max_bytes.min(64 * 1024);
            self.walk_parallel_batches(dir, workers, move |regex, path| {
                let mut search = GrepSearch {
                    cancellation: &cancellation, indexed: false, literal_index: literals.as_deref(), parallel_render: false, tuning: &tuning,
                    regex, needle: needle.as_deref(), multi_literal: multi_literal.as_ref(), ext_match: None, matcher: &matcher, work_dir: &work_dir, context_lines, max_results: local_limit,
                    files_only: false, results: OutputCollector::new(local_bytes),
                    match_count: 0, match_limit_reached: false, output_limit_reached: false, line_content_truncated: false,
                };
                search.search_file(path);
                if search.match_limit_reached || search.output_limit_reached {
                    None
                } else {
                    Some((search.results.text, search.match_count, search.line_content_truncated))
                }
            }, Self::merge_rendered_batch);
        } else {
            self.walk_parallel_batches(dir, workers, move |regex, path| {
                literals.as_deref().is_none_or(|l| super::literal_index::might_match(path, l, &cancellation, &tuning))
                    && if needle.is_some(){file_has_match(path,regex,needle.as_deref(),&cancellation)}else{multi_literal.as_ref().map_or_else(||file_has_match(path,regex,None,&cancellation),|m|m.file_matches(path,&cancellation))}
            }, Self::merge_matching_batch);
        }
    }

    // Lease workers across requests; only one bounded batch per request is
    // in flight, and all results are merged in traversal order.
    fn walk_parallel_batches<R: Send + 'static, F: Fn(&Regex, &Path) -> R + Send + Sync + 'static>(
        &mut self, dir: &Path, workers: usize, scan: F,
        mut merge: impl FnMut(&mut Self, &[PathBuf], Vec<R>),
    ) {
        let batch_size = workers * 8;
        let regex = self.regex;
        let scan = Arc::new(scan);
        {
            let mut pool = super::search_workers::Pool::global().lease();
            let mut run = |search: &mut Self, batch: &mut Vec<PathBuf>| {
                let chunk_size = batch.len().div_ceil(workers).max(1);
                let count = batch.len().div_ceil(chunk_size);
                if pool.ensure(count).is_err() {
                    let results = batch.iter().map(|p| scan(regex, p)).collect();
                    merge(search, batch, results);
                    batch.clear();
                    return;
                }
                let paths = Arc::new(std::mem::take(batch));
                let mut tasks = Vec::with_capacity(count);
                for i in 0..count {
                    let start = i * chunk_size;
                    let end = (start + chunk_size).min(paths.len());
                    let paths = Arc::clone(&paths);
                    let scan = Arc::clone(&scan);
                    let regex = regex.clone();
                    tasks.push(pool.submit(i, move || {
                        paths[start..end].iter().map(|p| scan(&regex, p)).collect::<Vec<R>>()
                    }));
                }
                let mut results = Vec::with_capacity(paths.len());
                for task in tasks {
                    results.extend(task.wait());
                }
                merge(search, &paths, results);
                *batch = Arc::try_unwrap(paths).expect("grep worker retained batch");
                batch.clear();
            };
            let mut batch = Vec::with_capacity(batch_size);
            walk_files(dir, self.matcher, self.ext_match, self.cancellation, self.indexed, &mut |path| {
                batch.push(path.to_path_buf());
                if batch.len() == batch_size {
                    run(self, &mut batch);
                }
                !self.match_limit_reached && !self.output_limit_reached
            });
            if !batch.is_empty() && !self.match_limit_reached && !self.output_limit_reached && !self.cancellation.is_cancelled() {
                run(self, &mut batch);
            }
        }
    }

    fn merge_matching_batch(&mut self, paths: &[PathBuf], matches: Vec<bool>) {
        for (path, matched) in paths.iter().zip(matches) {
            if matched {
                if self.files_only {
                    self.record_matching_file(path);
                } else {
                    // The workers prefilter nonmatching files. Render matching
                    // files in traversal order against the shared global budget.
                    self.search_file(path);
                }
                if self.match_limit_reached || self.output_limit_reached {
                    break;
                }
            }
        }
    }

    // Render independent files concurrently. A bounded per-file result is
    // reusable only when it fits the remaining global budgets exactly.
    // Dense or near-budget files are rescanned by the canonical serial path.
    fn merge_rendered_batch(&mut self, paths: &[PathBuf], rendered: Vec<Option<(String, usize, bool)>>) {
        for (path,result) in paths.iter().zip(rendered) {
            if self.cancellation.is_cancelled(){break}
            match result {
                Some((_,0,_))=>{},
                Some((text,count,truncated)) if !text.is_empty()
                    && count<=self.max_results.saturating_sub(self.match_count)
                    && text.len().saturating_add(MAX_RENDERED_LINE_BYTES)<=self.results.remaining_line_bytes()=>{
                        // The extra rendered-line margin preserves the serial
                        // path's final-line budget and truncation behavior.
                        if !self.results.push_line(&text){self.output_limit_reached=true;break}
                        self.match_count+=count;
                        self.line_content_truncated|=truncated;
                    },
                _=>self.search_file(path),
            }
            if self.match_limit_reached || self.output_limit_reached{break}
        }
    }

    // Common zero-context searches can stop on the first useful match instead
    // of reading the entire file and allocating an index of every line.
    fn search_simple_file(&mut self, file_path: &Path) {
        let (multi,token,needle)=(self.multi_literal,self.cancellation,self.needle);
        let regex=self.regex;
        let work_dir = self.work_dir;
        let rel_path = OnceCell::new();
        let mut visit=|line_number:usize, line:&str, matched:(usize,usize)| {
                self.match_count += 1;
                if self.match_count > self.max_results {
                    self.match_limit_reached = true;
                    return false;
                }
                let path = rel_path.get_or_init(|| {
                    to_rel_posix(file_path, work_dir)
                        .unwrap_or_else(|| file_path.to_string_lossy().replace('\\', "/"))
                });
                let (rendered, truncated) = render_result_line_range(
                    path, line_number, ":", line, Some(matched),
                    self.results.remaining_line_bytes().min(MAX_RENDERED_LINE_BYTES),
                );
                self.line_content_truncated |= truncated;
                if !self.results.push_line(&rendered) {
                    self.output_limit_reached = true;
                    return false;
                }
            true
        };
        if let Some(multi)=multi{multi.scan_rendered(file_path,token,needle.map(|n|(n,regex)),visit);}
        else{scan_text_lines(file_path,token,needle,|n,line|regex.find(line).is_none_or(|m|visit(n,line,(m.start(),m.end()))));}
    }

    fn search_file(&mut self, file_path: &Path) {
        if self.literal_index.is_some_and(|l| !super::literal_index::might_match(file_path,l,self.cancellation,self.tuning)) { return; }
        if self.files_only {
            if self.multi_literal.map_or_else(||file_has_match(file_path,self.regex,self.needle,self.cancellation),|m|m.file_matches(file_path,self.cancellation)) {
                self.record_matching_file(file_path);
            }
            return;
        }
        if self.context_lines == 0 {
            self.search_simple_file(file_path);
            return;
        }
        let work_dir = self.work_dir;
        let rel_path = OnceCell::new();
        let relative = || {
            rel_path.get_or_init(|| {
                to_rel_posix(file_path, work_dir)
                    .unwrap_or_else(|| file_path.to_string_lossy().replace('\\', "/"))
            })
        };
        // Only retain unprinted preceding context. Matching and trailing
        // lines are emitted immediately; overlapping groups are never repeated.
        let mut before: VecDeque<(usize, String)> = VecDeque::with_capacity(self.context_lines);
        let mut after_end = 0usize;
        let mut last_emitted = 0usize;
        let token=self.cancellation;
        let visit=|line_number:usize, line:&str| {
            let matched = self.regex.find(line);
            if matched.is_some() && !self.match_limit_reached {
                self.match_count += 1;
                if self.match_count > self.max_results {
                    self.match_limit_reached = true;
                } else {
                    while let Some((number, text)) = before.pop_front() {
                        if !self.emit_context_line(relative(), number, &text, None, &mut last_emitted) {
                            return false;
                        }
                    }
                    after_end = line_number.saturating_add(self.context_lines);
                }
            }
            if line_number <= after_end {
                if !self.emit_context_line(relative(), line_number, line, matched, &mut last_emitted) {
                    return false;
                }
            } else if !self.match_limit_reached {
                let mut text = if before.len() == self.context_lines {
                    before.pop_front().unwrap().1
                } else {
                    String::new()
                };
                // Nonmatching context needs only its leading snippet.
                let end = floor_char_boundary(line, MAX_RENDERED_LINE_BYTES + 4);
                text.clear();
                text.push_str(&line[..end]);
                before.push_back((line_number, text));
            }
            !(self.match_limit_reached && line_number >= after_end)
        };
        scan_text_lines(file_path,token,None,visit);
    }

    fn emit_context_line(&mut self, path: &str, number: usize, line: &str,
                         matched: Option<regex::Match<'_>>, last: &mut usize) -> bool {
        if *last != 0 && number > last.saturating_add(1) && !self.results.push_line("--") {
            self.output_limit_reached = true;
            return false;
        }
        let (rendered, truncated) = render_result_line(
            path, number, if matched.is_some() { ":" } else { "-" }, line, matched,
            self.results.remaining_line_bytes().min(MAX_RENDERED_LINE_BYTES),
        );
        self.line_content_truncated |= truncated;
        if !self.results.push_line(&rendered) {
            self.output_limit_reached = true;
            return false;
        }
        *last = number;
        true
    }
}

#[async_trait]
impl Tool for Grep {
    fn name(&self) -> &'static str {
        "grep"
    }

    fn description(&self) -> String {
        "Search file contents across the project using a regex pattern or a batch of literal strings (literals). A literal batch matches any supplied string in one traversal; regex metacharacters are escaped. Returns bounded matching lines with file paths and line numbers; long lines are elided around the actual match. Recursively searches text files while respecting ignore rules.".into()
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Regex pattern to search for. Do not combine with literals." },
                "literals": { "type": "array", "minItems": 1, "maxItems": 64, "items": { "type": "string", "minLength": 1, "maxLength": 1024 }, "description": "Match any of these literal strings in one repository pass, once per matching line. Do not combine with pattern." },
                "path": { "type": "string", "description": "Subdirectory to search in. Default: work-dir root" },
                "include": { "type": "string", "description": "Only search files matching this glob (e.g. *.ts)" },
                "context": { "type": "number", "minimum": 0, "description": format!("Number of context lines before and after each match. Capped at {MAX_CONTEXT_LINES}.") },
                "ignoreCase": { "type": "boolean", "description": "Case-insensitive search. Default: false" },
                "maxResults": { "type": "number", "minimum": 1, "description": format!("Max number of matching lines to return. Defaults to {DEFAULT_MAX_RESULTS} and cannot exceed the configured output.maxEntries limit.") },
                "filesOnly": { "type": "boolean", "description": "Only return file paths that contain matches, not the matching lines" },
                "workers": { "type": "integer", "minimum": 1, "maximum": 8, "description": "Parallel file prefilter workers (default 1). Matching files are rendered in order for line/context results. Useful for broad sparse-match searches; serial mode is better for early or dense matches." },
                "cache_inventory": { "type": "boolean", "description": "Reuse a bounded directory-name inventory for repeated broad searches. Directory metadata is validated; ignore rules and file contents are checked fresh. Default false." },
                "index_literals": { "type": "boolean", "description": "Use a metadata-validated trigram membership index to skip files that cannot match case-sensitive ASCII literals of at least 3 bytes. First search builds entries; subsequent searches may be faster. Unsupported queries fall back to normal grep. Default false." },
                "parallel_render": { "type": "boolean", "description": "With multiple workers, render matching lines/context concurrently rather than prefiltering and rereading. Bounded per-file buffers and serial fallback preserve output limits. Default false." }
            },
            "oneOf": [{"required": ["pattern"]}, {"required": ["literals"]}]
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "content": { "type": "string", "description": "Grep results as 'file:line:match' lines with optional context, or file paths if filesOnly is true" }
            }
        }))
    }

    async fn call(&self, args: Value, config: &AppConfig, _session: &SessionState) -> ToolResult {
        self.run(args, config, CancellationToken::new()).await
    }

    async fn call_with_context(&self, args: Value, config: &AppConfig, _session: &SessionState, context: &ToolRequestContext) -> ToolResult {
        self.run(args, config, context.cancellation.child_token()).await
    }
}

fn search_pattern(args: &Value) -> Result<String, &'static str> {
    if let Some(literals)=args.get("literals") {
        if args.get("pattern").is_some() { return Err("Supply pattern or literals, not both"); }
        let literals=literals.as_array().ok_or("literals must be an array of strings")?;
        if literals.is_empty() || literals.len()>64 {return Err("Supply 1 to 64 literals");}
        let mut escaped=Vec::with_capacity(literals.len());
        for value in literals {
            let value=value.as_str().filter(|s|!s.is_empty()&&s.len()<=1024)
                .ok_or("Each literal must be 1 to 1024 UTF-8 bytes")?;
            escaped.push(regex::escape(value));
        }
        Ok(escaped.join("|"))
    } else {
        arg_str(args,"pattern").map(str::to_owned).ok_or("Supply pattern or literals")
    }
}

fn plain_ascii_pattern(pattern: &str, ignore_case: bool) -> bool {
    !ignore_case && pattern.split('|').count()<=8
        && pattern.split('|').all(|p|!p.is_empty() && p.bytes().all(|b|b.is_ascii_alphanumeric() || b==b'_'))
}

impl Grep {
    // Group compatible zero-context searches when the whole batch cannot
    // fuse. Keep cheap exact-file and literal-rendered lanes separate from
    // general regexes so one regex cannot disable their negative prefilter.
    pub(super) fn compatible_group_key(q:&Value)->Option<(Option<&str>,Option<&str>,bool,u8)> {
        let object=q.as_object()?;
        if arg_u64(q,"context").unwrap_or(0)!=0||arg_bool(q,"index_literals")
            ||q.get("workers").is_some_and(|v|v.as_u64()!=Some(1))
            ||arg_u64(q,"maxResults")==Some(0)
            ||object.keys().any(|k|!matches!(k.as_str(),"pattern"|"literals"|"filesOnly"|"workers"|"cache_inventory"|"maxResults"|"output_tokens"|"path"|"include"|"context"|"ignoreCase"|"index_literals"|"parallel_render")) {return None;}
        let pattern=search_pattern(q).ok()?;
        if pattern.len()>REGEX_CACHE_PATTERN_BYTES{return None;}
        let lane=if plain_ascii_pattern(&pattern,arg_bool(q,"ignoreCase")){
            if arg_bool(q,"filesOnly"){0}else{1}
        }else{2};
        Some((arg_str(q,"path").filter(|p|!p.is_empty()),arg_str(q,"include"),arg_bool(q,"cache_inventory"),lane))
    }

    /// Fuse zero-context searches with identical traversal settings. More
    /// complex context windows and explicit per-file indexing retain the
    /// independent implementation.
    pub(super) async fn fused_file_queries(
        queries: &[&Value], config: &AppConfig, token: CancellationToken,
    ) -> Option<Vec<ToolResult>> {
        if !(2..=16).contains(&queries.len()) { return None; }
        let indexed = arg_bool(&queries[0], "cache_inventory");
        let path_arg = arg_str(&queries[0],"path").filter(|p|!p.is_empty());
        let include = arg_str(&queries[0],"include");
        let search_path=match path_arg {
            Some(p)=>resolve_safe_path(p,&config.work_dir,false).ok()?,
            None=>config.work_dir.clone(),
        };
        let ext=include.filter(|s|s.starts_with("*.")).map(|s|s[1..].to_owned());
        struct Spec {
            pattern: String,
            regex: Option<Regex>,
            plain: bool,
            ignore_case: bool,
            files_only: bool,
            tokens: u64,
            max: usize,
            clamped: bool,
        }
        let mut specs = Vec::with_capacity(queries.len());
        for q in queries {
            let object = q.as_object()?;
            if arg_bool(q, "cache_inventory") != indexed
                || arg_str(q,"path").filter(|p|!p.is_empty()) != path_arg
                || arg_str(q,"include") != include
                || arg_u64(q,"context").unwrap_or(0)!=0
                || arg_bool(q,"index_literals")
                || object.keys().any(|k| !matches!(k.as_str(),
                    "pattern" | "literals" | "filesOnly" | "workers" | "cache_inventory" | "maxResults" | "output_tokens" | "path" | "include" | "context" | "ignoreCase" | "index_literals" | "parallel_render"))
                || q.get("workers").is_some_and(|v| v.as_u64() != Some(1))
            { return None; }
            let pattern = search_pattern(q).ok()?;
            if pattern.len()>REGEX_CACHE_PATTERN_BYTES { return None; }
            let ignore_case=arg_bool(q,"ignoreCase");
            let plain=plain_ascii_pattern(&pattern,ignore_case);
            let files_only=arg_bool(q,"filesOnly");
            // Single ASCII literals need no regex object for file-only mode.
            // Bound fused compiled regex memory; unusual patterns fall back.
            let regex=if files_only && plain && !pattern.contains('|') {None}
                else {Some(compile_cached_regex(&pattern,ignore_case,true).ok()?)};
            let scoped = crate::output_budget::inspection_config(config,"grep",q).ok()?;
            let requested = arg_u64(q,"maxResults").map(|n|usize::try_from(n).unwrap_or(usize::MAX)).unwrap_or(DEFAULT_MAX_RESULTS);
            if requested == 0 { return None; }
            let cap = entry_budget(&scoped);
            let max = if cap == 0 { requested } else { requested.min(cap) };
            specs.push(Spec{pattern,regex,plain,ignore_case,files_only,tokens:tool_output_token_budget(&scoped),max,clamped:requested>max});
        }
        let _guard = token.clone().drop_guard();
        let permit = match config.scan_scheduler.acquire(1,&token).await {
            Ok(p) => p,
            Err(e) => return Some((0..specs.len()).map(|_| ToolResult::error(&e)).collect()),
        };
        let config = config.clone();
        let count = specs.len();
        let result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let matcher = build_ignore(&config);
            let finders: Vec<_> = specs.iter().map(|s| Finder::new(s.pattern.as_bytes())).collect();
            let prefilter=specs.iter().all(|s|s.plain).then(||specs.iter().flat_map(|s|s.pattern.split('|')).map(|p|Finder::new(p.as_bytes())).collect::<Vec<_>>());
            // Plain ASCII alternatives cannot match through lossy UTF-8
            // replacement or across a newline. Use one bounded multi-pattern
            // automaton as a negative filter only; canonical per-query
            // matching still determines offsets, order and truncation.
            let automaton = if specs.len() >= 4 && prefilter.is_some() {
                aho_corasick::AhoCorasick::builder()
                    .kind(Some(aho_corasick::AhoCorasickKind::ContiguousNFA))
                    .build(specs.iter().flat_map(|s| s.pattern.split('|'))).ok()
            } else { None };
            let may_match = |chunk: &[u8]| {
                if let Some(ac) = &automaton { ac.is_match(chunk) }
                else { prefilter.as_ref().is_none_or(|f| f.iter().any(|x| x.find(chunk).is_some())) }
            };
            // File existence for exact ASCII alternatives needs neither
            // line numbers nor lossy decoding. Track each query separately,
            // preserving duplicate/overlapping alternatives and result caps.
            let file_needles=specs.iter().all(|s|s.plain&&s.files_only).then(||specs.iter().map(|s|s.pattern.split('|').map(|p|Finder::new(p.as_bytes())).collect::<Vec<_>>()).collect::<Vec<_>>());
            let overlap=file_needles.as_ref().and_then(|groups|groups.iter().flatten().map(|f|f.needle().len()).max()).unwrap_or(1)-1;
            struct State { output:OutputCollector, count:usize, limit:bool, output_limit:bool, elided:bool }
            let mut states: Vec<_> = specs.iter().map(|s| State{
                output:OutputCollector::new(approx_bytes_for_tokens(s.tokens).saturating_sub(OUTPUT_NOTICE_RESERVE_BYTES)),
                count:0,limit:false,output_limit:false,elided:false}).collect();
            // Lazily compile a bounded shared negative filter only for
            // large files and non-literal batches. Each original regex
            // still determines every positive match and its byte range.
            let mut regex_set=None;
            walk_files(&search_path,&matcher,ext.as_deref(),&token,indexed,&mut |path| {
                let mut active: u32 = states.iter().enumerate().fold(0, |mask,(i,s)|
                    if s.limit || s.output_limit {mask} else {mask | (1 << i)});
                if active == 0 { return false; }
                if let Some(groups)=&file_needles && overlap<4096 {
                    if let Some((mut file,len))=open_search_file(path){
                        let mut matched=0u32;
                        // Once a query has found its file, its frequent
                        // matches must not keep waking every other finder.
                        // Rebuild at most four bounded negative filters per
                        // large file; retain the original filter on failure.
                        let mut remaining_filter=None;
                        let mut rebuilds=0;
                        let _=ascii_match_reader(&mut file,len,overlap,&token,|bytes|{
                            let mut remaining=active&!matched;
                            if !remaining_filter.as_ref().map_or_else(||may_match(bytes),|ac:&aho_corasick::AhoCorasick|ac.is_match(bytes)){return false;}
                            let before=matched;
                            while remaining!=0{
                                let i=remaining.trailing_zeros() as usize;let flag=1u32<<i;remaining&=!flag;
                                if groups[i].iter().any(|f|f.find(bytes).is_some()){matched|=flag;}
                            }
                            if matched!=before&&len>=1024*1024&&rebuilds<4&&(active&!matched).count_ones()>=4{
                                rebuilds+=1;
                                let remaining=active&!matched;
                                if let Ok(filter)=aho_corasick::AhoCorasick::builder()
                                    .kind(Some(aho_corasick::AhoCorasickKind::ContiguousNFA))
                                    .build(groups.iter().enumerate().filter(|(i,_)|remaining&(1u32<<i)!=0).flat_map(|(_,g)|g.iter().map(|f|f.needle()))){
                                    remaining_filter=Some(filter);
                                }
                            }
                            matched==active
                        });
                        if matched!=0&&!token.is_cancelled(){
                            let rel=to_rel_posix(path,&config.work_dir).unwrap_or_else(||path.to_string_lossy().replace('\\',"/"));
                            while matched!=0{
                                let i=matched.trailing_zeros() as usize;matched&=!(1u32<<i);
                                let state=&mut states[i];state.count+=1;
                                if state.count>specs[i].max{state.limit=true;}
                                else if !state.output.push_line(&rel){state.output_limit=true;}
                            }
                        }
                    }
                    return states.iter().any(|s|!s.limit&&!s.output_limit);
                }
                let Some((file,len))=open_search_file(path) else{return true;};
                let shared=if len>=64*1024&&specs.len()>=4&&prefilter.is_none(){
                    regex_set.get_or_insert_with(||RegexSetBuilder::new(specs.iter().map(|s|{
                        if s.ignore_case{format!("(?i){}",s.pattern)}else{s.pattern.clone()}
                    })).size_limit(FUSED_REGEX_SIZE_LIMIT).dfa_size_limit(FUSED_REGEX_SIZE_LIMIT).build().ok()).as_ref()
                }else{None};
                let mut sampled=0usize;
                let mut positives=0usize;
                let mut filter=shared;
                let mut rel=None;
                scan_open_text_lines(file,len,&token,may_match,|number,bytes| {
                    let decoded=String::from_utf8_lossy(bytes);
                    let line=decoded.as_ref();
                    if let Some(set)=filter {
                        let hit=set.is_match(line);
                        sampled+=1;
                        positives+=usize::from(hit);
                        // Dense matches already need canonical rendering.
                        // Bypass the extra filter if it rarely rejects.
                        if sampled==64&&positives>32{filter=None;}
                        if !hit{return true;}
                    }
                    if let Some(ac) = &automaton && !ac.is_match(line.as_bytes()) { return true; }
                    for (i,spec) in specs.iter().enumerate() {
                        let flag=1u32<<i;
                        if active & flag == 0 { continue; }
                        let matched=spec.regex.as_ref().and_then(|r|r.find(line));
                        if matched.is_none() && (spec.regex.is_some() || finders[i].find(line.as_bytes()).is_none()) {continue;}
                        let state=&mut states[i];
                        state.count+=1;
                        if state.count>spec.max {
                            state.limit=true; active &= !flag; continue;
                        }
                        let rel=rel.get_or_insert_with(||to_rel_posix(path,&config.work_dir)
                            .unwrap_or_else(||path.to_string_lossy().replace('\\',"/")));
                        if spec.files_only {
                            if !state.output.push_line(rel) {state.output_limit=true;}
                            active &= !flag;
                        } else {
                            let (rendered,elided)=render_result_line(rel,number,":",line,matched,
                                state.output.remaining_line_bytes().min(MAX_RENDERED_LINE_BYTES));
                            state.elided|=elided;
                            if !state.output.push_line(&rendered) {
                                state.output_limit=true; active &= !flag;
                            }
                        }
                    }
                    active != 0
                });
                states.iter().any(|s| !s.limit && !s.output_limit)
            });
            states.into_iter().zip(specs).map(|(s,spec)| {
                if token.is_cancelled() { return ToolResult::error("Search cancelled"); }
                finish_search(s.output,s.count,s.limit,s.output_limit,false,s.elided,spec.clamped,spec.max,spec.tokens)
            }).collect::<Vec<_>>()
        }).await;
        Some(result.unwrap_or_else(|e| (0..count).map(|_|ToolResult::error(e.to_string())).collect()))
    }

    pub(super) async fn run(&self, args: Value, config: &AppConfig, cancellation: CancellationToken) -> ToolResult {
        let _cancel_on_drop = cancellation.clone().drop_guard();
        if cancellation.is_cancelled() { return ToolResult::error("Search cancelled"); }
        // An empty `path` is falsy in the TS and falls back to the work dir.
        let search_path = match arg_str(&args, "path").filter(|p| !p.is_empty()) {
            Some(p) => match resolve_safe_path(p, &config.work_dir, false) {
                Ok(p) => p,
                Err(e) => return ToolResult::error(e),
            },
            None => config.work_dir.clone(),
        };

        let requested_context = arg_u64(&args, "context")
            .map(|value| usize::try_from(value).unwrap_or(usize::MAX))
            .unwrap_or(0);
        let context_lines = requested_context.min(MAX_CONTEXT_LINES);
        let context_clamped = requested_context > context_lines;
        let include_pattern = arg_str(&args, "include");
        let ignore_case = arg_bool(&args, "ignoreCase");
        let requested_max_results = arg_u64(&args, "maxResults");
        if requested_max_results == Some(0) {
            return ToolResult::error("maxResults must be positive");
        }
        let configured_max_results = entry_budget(config);
        let requested_max_results = requested_max_results
            .map(|value| usize::try_from(value).unwrap_or(usize::MAX))
            .unwrap_or(DEFAULT_MAX_RESULTS);
        let max_results = if configured_max_results == 0 {
            requested_max_results
        } else {
            requested_max_results.min(configured_max_results)
        };
        let max_results_clamped = requested_max_results > max_results;
        let files_only = arg_bool(&args, "filesOnly");
        let indexed = arg_bool(&args, "cache_inventory");
        let parallel_render = arg_bool(&args,"parallel_render");
        let workers = match args.get("workers") {
            None => 1,
            Some(value) => match value.as_u64() {
                Some(n) if (1..=MAX_SEARCH_WORKERS as u64).contains(&n) => n as usize,
                _ => return ToolResult::error("workers must be an integer from 1 to 8"),
            },
        };

        let pattern = match search_pattern(&args) {
            Ok(p)=>p,
            Err(e)=>return ToolResult::error(e),
        };
        let regex = match compile_regex(&pattern, ignore_case) {
            Ok(r) => r,
            Err(_) => return ToolResult::error(format!("Invalid regex: {pattern}")),
        };
        let plain_literal = plain_ascii_pattern(&pattern,ignore_case);
        let literal_index = if arg_bool(&args,"index_literals") && !ignore_case {
            args.get("literals").and_then(Value::as_array).map(|values| values.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>()).filter(|l|super::literal_index::eligible(l))
        } else { None };

        // include of the form "*.ext" is honoured as an extension filter, as in
        // the TS collectFiles.
        let ext_match: Option<String> = include_pattern
            .filter(|g| g.starts_with("*."))
            .map(|g| g[1..].to_string());

        let output_tokens = tool_output_token_budget(config);
        let output_bytes = approx_bytes_for_tokens(output_tokens);
        let (workers,cache_capacity)=crate::resource_pressure::recommended_with_cache(workers.min(config.scan_scheduler.slots()),config.performance.literal_index_files,config.performance.adaptive_workers);
        let permit = match config.scan_scheduler.acquire(workers,&cancellation).await {
            Ok(permit)=>permit,
            Err(error)=>return ToolResult::error(error),
        };
        let mut blocking_config = config.clone();
        let reclaim_cache=cache_capacity<blocking_config.performance.literal_index_files;
        blocking_config.performance.literal_index_files=cache_capacity;
        let worker_token = cancellation.clone();
        let (
            results,
            match_count,
            match_limit_reached,
            output_limit_reached,
            line_content_truncated,
        ) = match tokio::task::spawn_blocking(move || {
            let _permit=permit;
            if reclaim_cache {super::literal_index::reclaim(cache_capacity);}
            let matcher = build_ignore(&blocking_config);
            let finder = plain_literal.then(|| pattern.split('|')
                .map(|part| Finder::new(part.as_bytes())).collect::<Vec<_>>());
            let multi_literal = if files_only||context_lines==0{MultiLiteral::new(&pattern,ignore_case,!files_only)}else{None};
            let mut search = GrepSearch {
                cancellation: &worker_token,
                indexed,
                literal_index: literal_index.as_deref(),
                tuning:&blocking_config.performance,
                parallel_render,
                regex: &regex,
                needle: finder.as_deref(),
                multi_literal: multi_literal.as_ref(),
                ext_match: ext_match.as_deref(),
                matcher: &matcher,
                work_dir: &blocking_config.work_dir,
                context_lines,
                max_results,
                files_only,
                results: OutputCollector::new(
                    output_bytes.saturating_sub(OUTPUT_NOTICE_RESERVE_BYTES),
                ),
                match_count: 0,
                match_limit_reached: false,
                output_limit_reached: false,
                line_content_truncated: false,
            };
            if workers > 1 {
                let available = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
                search.walk_parallel_files(&search_path, workers.min(available).max(1));
            } else {
                search.walk(&search_path);
            }
            (
                search.results,
                search.match_count,
                search.match_limit_reached,
                search.output_limit_reached,
                search.line_content_truncated,
            )
        })
        .await
        {
            Ok(result) => result,
            Err(e) => return ToolResult::error(e.to_string()),
        };

        if cancellation.is_cancelled() { return ToolResult::error("Search cancelled"); }
        finish_search(results,match_count,match_limit_reached,output_limit_reached,
            context_clamped,line_content_truncated,max_results_clamped,max_results,output_tokens)
    }
}

fn finish_search(
    results: OutputCollector, match_count: usize, match_limit_reached: bool,
    output_limit_reached: bool, context_clamped: bool, line_content_truncated: bool,
    max_results_clamped: bool, max_results: usize, output_tokens: u64,
) -> ToolResult {
        if results.is_empty() && match_count == 0 {
            return ToolResult::text("No matches found.");
        }

        let mut reasons = Vec::new();
        if match_limit_reached {
            reasons.push(format!("stopped at {max_results} matches"));
        }
        if output_limit_reached {
            reasons.push(format!(
                "stopped at the configured {output_tokens}-token model-output limit"
            ));
        }
        if context_clamped {
            reasons.push(format!("context capped at {MAX_CONTEXT_LINES} lines"));
        }
        if line_content_truncated {
            reasons.push("long result lines were elided".to_string());
        }
        if match_limit_reached && max_results_clamped {
            reasons.push(format!("maxResults capped at {max_results}"));
        }

        let output_truncated = results.truncated;
        let mut output = results.text;
        if !reasons.is_empty() {
            if !output.is_empty() {
                output.push_str("\n\n");
            }
            output.push_str(&format!("(truncated: {})", reasons.join("; ")));
        }
        let bounded = truncate_text(&output, output_tokens);
        ToolResult::text(bounded.text)
            .with_truncation(!reasons.is_empty() || output_truncated || bounded.truncated)
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    #[test]
    fn fused_regex_cache_preserves_case_and_stricter_size_limit() {
        let pattern = "^CFPlusCacheTest$";
        for _ in 0..2 {
            assert!(!compile_cached_regex(pattern, false, true).unwrap().is_match("cfpluscachetest"));
            assert!(compile_cached_regex(pattern, true, true).unwrap().is_match("cfpluscachetest"));
        }
        // Find an expression admitted by ordinary compilation but rejected
        // by the fused size cap, then ensure the ordinary cache cannot
        // supply it to a fused request.
        let large = [16,32,64,128].into_iter().map(|n| format!(r"\p{{L}}{{{n}}}")).find(|p| {
            RegexBuilder::new(p).size_limit(FUSED_REGEX_SIZE_LIMIT).build().is_err()
                && compile_regex(p, false).is_ok()
        }).expect("fixture exceeding fused but not ordinary size limit");
        assert!(compile_cached_regex(&large, false, true).is_err());
        for i in 0..FUSED_REGEX_CACHE_ENTRIES+2 {
            assert!(compile_cached_regex(&format!("^cfplus-bound-{i}$"), false, true).is_ok());
        }
        assert!(FUSED_REGEX_CACHE.get().unwrap().lock().unwrap().len() <= FUSED_REGEX_CACHE_ENTRIES);
    }
    #[test]
    fn parallel_workers_are_reused_across_many_batches() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..513 {
            std::fs::write(dir.path().join(format!("f{i:04}.txt")), "needle").unwrap();
        }
        let config = crate::config::default_config(dir.path().to_path_buf());
        let matcher = build_ignore(&config);
        let token = CancellationToken::new();
        let regex = Regex::new("needle").unwrap();
        let mut search = GrepSearch {
            cancellation: &token, indexed: false, literal_index: None,
            parallel_render: false, tuning: &config.performance, regex: &regex,
            needle: None, multi_literal: None, ext_match: None, matcher: &matcher, work_dir: &config.work_dir,
            context_lines: 0, max_results: 1024, files_only: true,
            results: OutputCollector::new(64 * 1024), match_count: 0,
            match_limit_reached: false, output_limit_reached: false, line_content_truncated: false,
        };
        let mut ids = std::collections::HashSet::new();
        let mut count = 0;
        let mut seen = std::collections::HashSet::new();
        search.walk_parallel_batches(dir.path(), 4,
            |_, path| (std::thread::current().id(), path.to_path_buf()),
            |_, paths, results| {
                assert_eq!(paths.len(), results.len());
                for (path, (id, returned)) in paths.iter().zip(results) {
                    assert_eq!(path, &returned);
                    assert!(seen.insert(returned));
                    ids.insert(id);
                    count += 1;
                }
            });
        assert_eq!(count, 513);
        assert_eq!(ids.len(), 4);
    }
    #[test]
    fn scanner_stops_when_cancelled_between_buffers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.txt");
        std::fs::write(&path, "x\n".repeat(200_000)).unwrap();
        let token = CancellationToken::new();
        let mut seen = 0;
        scan_text_lines(&path, &token, None, |_, _| {
            seen += 1;
            token.cancel();
            true
        });
        assert!(seen > 0 && seen <= 32768, "scanned {seen} lines");
    }
    #[test]
    fn literal_prefilter_matches_reference_across_buffer_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.txt");
        let needle = "NEEDLE";
        let finder = Finder::new(needle.as_bytes());
        let token = CancellationToken::new();
        for offset in [0, 8190, 65530, 65533, 65535, 65536, 131070] {
            let mut bytes = b"ordinary\n".repeat(offset / 9);
            bytes.resize(offset, b'x');
            bytes.extend_from_slice(b"NEEDLE\r\n\xffNEEDLE\n");
            bytes.extend_from_slice(&b"absent\n".repeat(30000));
            bytes.extend_from_slice(b"lastNEEDLE");
            std::fs::write(&path, bytes).unwrap();
            let collect = |prefilter| {
                let mut hits = Vec::new();
                scan_text_lines(&path, &token, prefilter, |n, line| {
                    if line.contains(needle) { hits.push((n, line.to_owned())); }
                    true
                });
                hits
            };
            assert_eq!(collect(Some(std::slice::from_ref(&finder))), collect(None), "offset={offset}");
        }
    }
    #[test]
    fn literal_prefilter_preserves_binary_sniff_and_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.txt");
        let regex = Regex::new("NEEDLE").unwrap();
        let finder = Finder::new(b"NEEDLE");
        let token = CancellationToken::new();
        for bytes in [b"\0NEEDLE".as_slice(), b"".as_slice(), b"NEEDLE\n".as_slice()] {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(file_has_match(&path, &regex, Some(std::slice::from_ref(&finder)), &token),
                file_has_match(&path, &regex, None, &token));
        }
    }
    #[test]
    fn binary_extension_lookup_matches_original_policy() {
        for ext in BINARY_EXTENSIONS {
            assert!(is_binary_extension(ext));
            assert!(is_binary_extension(&ext.to_ascii_uppercase()));
            let mixed: String = ext.chars().enumerate().map(|(i,c)| if i%2==0 {c.to_ascii_uppercase()}else{c}).collect();
            assert!(is_binary_extension(&mixed));
        }
        for ext in ["", ".", ".c", ".rs", ".pngx", ".PNG ", ".psp2dmpx", ".é", ".\0png", ".verylongextension", "png"] {
            assert_eq!(is_binary_extension(ext), BINARY_EXTENSIONS.iter().any(|binary| ext.eq_ignore_ascii_case(binary)), "{ext:?}");
        }
        for a in b'a'..=b'z' { for b in b'a'..=b'z' {
            let ext=format!(".{}{}",a as char,b as char);
            assert_eq!(is_binary_extension(&ext), BINARY_EXTENSIONS.iter().any(|binary| ext.eq_ignore_ascii_case(binary)));
        }}
    }
    #[test]
    fn file_match_streaming_parity_across_boundaries_and_binary_sniff(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("fixture.txt");
        let token=CancellationToken::new();
        let needles=[Finder::new(b"NEEDLE"),Finder::new(b"ALT")];
        let regex=Regex::new("NEEDLE|ALT").unwrap();
        let check=|bytes:&[u8],expected:bool|{
            std::fs::write(&path,bytes).unwrap();
            assert_eq!(file_has_match(&path,&regex,None,&token),expected);
            assert_eq!(file_has_match(&path,&regex,Some(&needles),&token),expected);
        };
        check(b"",false);check(b"NEE\nDLE",false);check(b"\xffNEEDLE",true);
        check(b"NEEDLE\0",false);check(b"ALT\r\n",true);
        for boundary in [8192,65536,131072] {
            for split in 0..=6 {
                let mut bytes=vec![b'x';boundary-split];bytes.extend_from_slice(b"NEEDLE");bytes.extend_from_slice(&[b'x';7]);
                check(&bytes,true);
                bytes[boundary-split+2]=b'\n';check(&bytes,false);
            }
        }
        let mut bytes=vec![b'x';65536*3];bytes[8192]=0;bytes.extend_from_slice(b"ALT");check(&bytes,true);
        bytes[8191]=0;check(&bytes,false);
        check(b"NEEDLE",true);token.cancel();assert!(!file_has_match(&path,&regex,Some(&needles),&token));
    }
    #[cfg(unix)]
    #[test]
    fn streaming_file_match_does_not_follow_final_symlink(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("file");let link=dir.path().join("link");
        std::fs::write(&path,b"NEEDLE").unwrap();std::os::unix::fs::symlink(&path,&link).unwrap();
        assert!(!file_has_match(&link,&Regex::new("NEEDLE").unwrap(),Some(&[Finder::new(b"NEEDLE")]),&CancellationToken::new()));
    }
    #[test]
    fn many_literal_stream_matches_reference_and_preserves_boundaries(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("test.txt");
        let token=CancellationToken::new();
        let pattern=(0..64).map(|i|format!("MARKER{i:02}")).collect::<Vec<_>>().join("|");
        let multi=MultiLiteral::new(&pattern,false,false).unwrap();let regex=Regex::new(&pattern).unwrap();
        assert!(MultiLiteral::new(&pattern,true,false).is_none());
        assert!(MultiLiteral::new(&format!("{pattern}|x"),false,false).is_none());
        assert!(MultiLiteral::new("a|b|c|d|e|f|g|h|.*",false,false).is_none());
        for body in [b"".as_slice(),b"ordinary",b"\xffMARKER31",b"MARKER31\0",b"MARK\nER31"]{
            std::fs::write(&path,body).unwrap();assert_eq!(multi.file_matches(&path,&token),file_has_match(&path,&regex,None,&token));
        }
        let mut body=vec![b'x';10*1024*1024];
        for boundary in [65536,1048576,2097152,9437184] {
            for split in [1,4,7] {
                let start=boundary-split;body[start..start+8].copy_from_slice(b"MARKER63");
                std::fs::write(&path,&body).unwrap();assert!(multi.file_matches(&path,&token));
                assert!(file_has_match(&path,&regex,None,&token));
                body[start..start+8].fill(b'x');
            }
        }
        std::fs::write(&path,&body).unwrap();assert!(!multi.file_matches(&path,&token));
        body[8191]=0;body[9000..9008].copy_from_slice(b"MARKER01");std::fs::write(&path,&body).unwrap();assert!(!multi.file_matches(&path,&token));
        token.cancel();assert!(!multi.file_matches(&path,&token));
    }
    #[tokio::test]
    async fn many_literal_serial_and_parallel_match_reference(){
        let dir=tempfile::tempdir().unwrap();let cfg=crate::config::default_config(dir.path().to_path_buf());let session=SessionState::new();
        let literals=(0..32).map(|i|format!("MARKER{i:02}")).collect::<Vec<_>>();
        for i in 0..40 {std::fs::write(dir.path().join(format!("f{i:02}.c")),if i%3==0{"MARKER31"}else{"ordinary"}).unwrap();}
        let reference=Grep.call(json!({"pattern":format!("(?:{})",literals.join("|")),"filesOnly":true}),&cfg,&session).await;
        assert!(!reference.is_error);assert_eq!(reference.joined_text().lines().count(),14);
        for workers in [1,4]{let actual=Grep.call(json!({"literals":literals,"filesOnly":true,"workers":workers}),&cfg,&session).await;assert!(!actual.is_error);assert_eq!(actual.joined_text(),reference.joined_text());}
    }
    #[tokio::test]
    async fn fused_file_only_ascii_matches_independent_searches(){
        let dir=tempfile::tempdir().unwrap();let cfg=crate::config::default_config(dir.path().to_path_buf());let session=SessionState::new();
        let mut boundary=vec![b'x';65533];boundary.extend_from_slice(b"MARKER\xff\nOTHER\n");
        for (name,bytes) in [("a",boundary),("b",b"MARKER OTHER\n".to_vec()),("c",b"\0MARKER\n".to_vec()),("d",b"ordinary\n".to_vec())]{std::fs::write(dir.path().join(name),bytes).unwrap();}
        let queries=vec![json!({"pattern":"MARKER","filesOnly":true,"maxResults":1}),json!({"pattern":"MARK|OTHER","filesOnly":true}),json!({"pattern":"MARKER","filesOnly":true}),json!({"pattern":"MISSING","filesOnly":true}),json!({"pattern":"OTHER","filesOnly":true})];
        let query_refs: Vec<_> = queries.iter().collect();
        let actual=Grep::fused_file_queries(&query_refs,&cfg,CancellationToken::new()).await.unwrap();
        for (query,result) in queries.into_iter().zip(actual){let expected=Grep.call(query,&cfg,&session).await;assert_eq!(result.joined_text(),expected.joined_text());assert_eq!(result.audit.truncated,expected.audit.truncated);}
    }
    #[tokio::test]
    async fn large_rendered_literal_search_preserves_output_and_context(){
        let dir=tempfile::tempdir().unwrap();let cfg=crate::config::default_config(dir.path().to_path_buf());let session=SessionState::new();
        let literals=(0..32).map(|i|format!("MARKER{i:02}")).collect::<Vec<_>>();
        let path=dir.path().join("large.txt");let mut bytes=vec![b'x';2*1024*1024];
        for positive in [false,true]{
            if positive{bytes[65531..65539].copy_from_slice(b"MARKER31");bytes[65540]=0xff;}
            std::fs::write(&path,&bytes).unwrap();
            for context in [0,1]{
                let expected=Grep.call(json!({"pattern":format!("(?:{})",literals.join("|")),"context":context}),&cfg,&session).await;
                for workers in [1,4]{
                    let actual=Grep.call(json!({"literals":literals,"workers":workers,"parallel_render":true,"context":context}),&cfg,&session).await;
                    assert_eq!(actual.joined_text(),expected.joined_text());
                    assert_eq!(actual.is_error,expected.is_error);
                }
                assert_eq!(expected.joined_text().contains("MARKER31"),positive);
            }
        }
    }
    #[test]
    fn rendered_multi_literal_uses_regex_order_and_lossy_offsets(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("large.txt");let token=CancellationToken::new();
        for pattern in ["AB|ABC|A|B|C|DE|FG|HI|JK","ABC|AB|A|B|C|DE|FG|HI|JK"]{
            let mut bytes=vec![b'x';65533];bytes.extend_from_slice(b"\xffABC\n\xffAB\nordinary\n");
            std::fs::write(&path,&bytes).unwrap();
            let regex=Regex::new(pattern).unwrap();let multi=MultiLiteral::new(pattern,false,true).unwrap();
            let mut expected=Vec::new();let mut actual=Vec::new();
            scan_text_lines(&path,&token,None,|n,line|{if let Some(m)=regex.find(line){expected.push((n,m.start(),m.end(),line.to_owned()));}true});
            multi.scan_rendered(&path,&token,None,|n,line,(start,end)|{actual.push((n,start,end,line.to_owned()));true});
            assert_eq!(actual,expected);
        }
    }
    #[test]
    fn grep_result_rendering_preserves_utf8_focus_and_exact_budgets() {
        assert_eq!(
            render_result_line_range("m😀.rs", 100, "-", "abc", None, 5),
            ("m😀".into(), true),
        );
        assert_eq!(
            render_result_line_range(
                "f", 9, ":", "0123456789####abcdefghijklmnopqrstuvwxyz", Some((10, 14)), 20,
            ),
            ("f:9:... 89####ab ...".into(), true),
        );
        assert_eq!(
            render_result_line_range("f", 0, "-", "é", None, 6),
            ("f:0-é".into(), false),
        );
        assert_eq!(
            render_result_line_range("f", 10, ":", "ignored", None, 5),
            ("f:10:".into(), false),
        );
    }
    #[test]
    fn single_literal_rendered_search_has_bounded_large_line_path(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("large.txt");let token=CancellationToken::new();
        let pattern="NEEDLE";
        let regex=Regex::new(pattern).unwrap();
        let multi=MultiLiteral::new(pattern,false,true).expect("single exact rendered literal must support bounded large-line scanning");
        let mut bytes=vec![b'x';2*1024*1024];bytes[65533..65539].copy_from_slice(b"NEEDLE");
        std::fs::write(&path,&bytes).unwrap();
        let full=std::str::from_utf8(&bytes).unwrap();let found=regex.find(full).unwrap();let mut hits=0;
        multi.scan_rendered(&path,&token,Some((&[Finder::new(pattern.as_bytes())],&regex)),|n,line,range|{
            hits+=1;assert_eq!(n,1);assert!(line.len()<=2*MAX_RENDERED_LINE_BYTES+1024);
            for budget in [12,18,20,64,1024,4096]{
                assert_eq!(render_result_line_range("f",n,":",line,Some(range),budget),render_result_line("f",n,":",full,Some(found),budget));
            }true
        });assert_eq!(hits,1);
    }
    #[test]
    fn large_ascii_rendering_retains_only_a_bounded_exact_window(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("large.txt");let token=CancellationToken::new();
        let pattern="ABCDEF|ABC|AB|C|DE|FG|HI|JK|LM";
        let multi=MultiLiteral::new(pattern,false,true).unwrap();let regex=Regex::new(pattern).unwrap();
        for pos in [0,65531,65534,1048574,2*1024*1024-6]{
            let mut bytes=vec![b'x';2*1024*1024];bytes[..8].copy_from_slice(b"01234567");bytes[pos..pos+6].copy_from_slice(b"ABCDEF");
            for trailing in [false,true]{
                let mut file=bytes.clone();if trailing{file.push(b'\n');}std::fs::write(&path,&file).unwrap();
                let full=std::str::from_utf8(&bytes).unwrap();let m=regex.find(full).unwrap();let mut hits=0;
                multi.scan_rendered(&path,&token,None,|n,line,range|{
                    hits+=1;assert_eq!(n,1);assert!(line.len()<=2*MAX_RENDERED_LINE_BYTES+1024,"unbounded scratch exposed {} bytes",line.len());
                    for budget in [1,12,18,20,64,1024,4096]{
                        assert_eq!(render_result_line_range("f",n,":",line,Some(range),budget),render_result_line("f",n,":",full,Some(m),budget),"pos={pos}, budget={budget}");
                    }true
                });assert_eq!(hits,1);
            }
        }
    }
}

struct OutputCollector {
    text: String,
    max_bytes: usize,
    truncated: bool,
}

impl OutputCollector {
    fn new(max_bytes: usize) -> Self {
        Self {
            text: String::new(),
            max_bytes,
            truncated: false,
        }
    }

    fn push_line(&mut self, line: &str) -> bool {
        let separator = usize::from(!self.text.is_empty());
        if self
            .text
            .len()
            .saturating_add(separator)
            .saturating_add(line.len())
            > self.max_bytes
        {
            self.truncated = true;
            return false;
        }
        if separator > 0 {
            self.text.push('\n');
        }
        self.text.push_str(line);
        true
    }

    fn remaining_line_bytes(&self) -> usize {
        let separator = usize::from(!self.text.is_empty());
        self.max_bytes
            .saturating_sub(self.text.len().saturating_add(separator))
    }

    fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

}

fn render_result_line(
    path: &str,
    line_number: usize,
    marker: &str,
    line: &str,
    matched_range: Option<regex::Match<'_>>,
    max_bytes: usize,
) -> (String, bool) {
    render_result_line_range(path,line_number,marker,line,matched_range.map(|m|(m.start(),m.end())),max_bytes)
}

fn render_result_line_range(
    path: &str,
    line_number: usize,
    marker: &str,
    line: &str,
    matched_range: Option<(usize, usize)>,
    max_bytes: usize,
) -> (String, bool) {
    let prefix_len = path.len() + line_number.max(1).ilog10() as usize + 2 + marker.len();
    if prefix_len >= max_bytes {
        let prefix = format!("{path}:{line_number}{marker}");
        let mut rendered = String::with_capacity(max_bytes);
        let truncated = append_bounded_line(&mut rendered, &prefix, None, max_bytes);
        return (rendered, truncated);
    }

    let available = max_bytes - prefix_len;
    let mut rendered = String::with_capacity(prefix_len + line.len().min(available));
    write!(rendered, "{path}:{line_number}{marker}").unwrap();
    let truncated = append_bounded_line(&mut rendered, line, matched_range, available);
    (rendered, truncated)
}

fn append_bounded_line(
    output: &mut String,
    line: &str,
    focus: Option<(usize, usize)>,
    max_bytes: usize,
) -> bool {
    if line.len() <= max_bytes {
        output.push_str(line);
        return false;
    }
    if max_bytes <= 8 {
        output.push_str(&line[..floor_char_boundary(line, max_bytes)]);
        return true;
    }

    let content_bytes = max_bytes - 8;
    let (focus_start, focus_end) = focus.unwrap_or((0, 0));
    let focus_len = focus_end.saturating_sub(focus_start);
    let (mut start, mut end) = if focus_len >= content_bytes {
        (
            focus_start,
            focus_start.saturating_add(content_bytes).min(line.len()),
        )
    } else {
        let surrounding = content_bytes - focus_len;
        let before = surrounding / 2;
        let mut start = focus_start.saturating_sub(before);
        let mut end = focus_end.saturating_add(surrounding - (focus_start - start));
        if end > line.len() {
            let shift = end - line.len();
            start = start.saturating_sub(shift);
            end = line.len();
        }
        (start, end)
    };

    start = floor_char_boundary(line, start);
    end = floor_char_boundary(line, end.max(start));
    if start > 0 {
        output.push_str("... ");
    }
    output.push_str(&line[start..end]);
    if end < line.len() {
        output.push_str(" ...");
    }
    true
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    if index >= text.len() {
        return text.len();
    }
    let mut index = index;
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

//! Ceilings on model-visible tool output and semantic file/list windows.
//!
//! Tool-specific paging remains preferable because it gives the model a precise
//! continuation. The connector-wide policy is the fallback that prevents any
//! built-in or bridged result from bypassing the context bound.

use std::collections::VecDeque;
use std::io::{self, Write};

use serde_json::Value;
use crate::output_accounting::{json_payload_bytes, utf16_units};

use crate::types::{AppConfig, ToolContent, ToolResult};

pub const DEFAULT_MAX_TOOL_OUTPUT_TOKENS: u64 = 10_000;
pub const DEFAULT_MAX_FILE_LINES: usize = 1_000;
pub const DEFAULT_MAX_FILE_BYTES: usize = 131_072;
pub const DEFAULT_MAX_ENTRIES: usize = 500;
pub const DEFAULT_MAX_TREE_NODES: usize = 1_000;
const APPROX_BYTES_PER_TOKEN: u64 = 4;

pub fn tool_output_token_budget(config: &AppConfig) -> u64 {
    config
        .output
        .max_tool_output_tokens
        .unwrap_or(DEFAULT_MAX_TOOL_OUTPUT_TOKENS)
        .max(1)
}

pub fn resolve_requested_output_tokens(config: &AppConfig, requested: Option<u64>) -> u64 {
    requested
        .filter(|tokens| *tokens > 0)
        .unwrap_or(DEFAULT_MAX_TOOL_OUTPUT_TOKENS)
        .min(tool_output_token_budget(config))
}

pub fn supports_inspection_budget(name:&str)->bool {
    matches!(name,"read_file"|"read_files"|"grep"|"grep_batch"|"glob"|"tree"|"list_directory"|"inspect_batch"|"analyze_log"|"analyze_profile"|"project_overview"|"code_navigate"|"recall"|"symbol_index"|"project_context"|"compare_files"|"analyze_binary"|"project_graph"|"find_references"|"analyze_crash"|"repository_index")
}

/// Narrow the effective request ceiling without changing shared config.
/// Batch subrequests inherit their parent's already narrowed ceiling.
pub fn inspection_config<'a>(config:&'a AppConfig,name:&str,args:&Value)->Result<std::borrow::Cow<'a,AppConfig>,String>{
    use std::borrow::Cow;
    if !supports_inspection_budget(name){return Ok(Cow::Borrowed(config))}
    let ceiling=tool_output_token_budget(config);
    let requested=match args.get("output_tokens") {
        None=>config.output.tool_default_tokens.get(name).copied().unwrap_or(ceiling),
        Some(value)=>value.as_u64().filter(|v|*v>=128).ok_or("output_tokens must be an integer of at least 128")?,
    };
    let budget=requested.min(ceiling);
    if budget==ceiling {return Ok(Cow::Borrowed(config))}
    let mut scoped=config.clone();
    scoped.output.max_tool_output_tokens=Some(budget);
    Ok(Cow::Owned(scoped))
}

/// Native inspection schemas advertise the optional request override.
pub fn inspection_schema(name:&str,mut schema:Value)->Value{
    if supports_inspection_budget(name) && let Some(properties)=schema.get_mut("properties").and_then(Value::as_object_mut){
        properties.insert("output_tokens".into(),serde_json::json!({"type":"integer","minimum":128,"description":"Optional approximate output-token budget for this inspection; cannot exceed the configured ceiling."}));
    }
    schema
}

#[cfg(test)]
mod inspection_budget_tests {
    use super::*;
    #[test]
    fn defaults_override_and_nested_ceiling() {
        let mut cfg=crate::config::default_config(std::path::PathBuf::from("."));
        cfg.output.max_tool_output_tokens=Some(65536);
        cfg.output.tool_default_tokens.insert("grep".into(),8192);
        assert!(cfg.output.validate().is_ok());
        assert_eq!(tool_output_token_budget(&inspection_config(&cfg,"grep",&serde_json::json!({})).unwrap()),8192);
        assert_eq!(tool_output_token_budget(&inspection_config(&cfg,"grep",&serde_json::json!({"output_tokens":100000})).unwrap()),65536);
        let small=inspection_config(&cfg,"grep",&serde_json::json!({"output_tokens":2048})).unwrap();
        assert_eq!(tool_output_token_budget(&inspection_config(&small,"read_file",&serde_json::json!({"output_tokens":4096})).unwrap()),2048);
        assert!(inspection_config(&cfg,"grep",&serde_json::json!({"output_tokens":0})).is_err());
        assert_eq!(tool_output_token_budget(&inspection_config(&cfg,"exec_command",&serde_json::json!({"output_tokens":128})).unwrap()),65536);
        cfg.output.tool_default_tokens.insert("exec_command".into(),128);
        assert!(cfg.output.validate().is_err());
    }
}

pub fn approx_token_count(text: &str) -> u64 {
    (utf16_units(text) as u64).div_ceil(APPROX_BYTES_PER_TOKEN)
}

pub fn approx_bytes_for_tokens(tokens: u64) -> usize {
    usize::try_from(tokens.saturating_mul(APPROX_BYTES_PER_TOKEN)).unwrap_or(usize::MAX)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextTruncation {
    pub text: String,
    pub original_token_count: u64,
    pub truncated: bool,
}

pub fn truncate_text(text: &str, max_output_tokens: u64) -> TextTruncation {
    truncate_text_segments(&[text], utf16_units(text), max_output_tokens)
}

fn truncate_text_segments(
    texts: &[&str],
    original_units: usize,
    max_output_tokens: u64,
) -> TextTruncation {
    let original_token_count = (original_units as u64).div_ceil(APPROX_BYTES_PER_TOKEN);
    let budget_units = usize::try_from(
        max_output_tokens
            .max(1)
            .saturating_mul(APPROX_BYTES_PER_TOKEN),
    )
    .unwrap_or(usize::MAX);

    if original_units <= budget_units {
        return TextTruncation {
            text: texts.join("\n"),
            original_token_count,
            truncated: false,
        };
    }

    let detailed_marker = format!(
        "\n\n[... output truncated; original approximate token count: {original_token_count} ...]\n\n"
    );
    let marker = if detailed_marker.encode_utf16().count() + 2 <= budget_units {
        detailed_marker
    } else if 7 <= budget_units {
        "\n...\n".to_string()
    } else {
        "...".to_string()
    };
    let marker_units = marker.encode_utf16().count();

    let retained_units = budget_units - marker_units;
    let head_units = retained_units / 2;
    let tail_units = retained_units - head_units;
    let head = text_segments_prefix(texts, head_units);
    let tail = text_segments_suffix(texts, tail_units);

    TextTruncation {
        text: format!("{head}{marker}{tail}"),
        original_token_count,
        truncated: true,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolResultBudgetOutcome {
    pub text_truncated: bool,
    pub structured_content_truncated: bool,
}

pub fn enforce_tool_result_budget(
    result: &mut ToolResult,
    max_output_tokens: u64,
) -> ToolResultBudgetOutcome {
    let max_output_tokens = max_output_tokens.max(1);
    let mut text_size = TextSize::from_content(&result.content);
    let original_text_tokens = text_size.tokens();

    let original_structured_tokens = result
        .structured_content
        .as_ref()
        .map(serialized_token_count)
        .unwrap_or(0);
    let structured_content_truncated = original_structured_tokens > max_output_tokens;
    if structured_content_truncated {
        const NOTICE: &str = "Oversized structuredContent omitted. Retry with narrower arguments.";
        result.structured_content = None;
        result.is_error = true;
        result.content.insert(0, ToolContent::Text(NOTICE.to_owned()));
        text_size.add(NOTICE);
    }

    let text_truncated = truncate_text_content_blocks(&mut result.content, text_size, max_output_tokens);
    if text_truncated || structured_content_truncated {
        result.audit.truncated = Some(true);
        let original_tokens = original_text_tokens.saturating_add(original_structured_tokens);
        result.audit.original_output_tokens = Some(
            result
                .audit
                .original_output_tokens
                .unwrap_or(0)
                .max(original_tokens),
        );
    }

    ToolResultBudgetOutcome {
        text_truncated,
        structured_content_truncated,
    }
}

pub fn fill_text_mirror_with_budget(result: &mut ToolResult, max_output_tokens: u64) -> bool {
    let max_output_tokens = max_output_tokens.max(1);
    let mut text_size = TextSize::default();
    let text_blocks: Vec<_> = text_blocks(&result.content)
        .inspect(|text| text_size.add(text))
        .collect();
    let original_text_tokens = text_size.tokens();
    let mut candidate_budget = max_output_tokens;

    for _ in 0..16 {
        // Retry against borrowed text only. Never copy images, resource
        // links or discarded text just to measure a candidate mirror.
        let replace_text = candidate_budget == 0 || original_text_tokens > candidate_budget;
        let text = if candidate_budget == 0 {
            String::new()
        } else if replace_text {
            truncate_text_segments(&text_blocks, text_size.joined_units, candidate_budget).text
        } else {
            text_blocks.join("\n")
        };
        let structured_tokens = text_mirror_tokens(&text);
        if structured_tokens <= max_output_tokens {
            let truncated = candidate_budget < max_output_tokens;
            if candidate_budget == 0 {
                result.content.retain(|item| !matches!(item, ToolContent::Text(_)));
            } else if replace_text {
                replace_text_content_blocks(&mut result.content, text.clone());
            }
            let mut object = serde_json::Map::new();
            object.insert("content".to_owned(), Value::String(text));
            result.structured_content = Some(Value::Object(object));
            if truncated {
                result.audit.truncated = Some(true);
                result.audit.original_output_tokens = Some(
                    result
                        .audit
                        .original_output_tokens
                        .unwrap_or(0)
                        .max(original_text_tokens),
                );
            }
            return truncated;
        }

        if candidate_budget == 0 {
            break;
        }
        let scaled = candidate_budget
            .saturating_mul(max_output_tokens)
            .checked_div(structured_tokens.max(1))
            .unwrap_or(0);
        candidate_budget = scaled.min(candidate_budget - 1);
    }

    result.is_error = true;
    result.structured_content = None;
    result.content = vec![ToolContent::Text(
        truncate_text(
            "The configured model-output token limit is too small to serialize this tool's required structured response.",
            max_output_tokens,
        )
        .text,
    )];
    result.audit.truncated = Some(true);
    result.audit.original_output_tokens = Some(
        result
            .audit
            .original_output_tokens
            .unwrap_or(0)
            .max(original_text_tokens),
    );
    true
}

fn truncate_text_content_blocks(
    content: &mut Vec<ToolContent>,
    size: TextSize,
    max_output_tokens: u64,
) -> bool {
    if max_output_tokens == 0 {
        content.retain(|item| !matches!(item, ToolContent::Text(_)));
        return size.blocks > 0;
    }

    if size.tokens() <= max_output_tokens {
        return false;
    }

    let text_blocks: Vec<_> = text_blocks(content).collect();
    let truncated = truncate_text_segments(&text_blocks, size.joined_units, max_output_tokens).text;
    replace_text_content_blocks(content, truncated);
    true
}

fn replace_text_content_blocks(content: &mut Vec<ToolContent>, text: String) {
    let mut replacement = Some(text);
    content.retain_mut(|item| {
        let ToolContent::Text(old) = item else {
            return true;
        };
        let Some(text) = replacement.take() else {
            return false;
        };
        *old = text;
        true
    });
}

fn text_blocks(content: &[ToolContent]) -> impl Iterator<Item = &str> {
    content.iter().filter_map(|item| match item {
        ToolContent::Text(text) => Some(text.as_str()),
        ToolContent::Image { .. } | ToolContent::ResourceLink(_) => None,
    })
}

#[derive(Clone, Copy, Default)]
struct TextSize {
    blocks: usize,
    joined_units: usize,
    block_tokens: u64,
}

impl TextSize {
    fn from_content(content: &[ToolContent]) -> Self {
        let mut size = Self::default();
        for text in text_blocks(content) {
            size.add(text);
        }
        size
    }

    fn add(&mut self, text: &str) {
        let units = utf16_units(text);
        self.joined_units = self.joined_units
            .saturating_add(units)
            .saturating_add(usize::from(self.blocks > 0));
        self.block_tokens = self.block_tokens
            .saturating_add((units as u64).div_ceil(APPROX_BYTES_PER_TOKEN));
        self.blocks += 1;
    }

    // The wire budget rounds each text block independently. The truncation
    // marker instead reports the exact count of the joined text.
    fn tokens(&self) -> u64 {
        let separators = self.blocks.saturating_sub(1) as u64;
        self.block_tokens.saturating_add(separators.div_ceil(APPROX_BYTES_PER_TOKEN))
    }
}

pub(crate) fn serialized_token_count(value: &Value) -> u64 {
    if let Some(object) = value.as_object()
        && object.len() == 1
        && let Some(text) = object.get("content").and_then(Value::as_str)
    {
        return text_mirror_tokens(text);
    }
    let bytes = compact_json_bytes(value);
    if bytes == u64::MAX { u64::MAX } else { bytes.div_ceil(APPROX_BYTES_PER_TOKEN) }
}

pub(crate) fn compact_json_bytes(value: &Value) -> u64 {
    json_value_bytes(value, 0)
}

// Count the actual compact JSON representation, without writing strings or
// allocating an intermediate JSON document. Numbers retain serde_json's
// exact formatting, and deeply nested input falls back to the old writer.
fn json_value_bytes(value: &Value, depth: usize) -> u64 {
    if depth >= 64 || value.is_number() {
        let mut counter = ByteCounter::default();
        return if serde_json::to_writer(&mut counter, value).is_ok() { counter.len } else { u64::MAX };
    }
    match value {
        Value::Null => 4,
        Value::Bool(v) => if *v { 4 } else { 5 },
        Value::String(text) => 2u64.saturating_add(json_payload_bytes(text)),
        Value::Array(items) => items.iter().fold(2u64.saturating_add(items.len().saturating_sub(1) as u64),
            |n, item| n.saturating_add(json_value_bytes(item, depth + 1))),
        Value::Object(items) => items.iter().fold(2u64.saturating_add(items.len().saturating_sub(1) as u64),
            |n, (key, item)| n.saturating_add(3).saturating_add(json_payload_bytes(key))
                .saturating_add(json_value_bytes(item, depth + 1))),
        Value::Number(_) => unreachable!("numbers counted by serializer"),
    }
}

// Compact serde_json encoding of {"content":"..."} is 14 bytes plus
// the escaped payload. Count without allocating or invoking the serializer.
fn text_mirror_tokens(text: &str) -> u64 {
    14u64.saturating_add(json_payload_bytes(text)).div_ceil(APPROX_BYTES_PER_TOKEN)
}

#[derive(Default)]
struct ByteCounter {
    len: u64,
}

impl Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.len = self.len.saturating_add(bytes.len() as u64);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn utf16_prefix_end(text: &str, max_units: usize) -> (usize, usize) {
    // For ASCII the byte index is the UTF-16 index. Inspect only the
    // requested edge, not the potentially enormous discarded middle.
    let edge = text.len().min(max_units);
    if text.as_bytes()[..edge].is_ascii() {
        return (edge, edge);
    }
    let mut used = 0usize;
    let mut end = 0usize;
    // A complete UTF-8 block always costs at most its byte length in
    // UTF-16 units. Skip such blocks with the existing SIMD accounting,
    // then resolve the final boundary character by character.
    const BLOCK: usize = 4096;
    while max_units - used >= BLOCK && text.len() - end >= BLOCK {
        let mut next = end + BLOCK;
        while !text.is_char_boundary(next) { next -= 1; }
        used += utf16_units(&text[end..next]);
        end = next;
    }
    let base = end;
    for (index, character) in text[base..].char_indices() {
        let units = character.len_utf16();
        if used.saturating_add(units) > max_units {
            break;
        }
        used += units;
        end = base + index + character.len_utf8();
    }
    (end, used)
}

fn text_segments_prefix(texts: &[&str], max_units: usize) -> String {
    let mut remaining = max_units;
    let mut output = String::new();
    for (index, text) in texts.iter().enumerate() {
        if index > 0 {
            if remaining == 0 {
                break;
            }
            output.push('\n');
            remaining -= 1;
        }

        let (end, used) = utf16_prefix_end(text, remaining);
        output.push_str(&text[..end]);
        remaining -= used;
        if end < text.len() {
            break;
        }
    }
    output
}

fn text_segments_suffix(texts: &[&str], max_units: usize) -> String {
    let mut remaining = max_units;
    let mut parts = Vec::new();
    for index in (0..texts.len()).rev() {
        let text = texts[index];
        let (start, used) = utf16_suffix_start(text, remaining);
        parts.push(&text[start..]);
        remaining -= used;
        if start > 0 || index == 0 || remaining == 0 {
            break;
        }
        parts.push("\n");
        remaining -= 1;
    }
    parts.reverse();
    parts.concat()
}

fn utf16_suffix_start(text: &str, max_units: usize) -> (usize, usize) {
    let edge = text.len().min(max_units);
    let start = text.len() - edge;
    if text.as_bytes()[start..].is_ascii() {
        return (start, edge);
    }
    let mut used = 0usize;
    let mut start = text.len();
    const BLOCK: usize = 4096;
    while max_units - used >= BLOCK && start >= BLOCK {
        let mut next = start - BLOCK;
        while !text.is_char_boundary(next) { next += 1; }
        used += utf16_units(&text[next..start]);
        start = next;
    }
    for (index, character) in text[..start].char_indices().rev() {
        let units = character.len_utf16();
        if used.saturating_add(units) > max_units {
            break;
        }
        used += units;
        start = index;
    }
    (start, used)
}

#[cfg(test)]
#[test]
fn block_utf16_boundaries_match_scalar_reference() {
    let cases = [
        "a".repeat(16385),
        "a".repeat(4095) + &"🦀é漢\n".repeat(2500),
        "🦀".repeat(8193),
        "é".repeat(8193) + "x",
        "é\t漢🦀".repeat(4200) + &"x".repeat(4095),
    ];
    for text in cases {
        let total = text.encode_utf16().count();
        for budget in (0..=32).chain([4093,4094,4095,4096,4097,4098,4099,8191,8192,8193,12288,total.saturating_sub(1),total,total+1,usize::MAX]) {
            let mut prefix = (0,0);
            for (i,c) in text.char_indices() {
                if prefix.1 + c.len_utf16() > budget { break; }
                prefix = (i+c.len_utf8(),prefix.1+c.len_utf16());
            }
            let mut suffix = (text.len(),0);
            for (i,c) in text.char_indices().rev() {
                if suffix.1 + c.len_utf16() > budget { break; }
                suffix = (i,suffix.1+c.len_utf16());
            }
            assert_eq!(utf16_prefix_end(&text,budget),prefix,"prefix budget {budget}");
            assert_eq!(utf16_suffix_start(&text,budget),suffix,"suffix budget {budget}");
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct BoundedTextBuffer<const MAX_BYTES: usize> {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    omitted_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoundedTextOutput {
    pub text: String,
    pub truncated: bool,
    pub omitted_bytes: u64,
}

impl<const MAX_BYTES: usize> BoundedTextBuffer<MAX_BYTES> {
    const HEAD_BYTES: usize = MAX_BYTES / 2;
    const TAIL_BYTES: usize = MAX_BYTES - Self::HEAD_BYTES;

    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn push_bytes(&mut self, chunk: &[u8]) {
        let mut chunk = chunk;
        if self.head.len() < Self::HEAD_BYTES {
            let space = Self::HEAD_BYTES - self.head.len();
            if chunk.len() <= space {
                self.head.extend_from_slice(chunk);
                return;
            }
            self.head.extend_from_slice(&chunk[..space]);
            chunk = &chunk[space..];
        }

        let remaining_tail = Self::TAIL_BYTES.saturating_sub(self.tail.len());
        let excess = chunk.len().saturating_sub(remaining_tail);
        self.omitted_bytes = self.omitted_bytes.saturating_add(excess as u64);
        if excess <= self.tail.len() {
            self.tail.drain(..excess);
            self.tail.extend(chunk);
        } else {
            let skip = excess - self.tail.len();
            self.tail.clear();
            self.tail.extend(&chunk[skip..]);
        }
    }

    #[cfg(test)]
    pub(crate) fn push_str(&mut self, chunk: &str) {
        self.push_bytes(chunk.as_bytes());
    }

    pub(crate) fn take(&mut self, reason: &str) -> BoundedTextOutput {
        let head = std::mem::take(&mut self.head);
        let mut tail = std::mem::take(&mut self.tail);
        let omitted_bytes = std::mem::replace(&mut self.omitted_bytes, 0);
        if omitted_bytes == 0 {
            let mut bytes = head;
            bytes.extend(tail);
            BoundedTextOutput {
                text: String::from_utf8_lossy(&bytes).into_owned(),
                truncated: false,
                omitted_bytes,
            }
        } else {
            let head = String::from_utf8_lossy(&head);
            let tail = String::from_utf8_lossy(tail.make_contiguous());
            BoundedTextOutput {
                text: format!(
                    "{head}\n\n[... {omitted_bytes} bytes elided ({reason}) ...]\n\n{tail}"
                ),
                truncated: true,
                omitted_bytes,
            }
        }
    }

    #[cfg(test)]
    fn retained_bytes(&self) -> usize {
        self.head.len().saturating_add(self.tail.len())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FileBudget {
    pub max_lines: usize,
    pub max_bytes: usize,
}

pub fn file_budget(config: &AppConfig) -> FileBudget {
    FileBudget {
        max_lines: config
            .output
            .max_file_lines
            .unwrap_or(DEFAULT_MAX_FILE_LINES),
        max_bytes: config
            .output
            .max_file_bytes
            .unwrap_or(DEFAULT_MAX_FILE_BYTES),
    }
}

pub fn entry_budget(config: &AppConfig) -> usize {
    config.output.max_entries.unwrap_or(DEFAULT_MAX_ENTRIES)
}

pub fn tree_node_budget(config: &AppConfig) -> usize {
    config
        .output
        .max_tree_nodes
        .unwrap_or(DEFAULT_MAX_TREE_NODES)
}

#[derive(Debug, Clone)]
pub struct FileWindow {
    /// The lines actually returned.
    pub lines: Vec<String>,
    /// 0-based index of the first returned line.
    pub start: usize,
    /// Total lines in the file, before any windowing.
    pub total: usize,
    /// Human-readable note about what was cut, or `None` when nothing was.
    pub notice: Option<String>,
}

/// Take the first `max_bytes` bytes of `s`, decoding lossily so a multibyte
/// character straddling the cut becomes U+FFFD — matching Node's
/// `Buffer.subarray(0, n).toString("utf8")`.
fn byte_prefix(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    String::from_utf8_lossy(&s.as_bytes()[..max_bytes]).into_owned()
}

/// Slice a file to a window that fits both budgets.
///
/// The byte cap is not redundant with the line cap: a minified bundle is often
/// one line several megabytes long, which a line cap alone would return in full.
pub fn window_file_lines(
    lines: &[&str],
    offset: usize,
    requested_limit: Option<usize>,
    budget: FileBudget,
) -> FileWindow {
    let total = lines.len();
    let start = offset.min(total);
    let limit = requested_limit
        .unwrap_or(budget.max_lines)
        .min(budget.max_lines);

    let mut kept: Vec<String> = Vec::new();
    let mut bytes = 0usize;
    let mut cut_on_bytes = false;

    let slice_end = start.saturating_add(limit).min(total);
    for line in &lines[start..slice_end] {
        let size = line.len() + 1;
        if bytes + size > budget.max_bytes {
            if kept.is_empty() {
                // A single line larger than the whole budget: return a prefix so
                // the caller sees something rather than an empty window.
                kept.push(byte_prefix(line, budget.max_bytes));
            }
            cut_on_bytes = true;
            break;
        }
        kept.push((*line).to_string());
        bytes += size;
    }

    let end = start + kept.len();
    if start == 0 && end == total && !cut_on_bytes {
        return FileWindow {
            lines: kept,
            start,
            total,
            notice: None,
        };
    }

    let reason = if cut_on_bytes {
        ", cut at the byte budget"
    } else {
        ""
    };
    let more = if end < total {
        format!(" — call again with offset={end} for the rest")
    } else {
        String::new()
    };
    let notice = format!(
        "(showing lines {}-{} of {}{}{})",
        start + 1,
        end,
        total,
        reason,
        more
    );
    FileWindow {
        lines: kept,
        start,
        total,
        notice: Some(notice),
    }
}

/// Cut a list to `max`, reporting how many entries were dropped.
pub fn limit_list<T>(mut items: Vec<T>, max: usize) -> (Vec<T>, usize) {
    if max == 0 || items.len() <= max {
        return (items, 0);
    }
    let dropped = items.len() - max;
    items.truncate(max);
    (items, dropped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounting_matches_serialization_across_vector_boundaries() {
        let alphabet: Vec<char> = (0..=127).map(|c| char::from_u32(c).unwrap())
            .chain(['é', '中', '🦀', '\u{10ffff}']).collect();
        for n in [0, 1, 15, 16, 17, 31, 32, 33, 511, 512, 513, 1023, 1024, 1025, 65536] {
            for start in [0, 1, 7, 19, 127] {
                let text: String = (0..n).map(|i| alphabet[(start + i * 31) % alphabet.len()]).collect();
                assert_eq!(utf16_units(&text), text.encode_utf16().count());
                assert_eq!(text_mirror_tokens(&text), (serde_json::to_vec(&serde_json::json!({"content":text})).unwrap().len() as u64).div_ceil(4));
            }
        }
        for c in alphabet {
            let text = c.to_string().repeat(1025);
            assert_eq!(utf16_units(&text), text.encode_utf16().count());
            assert_eq!(text_mirror_tokens(&text), (serde_json::to_vec(&serde_json::json!({"content":text})).unwrap().len() as u64).div_ceil(4));
        }
    }

    #[test]
    fn structured_accounting_matches_compact_json_at_every_boundary() {
        use serde_json::json;
        let mut values = vec![
            json!(null), json!(true), json!(false), json!([]), json!({}),
            json!([i64::MIN, u64::MAX, -0.0, 1.0, 1e100, 1e-100]),
            json!({"\u{0000}quoted\"key\\": ["\r\n", "é 🦀", {"nested": "中"}]}),
            json!({"hits": (0..80).map(|i| json!({"n":i,"text":"\u{0001}é\t\"🦀".repeat(i)})).collect::<Vec<_>>()})
        ];
        let mut nested = json!("é");
        for _ in 0..100 { nested = json!([nested]); }
        values.push(nested);
        for value in values {
            let expected = serde_json::to_vec(&value).unwrap().len() as u64;
            assert_eq!(json_value_bytes(&value, 0), expected);
            assert_eq!(serialized_token_count(&value), expected.div_ceil(4));
        }
    }

    fn budget(max_lines: usize, max_bytes: usize) -> FileBudget {
        FileBudget {
            max_lines,
            max_bytes,
        }
    }

    #[test]
    fn whole_small_file_has_no_notice() {
        let lines = vec!["a", "b", "c"];
        let w = window_file_lines(&lines, 0, None, budget(1000, 1000));
        assert_eq!(w.lines, vec!["a", "b", "c"]);
        assert!(w.notice.is_none());
    }

    #[test]
    fn line_cap_windows_and_notices() {
        let lines = vec!["a", "b", "c", "d"];
        let w = window_file_lines(&lines, 0, None, budget(2, 1000));
        assert_eq!(w.lines, vec!["a", "b"]);
        let n = w.notice.unwrap();
        assert!(n.contains("offset=2"), "{n}");
    }

    #[test]
    fn offset_windows() {
        let lines = vec!["a", "b", "c", "d"];
        let w = window_file_lines(&lines, 2, None, budget(1000, 1000));
        assert_eq!(w.lines, vec!["c", "d"]);
    }

    #[test]
    fn byte_cap_on_single_huge_line() {
        let huge = "x".repeat(100);
        let lines = vec![huge.as_str()];
        let w = window_file_lines(&lines, 0, None, budget(1000, 10));
        assert_eq!(w.lines[0].len(), 10);
        assert!(w.notice.unwrap().contains("byte budget"));
    }

    #[test]
    fn limit_list_reports_dropped() {
        let (items, dropped) = limit_list(vec![1, 2, 3, 4, 5], 3);
        assert_eq!(items, vec![1, 2, 3]);
        assert_eq!(dropped, 2);
    }

    #[test]
    fn ascii_edges_and_unicode_boundaries_match_utf16_reference() {
        let samples = [
            String::new(),
            "plain ASCII\t\r\n\0".repeat(17),
            "a".repeat(63) + "🦀é中" + &"z".repeat(65),
            "🦀é中\0abc".repeat(32),
            "é".repeat(32) + &"x".repeat(64),
            "x".repeat(64) + &"🦀".repeat(32),
        ];
        for text in samples {
            for limit in 0..=text.len()+2 {
                let mut head=String::new();
                let mut tail=Vec::new();
                let mut units=0;
                for c in text.chars() {
                    if units+c.len_utf16()>limit {break;}
                    units+=c.len_utf16();
                    head.push(c);
                }
                assert_eq!(utf16_prefix_end(&text,limit),(head.len(),units));
                units=0;
                for c in text.chars().rev() {
                    if units+c.len_utf16()>limit {break;}
                    units+=c.len_utf16();
                    tail.push(c);
                }
                let tail:String=tail.into_iter().rev().collect();
                assert_eq!(utf16_suffix_start(&text,limit),(text.len()-tail.len(),units));
            }
        }
    }

    #[test]
    fn text_truncation_includes_marker_inside_budget() {
        let truncated = truncate_text(&"a".repeat(1_000), 20);
        assert!(truncated.truncated);
        assert_eq!(truncated.original_token_count, 250);
        assert!(truncated.text.starts_with('a'));
        assert!(truncated.text.ends_with('a'));
        assert!(truncated.text.contains("output truncated"));
        assert!(approx_token_count(&truncated.text) <= 20);
    }

    #[test]
    fn text_truncation_keeps_utf8_boundaries() {
        let truncated = truncate_text(&"é😀".repeat(100), 12);
        assert!(truncated.truncated);
        assert!(approx_token_count(&truncated.text) <= 12);
        assert!(std::str::from_utf8(truncated.text.as_bytes()).is_ok());
    }

    #[test]
    fn result_budget_bounds_text_content() {
        let mut result = ToolResult::text("prefix".to_string() + &"x".repeat(1_000));
        let outcome = enforce_tool_result_budget(&mut result, 25);
        assert!(outcome.text_truncated);
        assert!(!outcome.structured_content_truncated);
        assert_eq!(result.audit.truncated, Some(true));
        assert!(approx_token_count(&result.joined_text()) <= 25);
    }

    #[test]
    fn fitting_text_mirror_reuses_original_allocation() {
        let mut result = ToolResult::text("source line\n".repeat(2_000));
        let ToolContent::Text(original) = &result.content[0] else {
            panic!("expected text");
        };
        let ptr = original.as_ptr();
        let expected = original.clone();
        assert!(!fill_text_mirror_with_budget(&mut result, 65_536));
        let ToolContent::Text(actual) = &result.content[0] else {
            panic!("expected text");
        };
        assert_eq!(actual.as_ptr(), ptr);
        assert_eq!(actual, &expected);
        assert_eq!(result.structured_content.unwrap()["content"], expected);
        assert!(!result.is_error);
    }

    #[test]
    fn fast_counts_match_reference_encoding() {
        let controls: String = (0..=127).map(|c| char::from_u32(c).unwrap()).collect();
        let mixed = "ASCII é漢😀\n\t\\\"".repeat(1024);
        for text in ["", "abcd", "abcde", controls.as_str(), mixed.as_str(), "𐀀\u{10ffff}"] {
            assert_eq!(utf16_units(text), text.encode_utf16().count());
            let reference = serde_json::to_vec(&serde_json::json!({"content":text})).unwrap();
            assert_eq!(text_mirror_tokens(text), (reference.len() as u64).div_ceil(4));
        }
    }

    #[test]
    fn escaped_text_mirror_retries_within_serialized_budget() {
        let mut result = ToolResult::text("\t\"\\\n".repeat(2_000));
        assert!(fill_text_mirror_with_budget(&mut result, 256));
        assert!(!result.is_error);
        assert_eq!(result.audit.truncated, Some(true));
        let structured = result.structured_content.as_ref().unwrap();
        assert!(serialized_token_count(structured) <= 256);
        assert_eq!(structured["content"], result.joined_text());
    }

    #[test]
    fn mirror_retry_preserves_nontext_storage_and_block_order() {
        let mut result=ToolResult::image("A".repeat(1024*1024),"image/png");
        result.content.push(ToolContent::Text("\u{0001}\n🦀".repeat(1000)));
        result.content.push(ToolContent::Image{data:"B".repeat(1024),mime_type:"image/jpeg".into()});
        result.content.push(ToolContent::Text("é\\\"\n".repeat(1000)));
        let pointers:Vec<_>=result.content.iter().filter_map(|item|match item{ToolContent::Image{data,..}=>Some(data.as_ptr()),_=>None}).collect();
        let reference=result.content.clone();
        // Reproduce the old retry algorithm independently of the new borrowed path.
        let ceiling=256;let mut budget=ceiling;let mut expected=None;
        for _ in 0..16 {
            let mut blocks = reference.clone();
            let size = TextSize::from_content(&blocks);
            truncate_text_content_blocks(&mut blocks, size, budget);
            let text=blocks.iter().filter_map(|item|match item{ToolContent::Text(t)=>Some(t.as_str()),_=>None}).collect::<Vec<_>>().join("\n");
            let tokens=(serde_json::to_vec(&serde_json::json!({"content":text})).unwrap().len() as u64).div_ceil(4);
            if tokens<=ceiling{expected=Some(text);break;}
            if budget==0{break;}
            budget=(budget*ceiling/tokens).min(budget-1);
        }
        assert!(fill_text_mirror_with_budget(&mut result,ceiling));assert!(!result.is_error);
        assert_eq!(result.joined_text(),expected.unwrap());assert_eq!(result.structured_content.as_ref().unwrap()["content"],result.joined_text());
        assert_eq!(result.content.len(),3);
        assert!(matches!(&result.content[0],ToolContent::Image{data,..} if data.as_ptr()==pointers[0]));
        assert!(matches!(&result.content[1],ToolContent::Text(_)));
        assert!(matches!(&result.content[2],ToolContent::Image{data,..} if data.as_ptr()==pointers[1]));
    }

    #[test]
    fn structured_overflow_accounts_for_notice_without_changing_original_audit() {
        let mut result = ToolResult::image("opaque", "image/png");
        result.content.push(ToolContent::Text("a🦀".into()));
        result.content.push(ToolContent::Text("é".repeat(19)));
        let payload = serde_json::json!({"payload": "x".repeat(1000)});
        let payload_tokens = (serde_json::to_vec(&payload).unwrap().len() as u64).div_ceil(4);
        result.structured_content = Some(payload);

        let outcome = enforce_tool_result_budget(&mut result, 2);

        assert!(outcome.text_truncated && outcome.structured_content_truncated);
        assert!(result.is_error && result.structured_content.is_none());
        // The audit accounts for the two original texts and one separator.
        assert_eq!(result.audit.original_output_tokens, Some(payload_tokens + 7));
        assert_eq!(result.joined_text(), "O\n...\néé");
        assert!(matches!(&result.content[1], ToolContent::Image { data, .. } if data == "opaque"));
    }

    #[test]
    fn mirror_retry_tiny_budgets_and_rounded_blocks(){
        for ceiling in 1..=32 {
            let mut result=ToolResult::text("é");
            for s in ["","a","🦀","\u{0001}\n\\\"","b"] {result.content.push(ToolContent::Text(s.into()));}
            fill_text_mirror_with_budget(&mut result,ceiling);
            if let Some(value)=result.structured_content.as_ref(){
                assert_eq!(value["content"],result.joined_text());
                assert!(serialized_token_count(value)<=ceiling);
            }else{assert!(result.is_error);}
        }
    }

    #[test]
    fn oversized_structured_content_becomes_bounded_error() {
        let mut result = ToolResult::text("useful textual fallback")
            .with_structured(serde_json::json!({ "payload": "x".repeat(10_000) }));
        let outcome = enforce_tool_result_budget(&mut result, 50);
        assert!(outcome.structured_content_truncated);
        assert!(result.is_error);
        assert!(result.structured_content.is_none());
        assert!(
            result
                .joined_text()
                .contains("Retry with narrower arguments")
        );
        assert!(approx_token_count(&result.joined_text()) <= 50);
    }

    #[test]
    fn component_only_metadata_is_not_part_of_the_model_output_budget() {
        let mut meta = rmcp::model::MetaObject::new();
        meta.0
            .insert("widget".to_string(), Value::String("x".repeat(10_000)));
        let mut result = ToolResult {
            content: vec![ToolContent::Text("ok".to_string())],
            is_error: false,
            structured_content: None,
            meta: Some(meta),
            audit: Default::default(),
        };

        let outcome = enforce_tool_result_budget(&mut result, 5);
        assert_eq!(outcome, ToolResultBudgetOutcome::default());
        assert_eq!(result.joined_text(), "ok");
        assert_eq!(
            result
                .meta
                .as_ref()
                .and_then(|meta| meta.0.get("widget"))
                .and_then(Value::as_str)
                .map(str::len),
            Some(10_000)
        );
    }

    #[test]
    fn bounded_text_buffer_keeps_head_and_tail() {
        let mut buffer = BoundedTextBuffer::<16>::new();
        buffer.push_str("abcdefghijklmnopqrstuvwx");
        assert_eq!(buffer.retained_bytes(), 16);
        let output = buffer.take("test limit");
        assert!(output.truncated);
        assert_eq!(output.omitted_bytes, 8);
        assert!(output.text.starts_with("abcdefgh"));
        assert!(output.text.ends_with("qrstuvwx"));
    }

    #[test]
    fn bounded_text_buffer_decodes_utf8_after_chunk_reassembly() {
        let mut buffer = BoundedTextBuffer::<32>::new();
        let bytes = "a😀b".as_bytes();
        buffer.push_bytes(&bytes[..3]);
        buffer.push_bytes(&bytes[3..]);
        let output = buffer.take("test limit");
        assert_eq!(output.text, "a😀b");
        assert!(!output.truncated);
    }
}

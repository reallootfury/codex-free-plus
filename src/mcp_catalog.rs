//! Progressive disclosure for transitively discovered MCP tools.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use rmcp::RoleClient;
use rmcp::model::{
    CallToolRequestParams, Implementation, ServerPeerInfo, Tool as McpTool, ToolAnnotations,
};
use rmcp::service::{Peer, RunningService};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::bridge::{discover_deferred_catalog, forward_tool_call};
use crate::exec_sessions::SessionState;
use crate::tool::{Tool, ToolCallIdentity, ToolRequestContext};
use crate::types::{AppConfig, McpServerProvenance, ToolResult};

pub(crate) const MCP_LIST_SOURCES: &str = "mcp_list_sources";
pub(crate) const MCP_SEARCH_TOOLS: &str = "mcp_search_tools";
pub(crate) const MCP_GET_TOOL: &str = "mcp_get_tool";
pub(crate) const MCP_CALL_TOOL: &str = "mcp_call_tool";

const DEFAULT_SOURCE_LIMIT: usize = 50;
const MAX_SOURCE_LIMIT: usize = 100;
const DEFAULT_SEARCH_LIMIT: usize = 10;
const MAX_SEARCH_LIMIT: usize = 50;
const MAX_DESCRIPTION_CHARS: usize = 500;
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;

type TermFrequencies<'a> = HashMap<Cow<'a, str>, f64>;

pub(crate) struct CatalogSourceInput {
    pub raw_name: String,
    pub provenance: McpServerProvenance,
    pub transport: String,
    pub peer_info: Option<Arc<ServerPeerInfo>>,
    pub tools: Vec<McpTool>,
    pub peer: Peer<RoleClient>,
    pub tool_timeout: Option<Duration>,
}

struct CatalogTool {
    id: String,
    raw: McpTool,
}

struct CatalogSource {
    id: String,
    raw_name: String,
    provenance: McpServerProvenance,
    transport: String,
    implementation: Option<Implementation>,
    instructions: Option<String>,
    tools: Vec<CatalogTool>,
    tool_by_id: HashMap<String, usize>,
    peer: Peer<RoleClient>,
    tool_timeout: Option<Duration>,
}

struct SearchDocument {
    source_index: usize,
    tool_index: usize,
    normalized_name: String,
    normalized_title: String,
}

struct Posting {
    document: usize,
    score: f64,
}

struct SearchIndex {
    documents: Vec<SearchDocument>,
    term_postings: HashMap<String, Vec<Posting>>,
    name_trigrams: HashMap<[u8; 3], Vec<usize>>,
    source_ranges: Vec<Range<usize>>,
    source_tokens: Vec<Box<[String]>>,
}

enum SearchScores {
    Sparse(HashMap<usize, f64>),
    Dense { start: usize, values: Vec<f64> },
}

impl SearchScores {
    fn add(&mut self, document: usize, score: f64) {
        match self {
            Self::Sparse(scores) => *scores.entry(document).or_default() += score,
            Self::Dense { start, values } => values[document - *start] += score,
        }
    }
}

#[derive(PartialEq)]
struct SearchHit {
    document: usize,
    score: f64,
}

impl Eq for SearchHit {}

impl Ord for SearchHit {
    fn cmp(&self, other: &Self) -> Ordering {
        // The maximum heap element is the least desirable retained hit.
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.document.cmp(&other.document))
    }
}

impl PartialOrd for SearchHit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct Catalog {
    sources: Vec<CatalogSource>,
    source_by_id: HashMap<String, usize>,
    index: SearchIndex,
}

enum CatalogAccess {
    Ready(Catalog),
    Deferred(Box<DeferredCatalog>),
}

struct DiscoveredCatalog {
    catalog: Catalog,
    // A peer handle does not keep its transport or child process alive.
    _services: Vec<RunningService<RoleClient, ()>>,
}

struct DiscoveryTask {
    abort: tokio::task::AbortHandle,
    completed: Shared<BoxFuture<'static, Result<(), String>>>,
}

impl Drop for DiscoveryTask {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

struct DeferredCatalog {
    config: Arc<AppConfig>,
    ready: Arc<OnceLock<DiscoveredCatalog>>,
    task: OnceLock<DiscoveryTask>,
}

impl CatalogAccess {
    fn ready(&self) -> Option<&Catalog> {
        match self {
            Self::Ready(catalog) => Some(catalog),
            Self::Deferred(state) => state.ready.get().map(|value| &value.catalog),
        }
    }

    async fn discover(&self, cancellation: Option<&CancellationToken>) -> Result<&Catalog, String> {
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            return Err("cancelled by downstream client".into());
        }
        if let Some(catalog) = self.ready() {
            return Ok(catalog);
        }
        let Self::Deferred(state) = self else { unreachable!() };
        let task = state.task.get_or_init(|| {
            let config = Arc::clone(&state.config);
            let ready = Arc::clone(&state.ready);
            // Own the initialization independently of any one MCP request.
            // A canceled waiter does not trigger another wave of connections.
            let discovery = tokio::spawn(async move {
                let (inputs, services) = discover_deferred_catalog(&config).await;
                let catalog = tokio::task::spawn_blocking(move || Catalog::new(inputs))
                    .await
                    .map_err(|error| format!("MCP catalogue indexing failed: {error}"))?;
                let _ = ready.set(DiscoveredCatalog {
                    catalog,
                    _services: services,
                });
                Ok(())
            });
            DiscoveryTask {
                abort: discovery.abort_handle(),
                completed: discovery
                    .map(|result| result.map_err(|error| format!("MCP catalogue initialization failed: {error}"))?)
                    .boxed()
                    .shared(),
            }
        });
        let completed = task.completed.clone();
        if let Some(cancellation) = cancellation {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err("cancelled by downstream client".into()),
                result = completed => result?,
            }
        } else {
            completed.await?;
        }
        self.ready().ok_or_else(|| "MCP catalogue initialization did not return an inventory".into())
    }
}

impl Catalog {
    fn new(mut inputs: Vec<CatalogSourceInput>) -> Self {
        inputs.sort_by(|left, right| left.raw_name.cmp(&right.raw_name));
        let mut used_sources = HashSet::new();
        let mut sources = Vec::with_capacity(inputs.len());

        for input in inputs {
            let source_id = unique_identifier(
                model_identifier(&input.raw_name, "source"),
                &mut used_sources,
            );
            let mut used_tools = HashSet::new();
            let mut raw_tools = input.tools;
            raw_tools.sort_by(|left, right| {
                left.name
                    .cmp(&right.name)
                    .then_with(|| left.title.cmp(&right.title))
                    .then_with(|| left.description.cmp(&right.description))
            });
            let mut tools = Vec::with_capacity(raw_tools.len());
            let mut tool_by_id = HashMap::new();

            for raw in raw_tools {
                let id =
                    unique_identifier(model_identifier(raw.name.as_ref(), "tool"), &mut used_tools);
                tool_by_id.insert(id.clone(), tools.len());
                tools.push(CatalogTool { id, raw });
            }

            let (implementation, instructions) = input
                .peer_info
                .as_deref()
                .map(|info| (info.server_info.clone(), info.instructions.clone()))
                .unwrap_or((None, None));
            sources.push(CatalogSource {
                id: source_id,
                raw_name: input.raw_name,
                provenance: input.provenance,
                transport: input.transport,
                implementation,
                instructions,
                tools,
                tool_by_id,
                peer: input.peer,
                tool_timeout: input.tool_timeout,
            });
        }

        let source_by_id = sources
            .iter()
            .enumerate()
            .map(|(index, source)| (source.id.clone(), index))
            .collect();
        let index = SearchIndex::build(&sources);
        Self {
            sources,
            source_by_id,
            index,
        }
    }

    fn source(&self, id: &str) -> Result<&CatalogSource, String> {
        self.source_by_id
            .get(id)
            .and_then(|index| self.sources.get(*index))
            .ok_or_else(|| {
                format!("Unknown MCP source id '{id}'. Call `{MCP_LIST_SOURCES}` first.")
            })
    }

    fn tool<'a>(&'a self, source: &'a CatalogSource, id: &str) -> Result<&'a CatalogTool, String> {
        source
            .tool_by_id
            .get(id)
            .and_then(|index| source.tools.get(*index))
            .ok_or_else(|| {
                format!(
                    "Unknown tool id '{id}' for MCP source '{}'. Search with `{MCP_SEARCH_TOOLS}` first.",
                    source.id
                )
            })
    }

    fn manifest_description(&self) -> String {
        let mut entries = self
            .sources
            .iter()
            .take(20)
            .map(|source| {
                if source.id == source.raw_name {
                    format!("`{}` ({} tools)", source.id, source.tools.len())
                } else {
                    format!(
                        "`{}` / `{}` ({} tools)",
                        source.id,
                        source.raw_name,
                        source.tools.len()
                    )
                }
            })
            .collect::<Vec<_>>();
        if self.sources.len() > entries.len() {
            entries.push(format!("{} more", self.sources.len() - entries.len()));
        }
        if entries.is_empty() {
            "No catalog-mode sources are connected.".to_string()
        } else {
            format!("Connected private sources: {}.", entries.join(", "))
        }
    }

    fn source_summary(source: &CatalogSource) -> Value {
        let mut value = Map::new();
        value.insert("id".into(), Value::String(source.id.clone()));
        value.insert("name".into(), Value::String(source.raw_name.clone()));
        value.insert(
            "provenance".into(),
            Value::String(source.provenance.as_str().to_string()),
        );
        value.insert("transport".into(), Value::String(source.transport.clone()));
        value.insert("exposure".into(), Value::String("catalog".into()));
        value.insert("toolCount".into(), json!(source.tools.len()));
        if let Some(implementation) = &source.implementation
            && let Ok(serialized) = serde_json::to_value(implementation)
        {
            value.insert("implementation".into(), serialized);
        }
        if let Some(instructions) = &source.instructions {
            value.insert("instructions".into(), Value::String(instructions.clone()));
        }
        Value::Object(value)
    }

    fn tool_summary(source: &CatalogSource, tool: &CatalogTool, score: f64) -> Value {
        let description = tool
            .raw
            .description
            .as_deref()
            .map(|description| truncate_chars(description, MAX_DESCRIPTION_CHARS));
        json!({
            "sourceId": source.id,
            "sourceName": source.raw_name,
            "toolId": tool.id,
            "toolName": tool.raw.name,
            "title": tool.raw.title,
            "description": description,
            "score": rounded_score(score),
        })
    }

    fn tool_metadata(source: &CatalogSource, tool: &CatalogTool) -> Value {
        let mut serialized = match serde_json::to_value(&tool.raw) {
            Ok(Value::Object(fields)) => fields,
            _ => Map::new(),
        };
        serialized.insert("id".into(), Value::String(tool.id.clone()));
        json!({
            "source": Self::source_summary(source),
            "tool": serialized,
        })
    }

    fn list_sources(&self, query: Option<&str>, limit: usize) -> Value {
        let query_terms = query.map(tokenize).unwrap_or_default();
        let mut sources = Vec::with_capacity(limit.min(self.sources.len()));
        let mut total = 0;
        for (source, tokens) in self.sources.iter().zip(&self.index.source_tokens) {
            if !query_terms.iter().all(|term| tokens.binary_search(term).is_ok()) {
                continue;
            }
            total += 1;
            if sources.len() < limit {
                sources.push(Self::source_summary(source));
            }
        }
        json!({
            "sources": sources,
            "total": total,
        })
    }

    fn search(&self, query: &str, source_id: Option<&str>, limit: usize) -> Result<Value, String> {
        let query_terms = tokenize(query);
        if query_terms.is_empty() {
            return Err("`query` must contain at least one letter or number".to_string());
        }
        let source_filter = source_id
            .map(|id| {
                self.source_by_id.get(id).copied().ok_or_else(|| {
                    format!("Unknown MCP source id '{id}'. Call `{MCP_LIST_SOURCES}` first.")
                })
            })
            .transpose()?;

        let (scored, total) = self.index.search(&query_terms, source_filter, limit);
        let matches = scored
            .into_iter()
            .map(|hit| {
                let document = &self.index.documents[hit.document];
                let source = &self.sources[document.source_index];
                let tool = &source.tools[document.tool_index];
                Self::tool_summary(source, tool, hit.score)
            })
            .collect::<Vec<_>>();
        Ok(json!({
            "query": query,
            "source": source_id,
            "matches": matches,
            "total": total,
        }))
    }
}

impl SearchIndex {
    fn build(sources: &[CatalogSource]) -> Self {
        let mut documents =
            Vec::with_capacity(sources.iter().map(|source| source.tools.len()).sum());
        let mut term_postings: HashMap<String, Vec<Posting>> = HashMap::new();
        let mut name_trigrams: HashMap<[u8; 3], Vec<usize>> = HashMap::new();
        let mut source_ranges = Vec::with_capacity(sources.len());
        let mut source_tokens = Vec::with_capacity(sources.len());
        let mut lengths = Vec::with_capacity(documents.capacity());

        for (source_index, source) in sources.iter().enumerate() {
            let start = documents.len();
            // Source metadata applies to every tool. Decode its words once
            // and share their storage while building this source's postings.
            let shared_terms = source_terms(source);
            if !source.tools.is_empty() {
                for term in shared_terms.keys() {
                    term_postings.entry(term.to_string())
                        .or_insert_with(|| Vec::with_capacity(source.tools.len()));
                }
            }
            for (tool_index, tool) in source.tools.iter().enumerate() {
                let (document, frequencies) =
                    SearchDocument::new(source_index, tool_index, &shared_terms, tool);
                let index = documents.len();
                lengths.push(frequencies.values().sum::<f64>().max(1.0));
                for (term, frequency) in frequencies {
                    let postings = match term {
                        Cow::Borrowed(term) => term_postings.get_mut(term).expect("source term initialized"),
                        Cow::Owned(term) => term_postings.entry(term).or_default(),
                    };
                    postings.push(Posting { document: index, score: frequency });
                }
                for key in trigrams(&document.normalized_name) {
                    let postings = name_trigrams.entry(key).or_default();
                    if postings.last() != Some(&index) {
                        postings.push(index);
                    }
                }
                documents.push(document);
            }
            source_ranges.push(start..documents.len());
            // Tool ranking and source filtering use the same source text.
            // Retain its unique tokens for later exact source queries.
            let mut tokens: Vec<_> = shared_terms.into_keys().map(Cow::into_owned).collect();
            tokens.sort_unstable();
            source_tokens.push(tokens.into_boxed_slice());
        }

        let document_count = documents.len() as f64;
        if document_count > 0.0 {
            let average_length = lengths.iter().sum::<f64>() / document_count;
            for length in &mut lengths {
                *length = BM25_K1 * (1.0 - BM25_B + BM25_B * *length / average_length);
            }
            // The catalogue is immutable, so the corpus-dependent part of
            // BM25 can be computed once. A query adds its own term weights.
            for postings in term_postings.values_mut() {
                let frequency = postings.len() as f64;
                let idf = (1.0 + (document_count - frequency + 0.5) / (frequency + 0.5)).ln();
                for posting in postings {
                    let frequency = posting.score;
                    posting.score = idf * (frequency * (BM25_K1 + 1.0))
                        / (frequency + lengths[posting.document]);
                }
            }
        }
        Self {
            documents,
            term_postings,
            name_trigrams,
            source_ranges,
            source_tokens,
        }
    }

    fn search(
        &self,
        query_terms: &[String],
        source_filter: Option<usize>,
        limit: usize,
    ) -> (Vec<SearchHit>, usize) {
        let mut query_frequency = BTreeMap::new();
        for term in query_terms {
            *query_frequency.entry(term.as_str()).or_insert(0_u32) += 1;
        }
        let normalized_query = query_terms.join(" ");
        let range =
            source_filter.map_or(0..self.documents.len(), |i| self.source_ranges[i].clone());
        let matching_terms = query_frequency
            .into_iter()
            .filter_map(|(term, occurrences)| {
                let postings = self.term_postings.get(term)?;
                let matches = postings_in_range(postings, &range, |p| p.document);
                Some((matches, 1.0 + (occurrences as f64).ln()))
            })
            .collect::<Vec<_>>();
        // For broad queries, a contiguous score buffer uses less memory and
        // work than a hash entry for each hit. Sparse queries keep allocation
        // proportional to their matches, regardless of catalogue size.
        let dense = !range.is_empty()
            && matching_terms.iter().any(|(postings, _)| postings.len() >= range.len().div_ceil(4));
        let mut scores = if dense {
            SearchScores::Dense { start: range.start, values: vec![0.0; range.len()] }
        } else {
            SearchScores::Sparse(HashMap::new())
        };
        for (postings, query_weight) in matching_terms {
            for posting in postings {
                scores.add(posting.document, posting.score * query_weight);
            }
        }

        // A partial name can match even if none of its query terms is a
        // whole token in the document. The rarest byte trigram selects
        // candidates while the original substring test decides the bonus.
        if normalized_query.len() < 3 {
            for index in range {
                self.add_name_bonus(&mut scores, index, &normalized_query);
            }
        } else {
            let rarest = trigrams(&normalized_query)
                .map(|key| self.name_trigrams.get(&key).map_or(&[][..], Vec::as_slice))
                .min_by_key(|postings| postings.len())
                .unwrap_or_default();
            for &index in postings_in_range(rarest, &range, |index| *index) {
                self.add_name_bonus(&mut scores, index, &normalized_query);
            }
        }

        let mut total = 0;
        let mut best = BinaryHeap::with_capacity(limit.min(self.documents.len()));
        let mut retain = |document: usize, mut score: f64| {
            total += 1;
            if self.documents[document].normalized_title == normalized_query {
                score += 6.0;
            }
            let hit = SearchHit { document, score };
            if best.len() < limit {
                best.push(hit);
            } else if let Some(mut worst) = best.peek_mut()
                && hit < *worst
            {
                *worst = hit;
            }
        };
        match scores {
            SearchScores::Sparse(scores) => {
                for (document, score) in scores {
                    retain(document, score);
                }
            }
            SearchScores::Dense { start, values } => {
                for (offset, score) in values.into_iter().enumerate().filter(|(_, score)| *score > 0.0) {
                    retain(start + offset, score);
                }
            }
        }
        (best.into_sorted_vec(), total)
    }

    fn add_name_bonus(&self, scores: &mut SearchScores, index: usize, query: &str) {
        let name = &self.documents[index].normalized_name;
        if name == query {
            scores.add(index, 12.0);
        } else if name.contains(query) {
            scores.add(index, 4.0);
        }
    }
}

fn trigrams(text: &str) -> impl Iterator<Item = [u8; 3]> + '_ {
    text.as_bytes()
        .windows(3)
        .map(|window| [window[0], window[1], window[2]])
}

fn postings_in_range<'a, T>(
    postings: &'a [T],
    range: &Range<usize>,
    index: impl Fn(&T) -> usize,
) -> &'a [T] {
    let start = postings.partition_point(|posting| index(posting) < range.start);
    let matching = &postings[start..];
    let end = matching.partition_point(|posting| index(posting) < range.end);
    &matching[..end]
}

fn source_terms(source: &CatalogSource) -> TermFrequencies<'static> {
    let mut frequencies = TermFrequencies::new();
    add_text(&mut frequencies, &source.id, 1.5);
    add_text(&mut frequencies, &source.raw_name, 1.5);
    add_text(&mut frequencies, source.provenance.as_str(), 0.5);
    add_text(&mut frequencies, &source.transport, 0.5);
    if let Some(implementation) = &source.implementation {
        add_text(&mut frequencies, &implementation.name, 0.75);
        add_optional_text(&mut frequencies, implementation.title.as_deref(), 0.75);
        add_optional_text(&mut frequencies, implementation.description.as_deref(), 0.5);
    }
    add_optional_text(&mut frequencies, source.instructions.as_deref(), 0.4);
    frequencies
}

impl SearchDocument {
    fn new<'a>(
        source_index: usize,
        tool_index: usize,
        shared_terms: &'a TermFrequencies<'_>,
        tool: &CatalogTool,
    ) -> (Self, TermFrequencies<'a>) {
        let mut term_frequency = shared_terms.iter()
            .map(|(term, &frequency)| (Cow::Borrowed(term.as_ref()), frequency))
            .collect();
        add_text(&mut term_frequency, &tool.id, 5.0);
        add_text(&mut term_frequency, tool.raw.name.as_ref(), 5.0);
        add_optional_text(&mut term_frequency, tool.raw.title.as_deref(), 4.0);
        add_optional_text(&mut term_frequency, tool.raw.description.as_deref(), 2.0);
        collect_schema_object_terms(&tool.raw.input_schema, &mut term_frequency);
        if let Some(output_schema) = &tool.raw.output_schema {
            collect_schema_object_terms(output_schema, &mut term_frequency);
        }
        let document = Self {
            source_index,
            tool_index,
            normalized_name: tokenize(tool.raw.name.as_ref()).join(" "),
            normalized_title: tool
                .raw
                .title
                .as_deref()
                .map(tokenize)
                .unwrap_or_default()
                .join(" "),
        };
        (document, term_frequency)
    }
}

fn add_text(terms: &mut TermFrequencies<'_>, text: &str, weight: f64) {
    for token in tokenize(text) {
        *terms.entry(Cow::Owned(token)).or_insert(0.0) += weight;
    }
}

fn add_optional_text(terms: &mut TermFrequencies<'_>, text: Option<&str>, weight: f64) {
    if let Some(text) = text {
        add_text(terms, text, weight);
    }
}

fn collect_schema_object_terms(object: &Map<String, Value>, terms: &mut TermFrequencies<'_>) {
    for (key, value) in object {
        match key.as_str() {
            "properties" | "$defs" | "definitions" => {
                if let Value::Object(properties) = value {
                    for (name, property) in properties {
                        add_text(terms, name, 2.0);
                        collect_schema_terms(property, terms);
                    }
                }
            }
            "title" => add_optional_text(terms, value.as_str(), 1.5),
            "description" => add_optional_text(terms, value.as_str(), 1.0),
            "required" => {
                if let Value::Array(required) = value {
                    for name in required.iter().filter_map(Value::as_str) {
                        add_text(terms, name, 1.25);
                    }
                }
            }
            "enum" => {
                if let Value::Array(values) = value {
                    for item in values.iter().filter_map(Value::as_str) {
                        add_text(terms, item, 0.4);
                    }
                }
            }
            _ => collect_schema_terms(value, terms),
        }
    }
}

fn collect_schema_terms(value: &Value, terms: &mut TermFrequencies<'_>) {
    match value {
        Value::Object(object) => collect_schema_object_terms(object, terms),
        Value::Array(values) => {
            for value in values {
                collect_schema_terms(value, terms);
            }
        }
        _ => {}
    }
}

fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut characters = text.chars().peekable();
    let mut previous: Option<char> = None;
    while let Some(character) = characters.next() {
        if character.is_alphanumeric() {
            let starts_word = character.is_uppercase()
                && !current.is_empty()
                && (previous
                    .is_some_and(|previous| previous.is_lowercase() || previous.is_ascii_digit())
                    || (previous.is_some_and(char::is_uppercase)
                        && characters.peek().copied().is_some_and(char::is_lowercase)));
            if starts_word {
                tokens.push(current.to_lowercase());
                current.clear();
            }
            current.extend(character.to_lowercase());
        } else {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        }
        previous = Some(character);
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn model_identifier(raw: &str, fallback: &str) -> String {
    let mut identifier = raw
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    if identifier.is_empty() || identifier.chars().all(|character| character == '_') {
        identifier = fallback.to_string();
    }
    identifier.truncate(64);
    identifier
}

fn unique_identifier(base: String, used: &mut HashSet<String>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    for suffix_number in 2..10_000 {
        let suffix = format!("_{suffix_number}");
        let mut candidate = base.clone();
        candidate.truncate(64usize.saturating_sub(suffix.len()));
        candidate.push_str(&suffix);
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("identifier space exhausted")
}

fn truncate_chars(text: &str, limit: usize) -> String {
    let mut characters = text.chars();
    let truncated = characters.by_ref().take(limit).collect::<String>();
    if characters.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn rounded_score(score: f64) -> f64 {
    (score * 1_000.0).round() / 1_000.0
}

fn parse_limit(args: &Value, default: usize, maximum: usize) -> Result<usize, String> {
    let Some(value) = args.get("limit") else {
        return Ok(default);
    };
    let Some(value) = value.as_u64() else {
        return Err("`limit` must be an integer".to_string());
    };
    let value = usize::try_from(value).map_err(|_| "`limit` is too large".to_string())?;
    if value == 0 || value > maximum {
        return Err(format!("`limit` must be between 1 and {maximum}"));
    }
    Ok(value)
}

fn required_string<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("`{key}` must be a non-empty string"))
}

fn structured_json(value: Value) -> ToolResult {
    let rendered = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
    ToolResult::text(rendered).with_structured(value)
}

fn read_only_annotations(catalog: &CatalogAccess) -> ToolAnnotations {
    ToolAnnotations::new()
        .read_only(true)
        .destructive(false)
        .idempotent(true)
        .open_world(matches!(catalog, CatalogAccess::Deferred(_)))
}

fn dispatcher_annotations() -> ToolAnnotations {
    ToolAnnotations::new()
        .read_only(false)
        .destructive(true)
        .idempotent(false)
        .open_world(true)
}

struct McpListSourcesTool {
    catalog: Arc<CatalogAccess>,
    description: String,
}

#[async_trait]
impl Tool for McpListSourcesTool {
    fn name(&self) -> &'static str {
        MCP_LIST_SOURCES
    }

    fn title(&self) -> Option<String> {
        Some("List transitive MCP sources".to_string())
    }

    fn description(&self) -> String {
        self.description.clone()
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(read_only_annotations(&self.catalog))
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Optional full-text filter over source id, raw name, implementation metadata, instructions, provenance, and transport."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_SOURCE_LIMIT,
                    "description": format!("Maximum sources to return. Defaults to {DEFAULT_SOURCE_LIMIT}.")
                }
            },
            "additionalProperties": false
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "sources": { "type": "array", "items": { "type": "object" } },
                "total": { "type": "integer", "minimum": 0 }
            },
            "required": ["sources", "total"],
            "additionalProperties": false
        }))
    }

    fn requires_project_root(&self) -> bool {
        false
    }

    async fn call(&self, args: Value, _config: &AppConfig, _session: &SessionState) -> ToolResult {
        self.run(args, None).await
    }

    async fn call_with_context(
        &self,
        args: Value,
        _config: &AppConfig,
        _session: &SessionState,
        context: &ToolRequestContext,
    ) -> ToolResult {
        self.run(args, Some(&context.cancellation)).await
    }
}

impl McpListSourcesTool {
    async fn run(&self, args: Value, cancellation: Option<&CancellationToken>) -> ToolResult {
        let query = match args.get("query") {
            None | Some(Value::Null) => None,
            Some(Value::String(query)) => Some(query.as_str()),
            Some(_) => return ToolResult::error("`query` must be a string"),
        };
        let limit = match parse_limit(&args, DEFAULT_SOURCE_LIMIT, MAX_SOURCE_LIMIT) {
            Ok(limit) => limit,
            Err(error) => return ToolResult::error(error),
        };
        match self.catalog.discover(cancellation).await {
            Ok(catalog) => structured_json(catalog.list_sources(query, limit)),
            Err(error) => ToolResult::error(error),
        }
    }
}

struct McpSearchToolsTool {
    catalog: Arc<CatalogAccess>,
    description: String,
}

#[async_trait]
impl Tool for McpSearchToolsTool {
    fn name(&self) -> &'static str {
        MCP_SEARCH_TOOLS
    }

    fn title(&self) -> Option<String> {
        Some("Search transitive MCP tools".to_string())
    }

    fn description(&self) -> String {
        self.description.clone()
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(read_only_annotations(&self.catalog))
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Ranked full-text query. The BM25 index covers source metadata, tool id/name/title/description, and recursively useful input/output schema property names and descriptions."
                },
                "source": {
                    "type": "string",
                    "description": format!("Optional model-visible source id returned by `{MCP_LIST_SOURCES}`.")
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_SEARCH_LIMIT,
                    "description": format!("Maximum matches to return. Defaults to {DEFAULT_SEARCH_LIMIT}.")
                }
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "source": { "type": ["string", "null"] },
                "matches": { "type": "array", "items": { "type": "object" } },
                "total": { "type": "integer", "minimum": 0 }
            },
            "required": ["query", "source", "matches", "total"],
            "additionalProperties": false
        }))
    }

    fn requires_project_root(&self) -> bool {
        false
    }

    async fn call(&self, args: Value, _config: &AppConfig, _session: &SessionState) -> ToolResult {
        self.run(args, None).await
    }

    async fn call_with_context(
        &self,
        args: Value,
        _config: &AppConfig,
        _session: &SessionState,
        context: &ToolRequestContext,
    ) -> ToolResult {
        self.run(args, Some(&context.cancellation)).await
    }
}

impl McpSearchToolsTool {
    async fn run(&self, args: Value, cancellation: Option<&CancellationToken>) -> ToolResult {
        let query = match required_string(&args, "query") {
            Ok(query) => query,
            Err(error) => return ToolResult::error(error),
        };
        let source = match args.get("source") {
            None | Some(Value::Null) => None,
            Some(Value::String(source)) if !source.trim().is_empty() => Some(source.as_str()),
            Some(_) => return ToolResult::error("`source` must be a non-empty string"),
        };
        let limit = match parse_limit(&args, DEFAULT_SEARCH_LIMIT, MAX_SEARCH_LIMIT) {
            Ok(limit) => limit,
            Err(error) => return ToolResult::error(error),
        };
        if !query.chars().any(char::is_alphanumeric) {
            return ToolResult::error("`query` must contain at least one letter or number");
        }
        let catalog = match self.catalog.discover(cancellation).await {
            Ok(catalog) => catalog,
            Err(error) => return ToolResult::error(error),
        };
        match catalog.search(query, source, limit) {
            Ok(value) => structured_json(value),
            Err(error) => ToolResult::error(error),
        }
    }
}

struct McpGetToolTool {
    catalog: Arc<CatalogAccess>,
}

#[async_trait]
impl Tool for McpGetToolTool {
    fn name(&self) -> &'static str {
        MCP_GET_TOOL
    }

    fn title(&self) -> Option<String> {
        Some("Get a transitive MCP tool definition".to_string())
    }

    fn description(&self) -> String {
        format!(
            "Retrieve the exact upstream metadata and input/output schemas for one result from `{MCP_SEARCH_TOOLS}`. The response keeps model-visible `id` values separate from raw upstream `name` values and includes upstream title, annotations, icons, and `_meta` when supplied."
        )
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(read_only_annotations(&self.catalog))
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "source": {
                    "type": "string",
                    "description": format!("Model-visible source id returned by `{MCP_LIST_SOURCES}` or `{MCP_SEARCH_TOOLS}`.")
                },
                "tool": {
                    "type": "string",
                    "description": format!("Model-visible tool id returned by `{MCP_SEARCH_TOOLS}`.")
                }
            },
            "required": ["source", "tool"],
            "additionalProperties": false
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "source": { "type": "object" },
                "tool": { "type": "object" }
            },
            "required": ["source", "tool"],
            "additionalProperties": false
        }))
    }

    fn requires_project_root(&self) -> bool {
        false
    }

    async fn call(&self, args: Value, _config: &AppConfig, _session: &SessionState) -> ToolResult {
        self.run(args, None).await
    }

    async fn call_with_context(
        &self,
        args: Value,
        _config: &AppConfig,
        _session: &SessionState,
        context: &ToolRequestContext,
    ) -> ToolResult {
        self.run(args, Some(&context.cancellation)).await
    }
}

impl McpGetToolTool {
    async fn run(&self, args: Value, cancellation: Option<&CancellationToken>) -> ToolResult {
        let source_id = match required_string(&args, "source") {
            Ok(source) => source,
            Err(error) => return ToolResult::error(error),
        };
        let tool_id = match required_string(&args, "tool") {
            Ok(tool) => tool,
            Err(error) => return ToolResult::error(error),
        };
        let catalog = match self.catalog.discover(cancellation).await {
            Ok(catalog) => catalog,
            Err(error) => return ToolResult::error(error),
        };
        let source = match catalog.source(source_id) {
            Ok(source) => source,
            Err(error) => return ToolResult::error(error),
        };
        let tool = match catalog.tool(source, tool_id) {
            Ok(tool) => tool,
            Err(error) => return ToolResult::error(error),
        };
        structured_json(Catalog::tool_metadata(source, tool))
    }
}

struct McpCallToolTool {
    catalog: Arc<CatalogAccess>,
}

impl McpCallToolTool {
    async fn run(&self, mut args: Value, cancellation: Option<&CancellationToken>) -> ToolResult {
        let arguments = args
            .as_object_mut()
            .and_then(|object| object.remove("arguments"));
        let source_id = match required_string(&args, "source") {
            Ok(source) => source,
            Err(error) => return ToolResult::error(error),
        };
        let tool_id = match required_string(&args, "tool") {
            Ok(tool) => tool,
            Err(error) => return ToolResult::error(error),
        };
        let arguments = match arguments {
            None | Some(Value::Null) => None,
            Some(Value::Object(arguments)) => Some(arguments),
            Some(_) => return ToolResult::error(
                "`arguments` must be a JSON object mapping the selected tool's parameter names to values",
            ),
        };
        let catalog = match self.catalog.discover(cancellation).await {
            Ok(catalog) => catalog,
            Err(error) => return ToolResult::error(error),
        };
        let source = match catalog.source(source_id) {
            Ok(source) => source,
            Err(error) => return ToolResult::error(error),
        };
        let tool = match catalog.tool(source, tool_id) {
            Ok(tool) => tool,
            Err(error) => return ToolResult::error(error),
        };
        let mut params = CallToolRequestParams::new(tool.raw.name.to_string());
        if let Some(arguments) = arguments.filter(|arguments| !arguments.is_empty()) {
            params = params.with_arguments(arguments);
        }
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            return ToolResult::error("cancelled by downstream client");
        }

        forward_tool_call(
            &source.peer,
            params,
            &source.raw_name,
            tool.raw.name.as_ref(),
            source.tool_timeout,
            cancellation,
        )
        .await
    }
}

#[async_trait]
impl Tool for McpCallToolTool {
    fn name(&self) -> &'static str {
        MCP_CALL_TOOL
    }

    fn title(&self) -> Option<String> {
        Some("Call a transitive MCP tool".to_string())
    }

    fn description(&self) -> String {
        format!(
            "Invoke a catalog-mode upstream MCP tool selected by the model-visible source/tool ids returned by `{MCP_SEARCH_TOOLS}`. Call `{MCP_GET_TOOL}` first when exact arguments or upstream annotations matter. Results preserve upstream text, images, structured content, result metadata, and `isError`; configured timeouts and downstream cancellation are forwarded. Because this generic dispatcher can select tools with different side effects, its host-facing annotations are necessarily conservative and cannot reproduce per-tool approval semantics."
        )
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(dispatcher_annotations())
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "source": {
                    "type": "string",
                    "description": format!("Model-visible source id returned by `{MCP_LIST_SOURCES}` or `{MCP_SEARCH_TOOLS}`.")
                },
                "tool": {
                    "type": "string",
                    "description": format!("Model-visible tool id returned by `{MCP_SEARCH_TOOLS}`.")
                },
                "arguments": {
                    "type": "object",
                    "description": format!("Arguments matching the selected tool's input schema from `{MCP_GET_TOOL}`.")
                }
            },
            "required": ["source", "tool"],
            "additionalProperties": false
        })
    }

    fn call_identity(&self, args: &Value) -> ToolCallIdentity {
        let Some(catalog) = self.catalog.ready() else {
            return ToolCallIdentity::native(self.name());
        };
        let source = args
            .get("source")
            .and_then(Value::as_str)
            .and_then(|source_id| catalog.source(source_id).ok());
        match source {
            Some(source) => {
                let tool = args
                    .get("tool")
                    .and_then(Value::as_str)
                    .and_then(|tool_id| catalog.tool(source, tool_id).ok())
                    .map(|tool| tool.raw.name.to_string());
                ToolCallIdentity::mcp(self.name(), source.raw_name.clone(), tool)
            }
            None => ToolCallIdentity::native(self.name()),
        }
    }

    fn prepare_call<'a>(&'a self, args: &Value) -> Option<BoxFuture<'a, Result<(), String>>> {
        if self.catalog.ready().is_some()
            || required_string(args, "source").is_err()
            || required_string(args, "tool").is_err()
            || args.get("arguments").is_some_and(|value| !value.is_object() && !value.is_null())
        {
            return None;
        }
        Some(async { self.catalog.discover(None).await.map(|_| ()) }.boxed())
    }

    fn fills_structured_content(&self) -> bool {
        false
    }

    fn requires_project_root(&self) -> bool {
        false
    }

    async fn call(&self, args: Value, _config: &AppConfig, _session: &SessionState) -> ToolResult {
        self.run(args, None).await
    }

    async fn call_with_context(
        &self,
        args: Value,
        _config: &AppConfig,
        _session: &SessionState,
        context: &ToolRequestContext,
    ) -> ToolResult {
        self.run(args, Some(&context.cancellation)).await
    }
}

pub(crate) fn build_catalog_tools(inputs: Vec<CatalogSourceInput>) -> Vec<Box<dyn Tool>> {
    if inputs.is_empty() {
        return Vec::new();
    }
    let catalog = Catalog::new(inputs);
    let manifest = catalog.manifest_description();
    catalog_tools(CatalogAccess::Ready(catalog), &manifest)
}

pub(crate) fn build_deferred_catalog_tools(config: Arc<AppConfig>) -> Vec<Box<dyn Tool>> {
    let deferred = DeferredCatalog {
        config,
        ready: Arc::new(OnceLock::new()),
        task: OnceLock::new(),
    };
    catalog_tools(
        CatalogAccess::Deferred(Box::new(deferred)),
        "Private sources are discovered when a catalogue tool is first used.",
    )
}

fn catalog_tools(access: CatalogAccess, manifest: &str) -> Vec<Box<dyn Tool>> {
    let catalog = Arc::new(access);
    vec![
        Box::new(McpListSourcesTool {
            catalog: catalog.clone(),
            description: format!(
                "List or filter upstream MCP systems whose full tool catalog is kept private from downstream `tools/list`. {manifest} Use the returned model-visible source ids with `{MCP_SEARCH_TOOLS}`; raw configured names and implementation metadata remain available in the result."
            ),
        }),
        Box::new(McpSearchToolsTool {
            catalog: catalog.clone(),
            description: format!(
                "Search private transitive MCP tools with a local BM25 index instead of loading every upstream schema into the connector manifest. {manifest} Results contain stable model-visible source/tool ids plus raw upstream names; retrieve an exact definition with `{MCP_GET_TOOL}` before calling `{MCP_CALL_TOOL}` when needed."
            ),
        }),
        Box::new(McpGetToolTool {
            catalog: catalog.clone(),
        }),
        Box::new(McpCallToolTool { catalog }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizer_splits_names_for_ranked_search() {
        assert_eq!(
            tokenize("renameFunction_by-address"),
            ["rename", "function", "by", "address"]
        );
        assert_eq!(tokenize("readIDBMetadata"), ["read", "idb", "metadata"]);
    }

    #[test]
    fn identifiers_keep_raw_name_collisions_distinct() {
        let mut used = HashSet::new();
        let first = unique_identifier(model_identifier("a-b", "tool"), &mut used);
        let second = unique_identifier(model_identifier("a b", "tool"), &mut used);
        assert_eq!(first, "a_b");
        assert_eq!(second, "a_b_2");
    }

    #[test]
    fn schema_terms_include_recursive_property_names_and_descriptions() {
        let mut terms = HashMap::new();
        collect_schema_terms(
            &json!({
                "type": "object",
                "properties": {
                    "function_address": {
                        "type": "string",
                        "description": "Virtual address to decompile"
                    }
                }
            }),
            &mut terms,
        );
        assert!(terms.contains_key("function"));
        assert!(terms.contains_key("address"));
        assert!(terms.contains_key("decompile"));
    }
}

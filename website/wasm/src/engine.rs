//! The demo archive and its search.
//!
//! **Indexing** follows cass's indexer, message by message:
//! 1. content and title go through `redact_content` (indexer/mod.rs, `map_message_to_internal` and the
//!    conversation title), when redaction is on, as it is by default;
//! 2. hard noise is skipped (`is_hard_message_noise`, search/tantivy.rs:363);
//! 3. every other message becomes a Quill `CassDocument` (tantivy.rs:367), projected with the
//!    `legacy_v9` identity cass selects (quill_bridge.rs:188) into an index bound to
//!    `CASS_SEMANTIC_SCHEMA` with cass's Quill config (quill_bridge.rs:127);
//! 4. user and assistant messages are cut into passages (`embedding_passages`), each canonicalized
//!    (`canonicalize_for_embedding`) and embedded by cass's `HashEmbedder` (fnv1a-384) into an f16
//!    vector index, one row per passage.
//!
//! **Search** follows `src/search/query.rs`:
//! - lexical: `CassQueryParser::parse` with the agent/workspace filters as native clauses, Quill's
//!   ranked BM25, noise dropped after hydration (query.rs:9141), and the automatic `*term*` retry when
//!   the page is sparse (`search_with_fallback_admitted`, query.rs:8053);
//! - semantic: the canonicalized query embedded the same way, exact top-k over the passages with 4x
//!   chunk over-fetch, collapsed to each message's best passage (query.rs:5835-5887);
//! - hybrid: candidate budgets from the query's class (query.rs:1417-1469), both legs, then
//!   frankensearch's `rrf_fuse` with its default k = 60 (query.rs:3040). The page may pass another
//!   `k` to show what the constant does; each hit reports what each leg added to its score, and with
//!   `legs` the reply also carries each leg's own top hits, as fusion received them.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Instant;

use frankensearch::core::SearchFilter;
use frankensearch::fusion::{RrfConfig, candidate_count, rrf_fuse};
use frankensearch::index::InMemoryVectorIndex;
use frankensearch::quill::cass::{CassDocument, legacy_v9};
use frankensearch::quill::{
    Analyzer, CASS_SEMANTIC_SCHEMA, CassQueryFilters, CassQueryParser, CassWildcardPattern, QuillConfig,
    QuillIndex, SnippetConfig, SnippetGenerator, SnippetTerm, cass_has_boolean_operators, cass_sanitize_query,
};
use frankensearch::{Cx, QueryClass, ScoreSource, ScoredResult, VectorHit};
use serde::Deserialize;
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::indexer::redact_secrets::{redact_content, redaction_algorithm_fingerprint};
use crate::search::canonicalize::{
    canonicalize_for_embedding, embedding_passages, is_hard_message_noise, is_search_noise_text,
};
use crate::search::embedder::Embedder;
use crate::search::hash_embedder::HashEmbedder;
use crate::search::query::MatchType;
use crate::{ms, utf16_at};

/// The revisions this module is built from (engine.test.ts checks them against the Cargo.toml files).
/// frankensearch: the first commit that compiles for wasm32, not cass's pin (see Cargo.toml).
pub const FRANKENSEARCH_REV: &str = "edccc6784f9144bd70fe56509be6cbf17a4d4e0c";
/// What cass's Cargo.toml pins, reported beside the revision actually built.
pub const CASS_FRANKENSEARCH_REV: &str = "bc28e5e24edb1af4bb8e6ce0d83a6b40fa7c3c33";
pub const FAD_REV: &str = "42dc7bd00efe967d76c44d952ccd2fd89fed6f14";

/// cass's own files this module compiles, relative to the repository root.
pub const CASS_SOURCES: &[&str] = &[
    "src/indexer/redact_secrets.rs",
    "src/indexer/redact_secrets/unparsed_json.rs",
    "src/indexer/memoization.rs",
    "src/search/canonicalize.rs",
    "src/search/embedder.rs",
    "src/search/hash_embedder.rs",
    "src/search/hash_embedder/identity.rs",
    "src/ui/ranking.rs",
];

/// The CLI's sparse threshold for the wildcard retry (lib.rs:35802).
const SPARSE_THRESHOLD: usize = 3;
/// `CASS_AUTOMATIC_WILDCARD_FALLBACK_MAX_DOCS` default (query.rs:1299).
const WILDCARD_MAX_DOCS: usize = 10_000;
/// `AUTOMATIC_WILDCARD_FALLBACK_MAX_TOKEN_CHARS` (query.rs:1239).
const WILDCARD_MAX_TOKEN_CHARS: usize = 16;
/// `SEMANTIC_EXACT_CHUNK_OVERFETCH_MULTIPLIER` (query.rs:764).
const SEMANTIC_CHUNK_OVERFETCH: usize = 4;
/// Snippet width (query.rs:9094) and the semantic preview's (query.rs:4608).
const SNIPPET_CHARS: usize = 160;
const SEMANTIC_PREVIEW_CHARS: usize = 200;
/// Highlight markers handed to the snippet generator in place of cass's `<b>`/`</b>`: control
/// characters cannot occur in rendered text, so the page gets exact offsets instead of markup.
const MARK_OPEN: &str = "\u{1}";
const MARK_CLOSE: &str = "\u{2}";

pub struct Conversation {
    agent: String,
    workspace: Option<String>,
    title: Option<String>,
    source_path: String,
    started_at: Option<i64>,
}

pub struct Message {
    conversation: usize,
    idx: u64,
    role: String,
    created_at: Option<i64>,
    content: String,
}

struct Engine {
    lexical: QuillIndex,
    parser: CassQueryParser,
    embedder: HashEmbedder,
    vectors: Option<InMemoryVectorIndex>,
    /// Vector row → message.
    passage_message: Vec<usize>,
    conversations: Vec<Conversation>,
    messages: Vec<Message>,
    /// Quill document id → message.
    by_doc_id: HashMap<String, usize>,
    lexical_docs: usize,
}

static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);

fn with_engine<T>(f: impl FnOnce(&Engine) -> Result<T, String>) -> Result<T, String> {
    let guard = ENGINE.lock().unwrap_or_else(PoisonError::into_inner);
    f(guard.as_ref().ok_or("nothing is indexed yet: call cs_index first")?)
}

/// A capability context whose clock is a timer driver, installed as the current context while the
/// engine works, so every runtime time read reaches it. Without one, asupersync's wasm32 fallback clock
/// calls JavaScript's `Date.now` through wasm-bindgen, which a WASI module cannot reach (the same
/// construction as frankensearch.com's engine, web/wasm/src/engine.rs). Quill's own timings use
/// `std::time::Instant`, which WASI answers.
fn context() -> Cx {
    use asupersync::time::{TimerDriverHandle, VirtualClock};
    use asupersync::types::{Budget, RegionId, TaskId};
    let timer = TimerDriverHandle::with_virtual_clock(std::sync::Arc::new(VirtualClock::new()));
    Cx::new_with_drivers(
        RegionId::new_for_test(0, 1),
        TaskId::new_for_test(0, 0),
        Budget::INFINITE,
        None,
        None,
        None,
        Some(timer),
        None,
    )
}

/// Polls a future that never waits on I/O to completion on the calling thread.
fn finish<F: Future>(future: F) -> Result<F::Output, String> {
    let mut future = std::pin::pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..1_000_000 {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return Ok(value);
        }
    }
    Err("the engine did not finish".to_owned())
}

/// cass's Quill configuration (quill_bridge.rs:127), without the environment override.
fn cass_quill_config() -> QuillConfig {
    QuillConfig { max_visibility_lag_ms: u64::MAX, tier_fanout: usize::MAX, max_ingest_shards: 1, ..QuillConfig::default() }
}

/* ---------- about ---------- */

pub fn about(_: &str) -> Result<Value, String> {
    let connectors: Vec<&str> = franken_agent_detection::get_connector_factories().into_iter().map(|(slug, _)| slug).collect();
    let embedder = HashEmbedder::default();
    Ok(json!({
        "target": "wasm32-wasip1",
        "cass_sources": CASS_SOURCES,
        "frankensearch": {
            "version": "0.8.0",
            "rev": FRANKENSEARCH_REV,
            "cass_pins": CASS_FRANKENSEARCH_REV,
            "crates": ["frankensearch", "frankensearch-core", "frankensearch-embed", "frankensearch-index", "frankensearch-fusion", "frankensearch-quill"],
            "cass_schema": legacy_v9::CASS_SCHEMA_HASH,
        },
        "franken_agent_detection": { "version": "0.3.10", "rev": FAD_REV, "connectors": connectors },
        "embedder": { "id": embedder.id(), "dimension": embedder.dimension() },
        "redaction": { "patterns": crate::redact::PATTERNS.len(), "fingerprint": redaction_algorithm_fingerprint() },
    }))
}

/* ---------- index ---------- */

#[derive(Deserialize)]
struct IndexInput {
    conversations: Vec<ConversationIn>,
    #[serde(default = "yes")]
    redact: bool,
}
const fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct ConversationIn {
    #[serde(alias = "agent_slug")]
    agent: String,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    source_path: Option<String>,
    #[serde(default)]
    started_at: Option<i64>,
    messages: Vec<MessageIn>,
}

#[derive(Deserialize)]
struct MessageIn {
    role: String,
    #[serde(alias = "content")]
    text: String,
    #[serde(default)]
    created_at: Option<i64>,
    #[serde(default)]
    idx: Option<i64>,
}

pub fn index(input: &str) -> Result<Value, String> {
    let input: IndexInput = serde_json::from_str(input).map_err(|e| e.to_string())?;
    let total_started = Instant::now();

    // 1. Redaction, as cass's indexer applies it before anything is stored.
    let started = Instant::now();
    let mut redacted = 0usize;
    let mut scrub = |text: String| -> String {
        if !input.redact {
            return text;
        }
        let clean = redact_content(&text);
        if clean != text {
            redacted += 1;
        }
        clean
    };
    let mut conversations = Vec::with_capacity(input.conversations.len());
    let mut messages = Vec::new();
    for (c, conv) in input.conversations.into_iter().enumerate() {
        let source_path = conv.source_path.unwrap_or_else(|| format!("demo/{}/{c}", conv.agent));
        conversations.push(Conversation {
            agent: conv.agent,
            workspace: conv.workspace,
            title: conv.title.map(&mut scrub),
            source_path,
            started_at: conv.started_at,
        });
        for (i, m) in conv.messages.into_iter().enumerate() {
            messages.push(Message {
                conversation: c,
                idx: m.idx.and_then(|n| u64::try_from(n).ok()).unwrap_or(i as u64),
                role: m.role,
                created_at: m.created_at,
                content: scrub(m.text),
            });
        }
    }
    let redact_ms = ms(started);

    // 2-3. The lexical index: Quill bound to cass's schema.
    let started = Instant::now();
    let cx = context();
    let _current = Cx::set_current(Some(cx.clone()));
    let lexical =QuillIndex::in_memory_with_schema(CASS_SEMANTIC_SCHEMA, cass_quill_config()).map_err(|e| e.to_string())?;
    let mut projected = Vec::new();
    let mut by_doc_id = HashMap::new();
    let mut noise = 0usize;
    for (m, msg) in messages.iter().enumerate() {
        if is_hard_message_noise(Some(msg.role.as_str()), &msg.content) {
            noise += 1;
            continue;
        }
        let conv = &conversations[msg.conversation];
        let document = CassDocument {
            agent: conv.agent.clone(),
            workspace: conv.workspace.clone(),
            workspace_original: None,
            source_path: conv.source_path.clone(),
            msg_idx: msg.idx,
            created_at: msg.created_at.or(conv.started_at),
            title: conv.title.clone(),
            content: msg.content.clone(),
            source_id: "local".to_owned(),
            origin_kind: "local".to_owned(),
            origin_host: None,
            conversation_id: Some(msg.conversation as i64 + 1),
        };
        let schema_document = legacy_v9::to_schema_document(&document);
        by_doc_id.insert(schema_document.id.clone(), m);
        projected.push(schema_document);
    }
    finish(lexical.index_schema_documents(&cx, &projected))?.map_err(|e| e.to_string())?;
    finish(lexical.commit(&cx))?.map_err(|e| e.to_string())?;
    let parser = CassQueryParser::new(CASS_SEMANTIC_SCHEMA).map_err(|e| e.to_string())?;
    let lexical_ms = ms(started);

    // 4. The semantic index: passages of user and assistant messages, hash-embedded.
    let started = Instant::now();
    let embedder = HashEmbedder::default();
    let mut ids = Vec::new();
    let mut vectors = Vec::new();
    let mut passage_message = Vec::new();
    for (m, msg) in messages.iter().enumerate() {
        if !matches!(msg.role.as_str(), "user" | "assistant") || msg.content.is_empty() {
            continue;
        }
        for (chunk, passage) in embedding_passages(&msg.content).into_iter().enumerate() {
            let canonical = canonicalize_for_embedding(passage);
            if canonical.is_empty() {
                continue;
            }
            vectors.push(embedder.embed_sync(&canonical).map_err(|e| e.to_string())?);
            ids.push(format!("m|{m}|{chunk}"));
            passage_message.push(m);
        }
    }
    let passages = ids.len();
    let vector_index = if passages == 0 {
        None
    } else {
        Some(InMemoryVectorIndex::from_vectors(ids, vectors, embedder.dimension()).map_err(|e| e.to_string())?)
    };
    let semantic_ms = ms(started);

    let reply = json!({
        "conversations": conversations.len(),
        "messages": messages.len(),
        "lexical_docs": projected.len(),
        "skipped_noise": noise,
        "passages": passages,
        "redacted_fields": redacted,
        "embedder": { "id": embedder.id(), "dimension": embedder.dimension() },
        "ms": { "redact": redact_ms, "lexical": lexical_ms, "semantic": semantic_ms, "total": ms(total_started) },
    });
    let lexical_docs = projected.len();
    *ENGINE.lock().unwrap_or_else(PoisonError::into_inner) = Some(Engine {
        lexical,
        parser,
        embedder,
        vectors: vector_index,
        passage_message,
        conversations,
        messages,
        by_doc_id,
        lexical_docs,
    });
    Ok(reply)
}

/* ---------- search ---------- */

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Lexical,
    Semantic,
    #[default]
    Hybrid,
}

impl Mode {
    const fn name(self) -> &'static str {
        match self {
            Mode::Lexical => "lexical",
            Mode::Semantic => "semantic",
            Mode::Hybrid => "hybrid",
        }
    }
}

#[derive(Deserialize)]
struct SearchInput {
    q: String,
    #[serde(default)]
    mode: Mode,
    #[serde(default = "ten")]
    limit: usize,
    #[serde(default)]
    agents: Vec<String>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    workspaces: Vec<String>,
    /// Hybrid only: the RRF constant K, cass's 60 (frankensearch's default) when absent.
    #[serde(default)]
    k: Option<f64>,
    /// Hybrid only: also return the top `legs` hits of each leg's own list, as fusion received them.
    #[serde(default)]
    legs: usize,
}
const fn ten() -> usize {
    10
}

/// One ranked message from one leg.
#[derive(Clone, Copy)]
struct Ranked {
    message: usize,
    score: f32,
}

struct LexicalLeg {
    hits: Vec<Ranked>,
    total: usize,
    /// The query actually answered: the original, or its `*term*` retry.
    ran: String,
    wildcard: bool,
    match_type: MatchType,
    parse_ms: f64,
    search_ms: f64,
}

/// `nfc_sanitize_query` (query.rs:866): NFC, then Quill's CASS sanitizer.
fn nfc_sanitize(query: &str) -> String {
    cass_sanitize_query(&query.nfc().collect::<String>())
}

/// `dominant_match_type` (query.rs:4529): the loosest wildcard class among the terms.
fn dominant_match_type(query: &str) -> MatchType {
    let mut worst = MatchType::Exact;
    for term in query.split_whitespace() {
        let mt = match CassWildcardPattern::parse(term) {
            CassWildcardPattern::Exact(_) => MatchType::Exact,
            CassWildcardPattern::Prefix(_) => MatchType::Prefix,
            CassWildcardPattern::Suffix(_) => MatchType::Suffix,
            CassWildcardPattern::Substring(_) => MatchType::Substring,
            CassWildcardPattern::Complex(_) => MatchType::Wildcard,
        };
        if mt.quality_factor() < worst.quality_factor() {
            worst = mt;
        }
    }
    worst
}

/// `is_tool_invocation_noise` (query.rs:4549), unchanged.
fn is_tool_invocation_noise(content: &str) -> bool {
    let trimmed = content.trim();
    if trimmed.starts_with("[Tool:") {
        if let Some(close_idx) = trimmed.find(']') {
            let after = &trimmed[close_idx + 1..];
            if !after.trim().is_empty() {
                return false;
            }
            let inner = &trimmed[6..close_idx];
            return inner.trim().is_empty();
        }
        return true;
    }
    if trimmed.len() < 20 {
        let lower = trimmed.to_lowercase();
        if lower.starts_with("[tool") || lower.starts_with("tool:") {
            return true;
        }
    }
    false
}

/// `hit_is_noise` (query.rs:4583): what cass drops from a page after hydration.
fn is_noise(content: &str, sanitized_query: &str) -> bool {
    !content.is_empty() && (is_search_noise_text(content, sanitized_query) || is_tool_invocation_noise(content))
}

/// `indexed_terms::allows_automatic_wildcard` (query/indexed_terms.rs:122) for the queries this module
/// lowers natively: every operand a bare, wildcard-free term with an admitted ASCII part.
fn allows_automatic_wildcard(raw: &str) -> bool {
    if raw.trim().is_empty() || !raw.is_ascii() || raw.contains('"') {
        return false;
    }
    raw.split_whitespace().all(|token| {
        !token.contains('*')
            && cass_sanitize_query(token)
                .split_whitespace()
                .any(|part| part.len() <= 256 && part.bytes().any(|b| b.is_ascii_alphanumeric()))
    })
}

impl Engine {
    fn filters(&self, agents: &[String], workspaces: &[String]) -> CassQueryFilters {
        CassQueryFilters { agents: agents.to_vec(), workspaces: workspaces.to_vec(), ..CassQueryFilters::default() }
    }

    /// One lexical page: parse, rank, hydrate, drop noise. The fetch over-asks the way `search_admitted`
    /// does (query.rs:5115): twice the page for small pages, half again for larger ones.
    fn lexical_page(&self, cx: &Cx, query: &str, filters: &CassQueryFilters, limit: usize) -> Result<(Vec<Ranked>, usize, f64, f64), String> {
        let started = Instant::now();
        let parsed = self.parser.parse(query, filters).query;
        let parse_ms = ms(started);
        let started = Instant::now();
        let fetch = if limit <= 16 { limit * 2 } else { limit + limit.div_ceil(2) };
        let page = self.lexical.search_preparsed_paginated(cx, &parsed, fetch.max(1), 0, true).map_err(|e| e.to_string())?;
        let sanitized = nfc_sanitize(query);
        let mut hits = Vec::with_capacity(limit);
        for hit in page.hits.iter() {
            let Some(&message) = self.by_doc_id.get(&hit.document_id) else { continue };
            if is_noise(&self.messages[message].content, &sanitized) {
                continue;
            }
            hits.push(Ranked { message, score: hit.score });
            if hits.len() == limit {
                break;
            }
        }
        let total = page.total_count.and_then(|n| usize::try_from(n).ok()).unwrap_or(hits.len());
        Ok((hits, total, parse_ms, ms(started)))
    }

    /// `search_with_fallback_admitted` (query.rs:8053): when the page is sparse and the query is plain
    /// words, retry with every word as `*word*` and keep the retry only if it finds strictly more.
    fn lexical(&self, cx: &Cx, query: &str, filters: &CassQueryFilters, limit: usize) -> Result<LexicalLeg, String> {
        let (hits, total, parse_ms, search_ms) = self.lexical_page(cx, query, filters, limit)?;
        let mut leg = LexicalLeg { hits, total, ran: query.to_owned(), wildcard: false, match_type: dominant_match_type(query), parse_ms, search_ms };
        let sparse = leg.hits.len() < SPARSE_THRESHOLD.min(limit.max(1));
        if !sparse || query.contains('*') || cass_has_boolean_operators(query) || query.trim().is_empty() || self.lexical_docs > WILDCARD_MAX_DOCS {
            return Ok(leg);
        }
        let long_term = cass_sanitize_query(query).split_whitespace().any(|t| t.trim_matches('*').chars().count() > WILDCARD_MAX_TOKEN_CHARS);
        if (leg.hits.is_empty() && long_term) || !allows_automatic_wildcard(query) {
            return Ok(leg);
        }
        let wildcard = query.split_whitespace().map(|term| format!("*{}*", term.trim_matches('*'))).collect::<Vec<_>>().join(" ");
        // A failed retry (Quill's query fuel) keeps the original page, as cass does.
        if let Ok((hits, total, parse_ms, search_ms)) = self.lexical_page(cx, &wildcard, filters, limit) {
            leg.parse_ms += parse_ms;
            leg.search_ms += search_ms;
            if hits.len() > leg.hits.len() {
                leg.hits = hits;
                leg.total = total;
                leg.ran = wildcard;
                leg.wildcard = true;
                leg.match_type = MatchType::ImplicitWildcard;
            }
        }
        Ok(leg)
    }

    /// Exact top-k over the passages with 4x chunk over-fetch, each message's best passage kept.
    fn semantic(&self, query: &str, agents: &[String], workspaces: &[String], limit: usize) -> Result<(Vec<Ranked>, f64, f64), String> {
        let started = Instant::now();
        let canonical = canonicalize_for_embedding(query);
        let Some(vectors) = self.vectors.as_ref().filter(|_| !canonical.is_empty()) else {
            return Ok((Vec::new(), ms(started), 0.0));
        };
        let embedding = self.embedder.embed_sync(&canonical).map_err(|e| e.to_string())?;
        let embed_ms = ms(started);
        let started = Instant::now();
        let filter = MessageFilter { engine: self, agents, workspaces };
        let filtered = !agents.is_empty() || !workspaces.is_empty();
        let rows = self.passage_message.len();
        // cass widens the fetch up to 3x the page before giving up (query.rs:7654); one pass covers it here.
        let k = limit.saturating_mul(3).saturating_mul(SEMANTIC_CHUNK_OVERFETCH).min(rows).max(1);
        let found = vectors
            .search_top_k(&embedding, k, if filtered { Some(&filter as &dyn SearchFilter) } else { None })
            .map_err(|e| e.to_string())?;
        let sanitized = nfc_sanitize(query);
        let mut seen = HashSet::new();
        let mut hits = Vec::with_capacity(limit);
        for hit in found {
            let Some(message) = parse_passage_id(&hit.doc_id) else { continue };
            if !seen.insert(message) || is_noise(&self.messages[message].content, &sanitized) {
                continue;
            }
            hits.push(Ranked { message, score: hit.score });
            if hits.len() == limit {
                break;
            }
        }
        Ok((hits, embed_ms, ms(started)))
    }
}

fn parse_passage_id(doc_id: &str) -> Option<usize> {
    doc_id.strip_prefix("m|")?.split('|').next()?.parse().ok()
}

/// The agent/workspace filter applied inside the vector scan, as cass's `SemanticFilter` is
/// (vector_index.rs:829).
struct MessageFilter<'a> {
    engine: &'a Engine,
    agents: &'a [String],
    workspaces: &'a [String],
}

impl SearchFilter for MessageFilter<'_> {
    fn matches(&self, doc_id: &str, _: Option<&serde_json::Value>) -> bool {
        let Some(message) = parse_passage_id(doc_id) else { return false };
        let conv = &self.engine.conversations[self.engine.messages[message].conversation];
        (self.agents.is_empty() || self.agents.iter().any(|a| *a == conv.agent))
            && (self.workspaces.is_empty() || conv.workspace.as_ref().is_some_and(|w| self.workspaces.contains(w)))
    }

    fn name(&self) -> &'static str {
        "agent_workspace"
    }
}

/// `hybrid_stage_multipliers` (query.rs:1417): lexical and semantic candidate multipliers per class.
const fn stage_multipliers(class: QueryClass) -> (usize, usize) {
    match class {
        QueryClass::Identifier => (6, 2),
        QueryClass::ShortKeyword => (4, 4),
        QueryClass::NaturalLanguage => (2, 8),
        QueryClass::Empty => (0, 0),
    }
}

/// The key a hit is fused under (cass's `search_hit_doc_id` joins the message's provenance; one
/// message here is one key).
fn fusion_key(message: usize) -> String {
    format!("msg:{message}")
}

fn fused_message(doc_id: &str) -> Option<usize> {
    doc_id.strip_prefix("msg:")?.parse().ok()
}

/// `snippet_terms_for_query` (query.rs:4798), unchanged.
fn snippet_terms_for_query(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| c == '"' || c == '\''))
        .filter(|word| !matches!(*word, "AND" | "OR" | "NOT"))
        .map(|word| word.rsplit(':').next().unwrap_or(word))
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `is_prefix_only` (query.rs:10831): one alphanumeric word skips the snippet generator.
fn is_prefix_only(query: &str) -> bool {
    let tokens: Vec<&str> = query.split_whitespace().collect();
    tokens.len() == 1 && tokens[0].chars().all(char::is_alphanumeric)
}

/// `quick_prefix_snippet` (query.rs:10841): 15 characters before the first case-insensitive match,
/// `max_chars` in all, the match marked. Marks are the module's markers instead of `**`.
fn quick_prefix_snippet(content: &str, query: &str, max_chars: usize) -> String {
    let take = |chars: std::str::Chars<'_>| {
        let mut chars = chars;
        let snippet: String = chars.by_ref().take(max_chars).collect();
        if chars.next().is_some() { format!("{snippet}…") } else { snippet }
    };
    if query.is_empty() {
        return take(content.chars());
    }
    let lc_content = content.to_lowercase();
    let lc_query = query.to_lowercase();
    let Some(pos) = lc_content.find(&lc_query) else {
        return take(content.chars());
    };
    let match_start = lc_content[..pos].chars().count();
    let query_len = lc_query.chars().count();
    let start = match_start.saturating_sub(15);
    let mut chars = content.chars().skip(start);
    let mut snippet = String::new();
    let mut taken = 0;
    let mut at = start;
    while taken < max_chars {
        if at == match_start {
            snippet.push_str(MARK_OPEN);
            for _ in 0..query_len {
                if let Some(ch) = chars.next() {
                    snippet.push(ch);
                    taken += 1;
                    at += 1;
                }
            }
            snippet.push_str(MARK_CLOSE);
            if taken >= max_chars {
                break;
            }
            continue;
        }
        match chars.next() {
            Some(ch) => {
                snippet.push(ch);
                taken += 1;
                at += 1;
            }
            None => break,
        }
    }
    if chars.next().is_some() { format!("{snippet}…") } else { snippet }
}

/// `snippet_from_content` (query.rs:4608): the semantic leg's preview.
fn snippet_from_content(content: &str) -> String {
    let trimmed = content.trim();
    let mut chars = trimmed.chars();
    let preview: String = chars.by_ref().take(SEMANTIC_PREVIEW_CHARS).collect();
    if chars.next().is_some() { format!("{preview}...") } else { preview }
}

/// Strips the markers and returns the text with each marked span as UTF-16 `[start, end)`.
/// Undoes the escaping Quill's snippet generator applies for HTML display (snippet.rs,
/// `push_escaped_html`), so the page gets the message's own text and sets it as text.
fn unescape_html(escaped: &str) -> String {
    escaped.replace("&quot;", "\"").replace("&#x27;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

fn unmark(marked: &str) -> (String, Vec<[usize; 2]>) {
    let mut text = String::with_capacity(marked.len());
    let mut spans = Vec::new();
    let mut open = None;
    for ch in marked.chars() {
        match ch {
            '\u{1}' => open = Some(text.len()),
            '\u{2}' => {
                if let Some(start) = open.take() {
                    spans.push([start, text.len()]);
                }
            }
            _ => text.push(ch),
        }
    }
    let spans = spans.into_iter().map(|[s, e]| [utf16_at(&text, s), utf16_at(&text, e)]).collect();
    (text, spans)
}

pub fn search(input: &str) -> Result<Value, String> {
    let mut request: SearchInput = serde_json::from_str(input).map_err(|e| e.to_string())?;
    if let Some(agent) = request.agent.take() {
        request.agents.push(agent);
    }
    let limit = request.limit.clamp(1, 200);
    let legs = request.legs.min(200);
    // RRF's K: cass passes frankensearch's default, 60 (query.rs:3040); the page may ask for another.
    // frankensearch would quietly use 60 for a K it cannot take, so the bridge refuses one instead.
    let k = request.k.unwrap_or_else(|| RrfConfig::default().k);
    if !(k.is_finite() && k >= 0.0) {
        return Err(format!("k must be a finite number of at least 0, not {k}"));
    }
    let rrf = RrfConfig { k, ..RrfConfig::default() };
    let total_started = Instant::now();
    with_engine(|engine| {
        let cx = context();
        let _current = Cx::set_current(Some(cx.clone()));
        let filters = engine.filters(&request.agents, &request.workspaces);
        let class = QueryClass::classify(&request.q);
        let mut timing = serde_json::Map::new();

        // Budgets: hybrid asks each leg for the class's multiple of the page (query.rs:1449-1468).
        let (lex_budget, sem_budget) = match request.mode {
            Mode::Lexical | Mode::Semantic => (limit, limit),
            Mode::Hybrid => {
                let (lm, sm) = stage_multipliers(class);
                (
                    candidate_count(limit, 0, lm.max(1)).max(limit).min(engine.lexical_docs.max(1)),
                    candidate_count(limit, 0, sm.max(1)).max(limit),
                )
            }
        };
        // An empty semantic query makes hybrid lexical-only (query.rs:8439).
        let run_semantic = request.mode == Mode::Semantic || (request.mode == Mode::Hybrid && class != QueryClass::Empty);
        let run_lexical = request.mode != Mode::Semantic;

        let lexical = if run_lexical { Some(engine.lexical(&cx, &request.q, &filters, lex_budget)?) } else { None };
        if let Some(leg) = &lexical {
            timing.insert("parse".into(), json!(leg.parse_ms));
            timing.insert("lexical".into(), json!(leg.search_ms));
        }
        let semantic = if run_semantic {
            let (hits, embed_ms, vector_ms) = engine.semantic(&request.q, &request.agents, &request.workspaces, sem_budget)?;
            timing.insert("embed".into(), json!(embed_ms));
            timing.insert("vector".into(), json!(vector_ms));
            Some(hits)
        } else {
            None
        };

        // The final order: one leg's own, or the two fused.
        struct Row {
            message: usize,
            score: f64,
            lexical: Option<(usize, f32)>,
            semantic: Option<(usize, f32)>,
            /// Hybrid: what each leg added to the fused score.
            terms: Option<(Option<f64>, Option<f64>)>,
        }
        let lex_hits = lexical.as_ref().map(|l| l.hits.as_slice()).unwrap_or_default();
        let sem_hits = semantic.as_deref().unwrap_or_default();
        let lex_rank: HashMap<usize, (usize, f32)> = lex_hits.iter().enumerate().map(|(i, h)| (h.message, (i, h.score))).collect();
        let sem_rank: HashMap<usize, (usize, f32)> = sem_hits.iter().enumerate().map(|(i, h)| (h.message, (i, h.score))).collect();
        let started = Instant::now();
        let rows: Vec<Row> = match request.mode {
            Mode::Lexical => lex_hits
                .iter()
                .map(|h| Row { message: h.message, score: f64::from(h.score), lexical: lex_rank.get(&h.message).copied(), semantic: None, terms: None })
                .collect(),
            Mode::Semantic => sem_hits
                .iter()
                .map(|h| Row { message: h.message, score: f64::from(h.score), lexical: None, semantic: sem_rank.get(&h.message).copied(), terms: None })
                .collect(),
            Mode::Hybrid => {
                let lexical_scored: Vec<ScoredResult> = lex_hits
                    .iter()
                    .map(|h| ScoredResult {
                        doc_id: fusion_key(h.message).into(),
                        score: h.score,
                        source: ScoreSource::Lexical,
                        index: None,
                        fast_score: None,
                        quality_score: None,
                        lexical_score: Some(h.score),
                        rerank_score: None,
                        explanation: None,
                        metadata: None,
                    })
                    .collect();
                let semantic_scored: Vec<VectorHit> = sem_hits
                    .iter()
                    .enumerate()
                    .map(|(i, h)| VectorHit { index: u32::try_from(i).unwrap_or(u32::MAX), score: h.score, doc_id: fusion_key(h.message).into() })
                    .collect();
                let fuse = |lexical: &[ScoredResult], semantic: &[VectorHit]| {
                    rrf_fuse(lexical, semantic, lexical.len() + semantic.len(), 0, &rrf)
                        .into_iter()
                        .filter_map(|f| Some((fused_message(f.doc_id.as_str())?, f.rrf_score)))
                        .collect::<Vec<_>>()
                };
                // Each leg's term in a hit's score is the score rrf_fuse gives that leg's list alone:
                // frankensearch's own 1 / (K + rank), never restated here.
                let lex_terms: HashMap<usize, f64> = fuse(&lexical_scored, &[]).into_iter().collect();
                let sem_terms: HashMap<usize, f64> = fuse(&[], &semantic_scored).into_iter().collect();
                fuse(&lexical_scored, &semantic_scored)
                    .into_iter()
                    .map(|(message, score)| Row {
                        message,
                        score,
                        lexical: lex_rank.get(&message).copied(),
                        semantic: sem_rank.get(&message).copied(),
                        terms: Some((lex_terms.get(&message).copied(), sem_terms.get(&message).copied())),
                    })
                    .take(limit)
                    .collect()
            }
        };
        if request.mode == Mode::Hybrid {
            timing.insert("fuse".into(), json!(ms(started)));
        }

        // Snippets: the lexical leg's (Quill's generator, or the single-word preview), else the
        // semantic preview, as `rrf_fuse_hits_with_coverage` keeps the lexical payload (query.rs:3013).
        let started = Instant::now();
        let ran = lexical.as_ref().map_or(request.q.as_str(), |l| l.ran.as_str());
        let sanitized = nfc_sanitize(ran);
        let prefix_only = is_prefix_only(&sanitized);
        let mut generator = (!prefix_only).then(|| {
            SnippetGenerator::new(
                Analyzer::CassHyphenNormalize,
                snippet_terms_for_query(&sanitized).into_iter().map(|t| SnippetTerm::new(t, 1)),
                SnippetConfig { max_chars: SNIPPET_CHARS, highlight_prefix: MARK_OPEN.to_owned(), highlight_postfix: MARK_CLOSE.to_owned() },
            )
        });
        let lexical_match = lexical.as_ref().map_or(MatchType::Exact, |l| l.match_type);
        let mut render = |row: &Row| {
            let msg = &engine.messages[row.message];
            let conv = &engine.conversations[msg.conversation];
            let marked = if row.lexical.is_some() {
                match generator.as_mut().and_then(|g| g.snippet(&msg.content)) {
                    Some(s) => unescape_html(&s),
                    None => quick_prefix_snippet(&msg.content, &sanitized, SNIPPET_CHARS),
                }
            } else {
                snippet_from_content(&msg.content)
            };
            let (snippet, highlights) = unmark(&marked);
            let match_type = if row.lexical.is_some() { lexical_match } else { MatchType::Exact };
            json!({
                "message": row.message,
                "conversation": msg.conversation,
                "line_number": msg.idx + 1,
                "agent": conv.agent,
                "workspace": conv.workspace,
                "title": conv.title,
                "source_path": conv.source_path,
                "role": msg.role,
                "created_at": msg.created_at.or(conv.started_at),
                "score": row.score,
                "lexical": row.lexical.map(|(rank, score)| json!({ "rank": rank, "score": score })),
                "semantic": row.semantic.map(|(rank, score)| json!({ "rank": rank, "score": score })),
                "match_type": match_type.name(),
                "snippet": snippet,
                "highlights": highlights,
                "rrf": row.terms.map(|(lexical, semantic)| json!({ "lexical": lexical, "semantic": semantic })),
            })
        };
        let hits: Vec<Value> = rows.iter().map(&mut render).collect();
        // Each leg's own list, top first, as fusion received it (hybrid, when asked for).
        let leg = |hits: &[Ranked], render: &mut dyn FnMut(&Row) -> Value| -> Vec<Value> {
            hits.iter()
                .take(legs)
                .map(|h| {
                    render(&Row {
                        message: h.message,
                        score: f64::from(h.score),
                        lexical: lex_rank.get(&h.message).copied(),
                        semantic: sem_rank.get(&h.message).copied(),
                        terms: None,
                    })
                })
                .collect()
        };
        let legs_json = (request.mode == Mode::Hybrid && legs > 0)
            .then(|| json!({ "lexical": leg(lex_hits, &mut render), "semantic": leg(sem_hits, &mut render) }));
        timing.insert("snippets".into(), json!(ms(started)));
        timing.insert("total".into(), json!(ms(total_started)));

        Ok(json!({
            "query": request.q,
            "mode": request.mode.name(),
            "class": format!("{class:?}"),
            "budgets": { "lexical": if run_lexical { Some(lex_budget) } else { None }, "semantic": if run_semantic { Some(sem_budget) } else { None } },
            "lexical_total": lexical.as_ref().map(|l| l.total),
            "lexical_count": lexical.as_ref().map(|l| l.hits.len()),
            "semantic_count": semantic.as_ref().map(Vec::len),
            "wildcard_fallback": lexical.as_ref().is_some_and(|l| l.wildcard),
            "lexical_query": lexical.as_ref().map(|l| l.ran.clone()),
            "k": (request.mode == Mode::Hybrid).then_some(k),
            "hits": hits,
            "legs": legs_json,
            "ms": timing,
        }))
    })
}

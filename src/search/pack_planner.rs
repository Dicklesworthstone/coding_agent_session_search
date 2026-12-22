//! Deterministic answer-pack evidence selection.
//!
//! This module is intentionally independent of the CLI. `cass pack` will wire it
//! to search, source health, renderers, and robot docs in later beads.

mod source_citations;

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use once_cell::sync::Lazy;
use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::indexer::redact_secrets::{redact_archived_content, redact_text};
use crate::robot_budget_envelope::BudgetBlock;

use super::query::{MatchType, SearchHit};

const TOKEN_ESTIMATE_CHARS_PER_TOKEN: usize = 4;
const DEFAULT_FRESHNESS_WINDOW_SECONDS: i64 = 30 * 24 * 60 * 60;
const PACK_CANDIDATE_LIMIT_CAP: usize = 2_048;
const REDACTED_VALUE_MARKER: &str = "[REDACTED]";
const REDACTED_PATH_PREFIX: &str = "[REDACTED_PATH]";
const REDACTED_REMOTE_HOST_MARKER: &str = "[REDACTED_REMOTE_HOST]";
const REDACTED_SOURCE_MARKER: &str = "[REDACTED_SOURCE]";
const REDACTED_ENCRYPTED_PAYLOAD_MARKER: &str = "[REDACTED_ENCRYPTED_PAYLOAD]";

static PRIVATE_PATH_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"(?x)
        (?:
            (?:/home/[^/\s"'`<>\[\](){}:,;]+|/Users/[^/\s"'`<>\[\](){}:,;]+|~)
            (?:/[^\s"'`<>\[\](){}:,;]+)*
          |
            [A-Za-z]:\\Users\\[^\\\s"'`<>\[\](){}:,;]+
            (?:\\[^\s"'`<>\[\](){}:,;]+)*
        )
        "#,
    )
    .expect("private path redaction regex")
});

static ENCRYPTED_PAYLOAD_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(?:encrypted_(?:payload(?:_material)?|content|blob|material)|ciphertext)\b\s*[:=]\s*[A-Za-z0-9+/=_:.-]{16,}",
    )
    .expect("encrypted payload redaction regex")
});

static PRIVATE_HOST_LABEL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(?:[A-Za-z0-9._%+-]+@)?[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*(?:\.internal|\.local)\b",
    )
    .expect("private host label redaction regex")
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackPlannerLimits {
    pub max_tokens: usize,
    pub max_sessions: usize,
    pub max_evidence: usize,
    pub context_lines: usize,
    pub max_excerpt_chars: usize,
}

impl Default for PackPlannerLimits {
    fn default() -> Self {
        Self {
            max_tokens: 12_000,
            max_sessions: 8,
            max_evidence: 24,
            context_lines: 3,
            max_excerpt_chars: 1_600,
        }
    }
}

impl PackPlannerLimits {
    pub fn validate(&self) -> Result<(), PackPlannerLimitError> {
        validate_range("max_tokens", self.max_tokens, 1_024, 200_000)?;
        validate_range("max_sessions", self.max_sessions, 1, 64)?;
        validate_range("max_evidence", self.max_evidence, 1, 256)?;
        validate_range("context_lines", self.context_lines, 0, 40)?;
        validate_range("max_excerpt_chars", self.max_excerpt_chars, 80, 8_000)?;
        Ok(())
    }
}

fn validate_range(
    field: &'static str,
    value: usize,
    min: usize,
    max: usize,
) -> Result<(), PackPlannerLimitError> {
    if (min..=max).contains(&value) {
        Ok(())
    } else {
        Err(PackPlannerLimitError {
            field,
            value,
            min,
            max,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackPlannerLimitError {
    pub field: &'static str,
    pub value: usize,
    pub min: usize,
    pub max: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PackFreshnessPolicy {
    #[default]
    PreferRecent,
    Strict,
    AllowStale,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackEvidenceRole {
    AssistantConclusion,
    ToolResult,
    UserRequirement,
    ToolCallArgument,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackSourceReadiness {
    #[default]
    Healthy,
    StaleReadable,
    IncompleteMetadata,
    Unavailable,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackLexicalReadiness {
    #[default]
    Ready,
    Stale,
    Missing,
    Rebuilding,
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackSemanticReadiness {
    #[default]
    NotReported,
    Joined,
    FallbackLexical,
    Unavailable,
    Disabled,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackSourceSyncGapKind {
    RemoteStale,
    SourcePruned,
    SyncDeferred,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackSourceSyncGap {
    pub source_id: String,
    pub origin_kind: String,
    pub kind: PackSourceSyncGapKind,
    pub lag_seconds: Option<i64>,
    pub last_synced_at_ms: Option<i64>,
    pub recommended_action: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackReadinessSnapshot {
    pub index_generation: Option<String>,
    pub lexical_readiness: PackLexicalReadiness,
    pub semantic_readiness: PackSemanticReadiness,
    pub active_rebuild: bool,
    pub lock_state: Option<String>,
    pub missing_database: bool,
    pub source_sync_gaps: Vec<PackSourceSyncGap>,
    pub recommended_action: Option<String>,
}

impl Default for PackReadinessSnapshot {
    fn default() -> Self {
        Self {
            index_generation: None,
            lexical_readiness: PackLexicalReadiness::Ready,
            semantic_readiness: PackSemanticReadiness::NotReported,
            active_rebuild: false,
            lock_state: None,
            missing_database: false,
            source_sync_gaps: Vec::new(),
            recommended_action: None,
        }
    }
}

/// A prompt verified in the same canonical read transaction as this reply.
/// Session identity remains the candidate's own; these coordinates never
/// replace the reply's citation or make an arbitrary later search hit a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackContextAnchor {
    pub message_index: usize,
    pub content_hash: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PackCandidate {
    pub candidate_id: String,
    pub source_path: String,
    pub source_id: String,
    pub origin_kind: String,
    pub origin_host: Option<String>,
    pub workspace: String,
    pub workspace_original: Option<String>,
    pub agent: String,
    pub line_start: Option<usize>,
    pub line_end: Option<usize>,
    pub conversation_id: Option<i64>,
    /// One-based canonical `messages.idx + 1`, as accepted by --message-index.
    /// Physical source-file coordinates belong only in line_start/line_end.
    pub message_index: Option<usize>,
    pub citation_verified: bool,
    pub content_hash: String,
    pub span_hash: String,
    pub created_at_ms: Option<i64>,
    pub indexed_at_ms: Option<i64>,
    pub match_type: String,
    pub excerpt: String,
    pub role: PackEvidenceRole,
    pub lexical_score: Option<f64>,
    pub semantic_score: Option<f64>,
    pub hybrid_rank: Option<usize>,
    pub matched_terms: Vec<String>,
    pub matched_phrases: Vec<String>,
    pub query_term_count: usize,
    pub query_phrase_count: usize,
    pub source_readiness: PackSourceReadiness,
    pub source_explicitly_requested: bool,
    // Only an in-process canonical read may supply this association. It must
    // neither alter the machine artifact nor be restored from untrusted JSON.
    #[serde(skip)]
    pub answer_context_anchors: Vec<PackContextAnchor>,
    /// Search already masked a credential in this excerpt. The planner cannot
    /// see that in the text, but the pack's privacy report has to say it.
    #[serde(skip)]
    pub credential_masked: bool,
}

impl PackCandidate {
    pub fn from_search_hit(
        hit: &SearchHit,
        query_term_count: usize,
        query_phrase_count: usize,
    ) -> Self {
        // Search navigation uses normalized message ordinals. Physical source
        // lines are assigned only after reading and matching the source record.
        let message_index = hit.line_number.filter(|&line| line != 0);
        let source_id = if hit.source_id.trim().is_empty() {
            "local".to_string()
        } else {
            hit.source_id.trim().to_string()
        };
        let origin_kind = if hit.origin_kind.trim().is_empty() {
            "local".to_string()
        } else {
            hit.origin_kind.trim().to_string()
        };
        let content_hash = format!("{:016x}", hit.content_hash);
        let mut candidate = Self {
            candidate_id: String::new(),
            source_path: hit.source_path.clone(),
            source_id,
            origin_kind,
            origin_host: hit.origin_host.clone(),
            workspace: hit.workspace.clone(),
            workspace_original: hit.workspace_original.clone(),
            agent: hit.agent.clone(),
            line_start: None,
            line_end: None,
            conversation_id: hit.conversation_id,
            message_index,
            citation_verified: false,
            content_hash: content_hash.clone(),
            span_hash: content_hash,
            created_at_ms: hit.created_at,
            indexed_at_ms: None,
            match_type: match_type_robot_name(hit.match_type).to_string(),
            excerpt: if hit.content.is_empty() {
                hit.snippet.clone()
            } else {
                hit.content.clone()
            },
            role: PackEvidenceRole::Unknown,
            lexical_score: Some(hit.score as f64),
            semantic_score: None,
            hybrid_rank: None,
            matched_terms: Vec::new(),
            matched_phrases: Vec::new(),
            query_term_count,
            query_phrase_count,
            source_readiness: PackSourceReadiness::Healthy,
            source_explicitly_requested: false,
            answer_context_anchors: Vec::new(),
            credential_masked: false,
        };
        candidate.candidate_id = evidence_id(&candidate);
        candidate
    }

    fn session_key(&self) -> PackSessionKey {
        PackSessionKey {
            source_id: self.source_id.clone(),
            source_path: self.source_path.clone(),
            agent: self.agent.clone(),
            conversation_id: self.conversation_id,
        }
    }

    fn is_answer_context(&self) -> bool {
        self.match_type == "answer_context"
    }

    fn is_reply_to(&self, prompt: &Self) -> bool {
        let (Some(reply_index), Some(prompt_index)) = (self.message_index, prompt.message_index)
        else {
            return false;
        };
        self.session_key() == prompt.session_key()
            && reply_index > prompt_index
            && ((!self.is_answer_context() && prompt_index.checked_add(1) == Some(reply_index))
                || self.answer_context_anchors.iter().any(|anchor| {
                    anchor.message_index == prompt_index
                        && anchor.content_hash == prompt.content_hash
                }))
    }

    fn verified_line_range(&self) -> Option<(usize, usize)> {
        if !self.citation_verified {
            return None;
        }
        let start = self.line_start?;
        let end = self.line_end.unwrap_or(start);
        (start > 0 && end >= start).then_some((start, end))
    }
}

/// Keep archive identity separate from display redaction. A provider database
/// can hold multiple conversations at one path; unknown conversation IDs must
/// not erase the provider identity we do have.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct PackSessionKey {
    source_id: String,
    source_path: String,
    agent: String,
    conversation_id: Option<i64>,
}

/// Physical-file coordinates are not scoped by archive conversation/provider.
/// Two canonical sessions can cite the same verified bytes in one local file;
/// equal paths on different sources, however, are different files.
#[derive(Debug)]
struct VerifiedPackFileSpan {
    source_id: String,
    source_path: String,
    start: usize,
    end: usize,
}

impl VerifiedPackFileSpan {
    fn from_candidate(candidate: &PackCandidate) -> Option<Self> {
        let (start, end) = candidate.verified_line_range()?;
        Some(Self {
            source_id: candidate.source_id.clone(),
            source_path: candidate.source_path.clone(),
            start,
            end,
        })
    }

    fn overlaps(&self, candidate: &PackCandidate) -> bool {
        candidate.verified_line_range().is_some_and(|(start, end)| {
            self.source_id == candidate.source_id
                && self.source_path == candidate.source_path
                && self.start <= end
                && start <= self.end
        })
    }
}

fn match_type_robot_name(match_type: MatchType) -> &'static str {
    match match_type {
        MatchType::Exact => "exact",
        MatchType::Prefix => "prefix",
        MatchType::Suffix => "suffix",
        MatchType::Substring => "substring",
        MatchType::Wildcard => "wildcard",
        MatchType::ImplicitWildcard => "implicit_wildcard",
        MatchType::SemanticTitle => "semantic_title",
        MatchType::SemanticTitleBody => "semantic_title_body",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PackPlanRequest {
    pub now_ms: i64,
    pub limits: PackPlannerLimits,
    pub freshness_policy: PackFreshnessPolicy,
    pub freshness_window_seconds: i64,
    pub candidates: Vec<PackCandidate>,
    pub explain_selection: bool,
    pub include_skill_content: bool,
}

impl Default for PackPlanRequest {
    fn default() -> Self {
        Self {
            now_ms: 0,
            limits: PackPlannerLimits::default(),
            freshness_policy: PackFreshnessPolicy::PreferRecent,
            freshness_window_seconds: DEFAULT_FRESHNESS_WINDOW_SECONDS,
            candidates: Vec::new(),
            explain_selection: false,
            include_skill_content: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedAnswerPack {
    pub candidate_count: usize,
    pub selected_evidence_count: usize,
    pub selected_session_count: usize,
    pub estimated_tokens: usize,
    pub diagnostics: PackPlannerDiagnostics,
    pub evidence: Vec<PlannedPackEvidence>,
    pub omitted: Vec<OmittedPackCandidate>,
}

impl PlannedAnswerPack {
    /// Make progress toward a measured final-output bound without changing
    /// citation identity. Rendering must be repeated after each reduction:
    /// escaping, handoff text and format overhead affect the actual savings.
    pub(crate) fn reduce_for_output_budget(
        &mut self,
        excess_tokens: usize,
        require_evidence: bool,
    ) -> bool {
        let Some(item) = self.evidence.last_mut() else {
            return false;
        };
        let chars = item.excerpt.chars().count();
        let max_chars = chars
            .saturating_sub(
                excess_tokens
                    .max(1)
                    .saturating_mul(TOKEN_ESTIMATE_CHARS_PER_TOKEN),
            )
            .max(4);
        if max_chars < chars
            && item
                .excerpt
                .chars()
                .take(max_chars - 3)
                .any(|character| !character.is_whitespace())
        {
            let (excerpt, _) = truncate_excerpt(&item.excerpt, max_chars);
            self.estimated_tokens = self.estimated_tokens.saturating_sub(item.estimated_tokens);
            item.excerpt = excerpt;
            item.excerpt_truncated = true;
            item.estimated_tokens = estimated_tokens(&item.excerpt);
            item.selection.token_cost = item.estimated_tokens;
            self.estimated_tokens += item.estimated_tokens;
            return true;
        }
        if require_evidence && self.evidence.len() == 1 {
            return false;
        }
        let Some(item) = self.evidence.pop() else {
            return false;
        };
        self.estimated_tokens = self.estimated_tokens.saturating_sub(item.estimated_tokens);
        self.omitted.push(omitted_candidate(
            &item.candidate,
            PackOmittedReason::TokenBudgetExhausted,
            item.selection,
        ));
        self.selected_evidence_count = self.evidence.len();
        self.selected_session_count = self
            .evidence
            .iter()
            .map(|item| item.candidate.session_key())
            .collect::<HashSet<_>>()
            .len();
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackPlannerDiagnostics {
    pub candidate_fetch_limit: usize,
    pub budget: PackPlannerBudget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackPlannerBudget {
    pub max_tokens: usize,
    pub metadata_tokens: usize,
    pub outline_tokens: usize,
    pub evidence_tokens: usize,
    pub omitted_tokens: usize,
    pub max_output_tokens_with_overflow: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedPackEvidence {
    pub id: String,
    pub rank: usize,
    /// Redacted and truncated output whose exact text was charged to the budget.
    pub excerpt: String,
    pub excerpt_truncated: bool,
    pub estimated_tokens: usize,
    pub candidate: PackCandidate,
    pub selection: PackSelectionScore,
    redactions: Vec<RenderedRedaction>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OmittedPackCandidate {
    pub candidate_id: String,
    pub source_path: String,
    pub line_start: Option<usize>,
    pub agent: String,
    pub reason: PackOmittedReason,
    pub score: f64,
    pub estimated_tokens: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackOmittedReason {
    TokenBudgetExhausted,
    MaxSessionsReached,
    MaxEvidenceReached,
    DuplicateContent,
    SameSessionLowerRank,
    StaleUnderStrictPolicy,
    SourceUnavailable,
    RedactedToEmpty,
    FieldMaskExcluded,
    ContextNotSelected,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PackSelectionScore {
    pub score: f64,
    pub relevance_score: f64,
    pub coverage_score: f64,
    pub freshness_score: f64,
    pub source_diversity_score: f64,
    pub source_authority_score: f64,
    pub role_score: f64,
    pub citation_quality_score: f64,
    pub duplicate_penalty: f64,
    pub token_cost: usize,
    pub selected_reason: PackSelectedReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackSelectedReason {
    DecisionReply,
    HighRelevance,
    FreshEvidence,
    SourceDiversity,
    StrongCitation,
    BudgetFit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackRenderFormat {
    Json,
    CompactJson,
    Jsonl,
    Toon,
    Markdown,
}

impl PackRenderFormat {
    fn label(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::CompactJson => "compact",
            Self::Jsonl => "jsonl",
            Self::Toon => "toon",
            Self::Markdown => "markdown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackRenderRequest {
    /// What the pack's search actually ran, echoed as `_meta.effective`
    /// (2l1b0.68); `None` omits it.
    pub effective: Option<serde_json::Value>,
    pub query_text: String,
    pub normalized_query: String,
    pub generated_at_ms: i64,
    pub elapsed_ms: u64,
    pub budget: BudgetBlock,
    pub request_id: Option<String>,
    pub format: PackRenderFormat,
    pub limits: PackPlannerLimits,
    pub search_mode: String,
    pub fallback_mode: Option<String>,
    /// Why the executor fell back to `fallback_mode`, as a typed reason code
    /// (`SemanticFallbackReason::code`) it observed (GH #507). `None` means no
    /// cause was supplied, not that assets are missing; the renderer flags such
    /// a fallback instead of inventing a cause.
    pub fallback_reason: Option<String>,
    pub semantic_joined: bool,
    pub freshness_policy: PackFreshnessPolicy,
    pub freshness_window_seconds: i64,
    pub redaction_policy: String,
    pub sensitive_output: bool,
    pub explain_selection: bool,
    pub readiness: PackReadinessSnapshot,
}

impl Default for PackRenderRequest {
    fn default() -> Self {
        Self {
            effective: None,
            query_text: String::new(),
            normalized_query: String::new(),
            generated_at_ms: 0,
            elapsed_ms: 0,
            budget: BudgetBlock {
                elapsed_ms: 0,
                budget_ms: 8_000,
                timed_out: false,
                skipped_sections: Vec::new(),
                recommended_next_probe: None,
            },
            request_id: None,
            format: PackRenderFormat::Json,
            limits: PackPlannerLimits::default(),
            search_mode: "hybrid".to_string(),
            fallback_mode: None,
            fallback_reason: None,
            semantic_joined: false,
            freshness_policy: PackFreshnessPolicy::PreferRecent,
            freshness_window_seconds: DEFAULT_FRESHNESS_WINDOW_SECONDS,
            redaction_policy: "strict".to_string(),
            sensitive_output: false,
            explain_selection: false,
            readiness: PackReadinessSnapshot::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackRenderError {
    pub format: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedAnswerPack {
    schema_version: &'static str,
    query: RenderedQuery,
    #[serde(rename = "_meta")]
    meta: RenderedMeta,
    budget: BudgetBlock,
    limits: RenderedLimits,
    realized: RenderedRealized,
    health: RenderedHealth,
    freshness: RenderedFreshness,
    pack: RenderedPack,
    evidence: Vec<RenderedEvidence>,
    omitted: RenderedOmitted,
    privacy: RenderedPrivacy,
    warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedQuery {
    text: String,
    normalized: String,
    filters: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedMeta {
    request_id: Option<String>,
    generated_at_ms: i64,
    elapsed_ms: u64,
    partial: bool,
    format: &'static str,
    warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effective: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedLimits {
    max_tokens: usize,
    estimated_tokens: usize,
    max_sessions: usize,
    max_evidence: usize,
    context_lines: usize,
    max_excerpt_chars: usize,
    field_mask: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedRealized {
    search_mode: String,
    fallback_mode: Option<String>,
    fallback_reason: Option<String>,
    semantic_joined: bool,
    candidate_count: usize,
    selected_evidence_count: usize,
    selected_session_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedHealth {
    healthy: bool,
    recommended_action: Option<String>,
    index_state: &'static str,
    index_generation: Option<String>,
    lexical_readiness: &'static str,
    semantic_state: &'static str,
    active_rebuild: bool,
    lock_state: Option<String>,
    missing_database: bool,
    source_sync_gaps: Vec<RenderedSourceSyncGap>,
    source_readiness: Vec<RenderedSourceReadiness>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedSourceReadiness {
    source_id: String,
    origin_kind: String,
    readiness: &'static str,
    healthy: bool,
    evidence_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedSourceSyncGap {
    source_id: String,
    origin_kind: String,
    kind: &'static str,
    lag_seconds: Option<i64>,
    last_synced_at_ms: Option<i64>,
    recommended_action: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedFreshness {
    policy: &'static str,
    window_seconds: i64,
    newest_evidence_at_ms: Option<i64>,
    oldest_evidence_at_ms: Option<i64>,
    stale_evidence_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedPack {
    title: String,
    answer_outline: Vec<RenderedOutlineItem>,
    source_summary: Vec<RenderedSourceSummary>,
    handoff: Vec<RenderedHandoffItem>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedOutlineItem {
    rank: usize,
    heading: String,
    evidence_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedSourceSummary {
    source_id: String,
    origin_kind: String,
    session_count: usize,
    evidence_count: usize,
    newest_evidence_at_ms: Option<i64>,
    healthy: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedHandoffItem {
    rank: usize,
    kind: &'static str,
    text: String,
    evidence_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedEvidence {
    id: String,
    rank: usize,
    excerpt: String,
    excerpt_truncated: bool,
    estimated_tokens: usize,
    citation: RenderedCitation,
    /// Metadata-only trust/provenance verdict for this evidence item (bead
    /// 5u82n.3). Advisory; mirrors the per-hit `trust` block on `cass search`.
    trust: crate::search::trust_scoring::TrustAssessment,
    selection: RenderedSelection,
    roles: Vec<&'static str>,
    matched_terms: Vec<String>,
    redactions: Vec<RenderedRedaction>,
    #[serde(skip)]
    source_readiness: PackSourceReadiness,
    #[serde(skip)]
    session_key: PackSessionKey,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedCitation {
    source_path: String,
    source_id: String,
    origin_kind: String,
    origin_host: Option<String>,
    workspace: String,
    workspace_original: Option<String>,
    agent: String,
    line_start: Option<usize>,
    line_end: Option<usize>,
    message_index: Option<usize>,
    message_index_base: u8,
    conversation_id: Option<i64>,
    content_hash: String,
    span_hash: String,
    excerpt_sha256: String,
    created_at_ms: Option<i64>,
    indexed_at_ms: Option<i64>,
    freshness_age_seconds: Option<i64>,
    match_type: String,
    verified: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedSelection {
    score: f64,
    token_cost: usize,
    selected_reason: PackSelectedReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    relevance_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    freshness_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_diversity_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_authority_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    role_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    citation_quality_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duplicate_penalty: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct RenderedRedaction {
    kind: String,
    start_char: usize,
    end_char: usize,
    replacement: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedOmitted {
    count: usize,
    items: Vec<OmittedPackCandidate>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RenderedPrivacy {
    redaction_policy: String,
    redaction_applied: bool,
    sensitive_output: bool,
    skill_content_included: bool,
    redaction_counts: BTreeMap<String, usize>,
}

#[derive(Debug, Default)]
struct SourceAccumulator {
    origin_kind: String,
    sessions: BTreeSet<PackSessionKey>,
    evidence_count: usize,
    newest_evidence_at_ms: Option<i64>,
    healthy: bool,
    worst_readiness: PackSourceReadiness,
}

pub fn pack_candidate_fetch_limit(
    limits: &PackPlannerLimits,
) -> Result<usize, PackPlannerLimitError> {
    limits.validate()?;
    Ok(limits
        .max_evidence
        .saturating_mul(8)
        .max(limits.max_sessions.saturating_mul(16))
        .clamp(64, PACK_CANDIDATE_LIMIT_CAP))
}

pub fn pack_planner_budget(
    limits: &PackPlannerLimits,
) -> Result<PackPlannerBudget, PackPlannerLimitError> {
    limits.validate()?;
    Ok(pack_planner_budget_unchecked(limits.max_tokens))
}

/// Build the fixed-size empty plan used after a bounded pack request exhausts
/// its execution budget. This performs no candidate traversal or allocation
/// proportional to `candidate_count`.
pub fn budget_fallback_answer_pack(
    limits: &PackPlannerLimits,
    candidate_count: usize,
) -> Result<PlannedAnswerPack, PackPlannerLimitError> {
    limits.validate()?;
    let diagnostics = PackPlannerDiagnostics {
        candidate_fetch_limit: pack_candidate_fetch_limit(limits)?,
        budget: pack_planner_budget_unchecked(limits.max_tokens),
    };
    Ok(PlannedAnswerPack {
        candidate_count,
        selected_evidence_count: 0,
        selected_session_count: 0,
        estimated_tokens: 0,
        diagnostics,
        evidence: Vec::new(),
        omitted: Vec::new(),
    })
}

fn pack_planner_budget_unchecked(max_tokens: usize) -> PackPlannerBudget {
    let metadata_tokens = percent_tokens(max_tokens, 15);
    let outline_tokens = percent_tokens(max_tokens, 15);
    let evidence_tokens = percent_tokens(max_tokens, 60);
    let omitted_tokens = max_tokens
        .saturating_sub(metadata_tokens)
        .saturating_sub(outline_tokens)
        .saturating_sub(evidence_tokens);
    PackPlannerBudget {
        max_tokens,
        metadata_tokens,
        outline_tokens,
        evidence_tokens,
        omitted_tokens,
        max_output_tokens_with_overflow: max_tokens.saturating_add(max_tokens / 20),
    }
}

fn percent_tokens(max_tokens: usize, percent: usize) -> usize {
    max_tokens.saturating_mul(percent) / 100
}

#[derive(Debug, Clone, Copy)]
struct ScoredCandidate {
    index: usize,
    score: PackSelectionScore,
}

#[derive(Debug, Default)]
struct SelectedState {
    source_ids: HashSet<String>,
    sessions: HashSet<PackSessionKey>,
    span_hashes: HashSet<String>,
    content_hashes: HashSet<String>,
    body_fingerprints: HashSet<blake3::Hash>,
    verified_ranges: Vec<VerifiedPackFileSpan>,
}

pub fn plan_answer_pack(
    mut request: PackPlanRequest,
) -> Result<PlannedAnswerPack, PackPlannerLimitError> {
    request.limits.validate()?;

    // Caller-supplied ordinals or malformed spans are not verified file lines.
    // Clear them before scoring, deduplication, IDs and rendering can mistake
    // them for physical evidence. Preserve canonical message identity/content.
    for candidate in &mut request.candidates {
        if candidate.verified_line_range().is_none() {
            candidate.citation_verified = false;
            candidate.line_start = None;
            candidate.line_end = None;
        }
    }

    let candidate_count = request.candidates.len();
    let diagnostics = PackPlannerDiagnostics {
        candidate_fetch_limit: pack_candidate_fetch_limit(&request.limits)?,
        budget: pack_planner_budget_unchecked(request.limits.max_tokens),
    };
    let lexical_range = ScoreRange::from_values(
        request
            .candidates
            .iter()
            .filter_map(|candidate| finite_score(candidate.lexical_score)),
    );
    let semantic_range = ScoreRange::from_values(
        request
            .candidates
            .iter()
            .filter_map(|candidate| finite_score(candidate.semantic_score)),
    );
    // Search hit hashes can include source path, message ordinal and timestamp.
    // Keep those public citation identities, but also recognize identical full
    // bodies from different sessions. Hash original bytes once: truncation and
    // redaction can make distinct evidence look alike, and code whitespace can
    // be meaningful. Empty bodies remain subject to the normal empty omission.
    let body_fingerprints = request
        .candidates
        .iter()
        .map(|candidate| {
            (!candidate.excerpt.trim().is_empty())
                .then(|| blake3::hash(candidate.excerpt.as_bytes()))
        })
        .collect::<Vec<_>>();
    // Redact before truncation: cutting a credential first can hide its shape
    // from the detector. Budget the actual output, including expanding markers,
    // and prepare it once rather than repeating regex work during selection.
    let prepared_excerpts = request
        .candidates
        .iter()
        .map(|candidate| {
            if !request.include_skill_content
                && crate::export::is_skill_injection(&candidate.excerpt)
            {
                // Reuse the export default unless the operator opted in.
                // Credential redaction still applies to included skills.
                return (String::new(), false, Vec::new());
            }
            let mut redactions = Vec::new();
            let redacted = redact_pack_output_text(&candidate.excerpt, &mut redactions);
            if candidate.credential_masked && !redactions.iter().any(|item| item.kind == "secret") {
                push_full_redaction(
                    &mut redactions,
                    "secret",
                    &candidate.excerpt,
                    REDACTED_VALUE_MARKER,
                );
            }
            let (excerpt, truncated) =
                truncate_excerpt(&redacted, request.limits.max_excerpt_chars);
            (excerpt, truncated, redactions)
        })
        .collect::<Vec<_>>();

    let mut remaining: Vec<usize> = (0..request.candidates.len()).collect();
    let mut selected = Vec::new();
    let mut omitted = Vec::new();
    let mut selected_state = SelectedState::default();
    let mut used_tokens = 0usize;

    while !remaining.is_empty() && selected.len() < request.limits.max_evidence {
        let mut first_slot = Vec::new();
        let mut best: Option<ScoredCandidate> = None;
        let mut next_remaining = Vec::with_capacity(remaining.len());

        for candidate_index in remaining.iter().copied() {
            let candidate = &request.candidates[candidate_index];
            let body_fingerprint = body_fingerprints[candidate_index];
            if let Some(reason) =
                hard_omission_reason(candidate, body_fingerprint, &request, &selected_state)
            {
                let score = score_candidate(
                    candidate,
                    body_fingerprint,
                    &request,
                    &selected_state,
                    lexical_range,
                    semantic_range,
                    0,
                );
                omitted.push(omitted_candidate(candidate, reason, score));
                continue;
            }

            let excerpt = &prepared_excerpts[candidate_index].0;
            if excerpt.trim().is_empty() {
                let score = score_candidate(
                    candidate,
                    body_fingerprint,
                    &request,
                    &selected_state,
                    lexical_range,
                    semantic_range,
                    0,
                );
                omitted.push(omitted_candidate(
                    candidate,
                    PackOmittedReason::RedactedToEmpty,
                    score,
                ));
                continue;
            }

            next_remaining.push(candidate_index);
            let token_cost = estimated_tokens(excerpt);
            let score = score_candidate(
                candidate,
                body_fingerprint,
                &request,
                &selected_state,
                lexical_range,
                semantic_range,
                token_cost,
            );
            let scored = ScoredCandidate {
                index: candidate_index,
                score,
            };
            if selected.is_empty() {
                first_slot.push(scored);
            }

            // Archive follow-ups are not search matches. Only the anchored
            // decision-reply check below may select them; otherwise unrelated
            // turn content could spend spare evidence slots on freshness alone.
            if !candidate.is_answer_context()
                && best.as_ref().is_none_or(|current| {
                    candidate_ordering(
                        &scored,
                        &request.candidates[scored.index],
                        current,
                        &request.candidates[current.index],
                    )
                    .is_lt()
                })
            {
                best = Some(scored);
            }
        }

        let Some(mut best_candidate) = best else {
            remaining = next_remaining;
            break;
        };

        if !first_slot.is_empty()
            && let Some(reply) = preferred_decision_reply(
                best_candidate,
                &first_slot,
                &request.candidates,
                &body_fingerprints,
                &prepared_excerpts,
                diagnostics.budget.evidence_tokens,
            )
        {
            best_candidate = reply;
            best_candidate.score.selected_reason = PackSelectedReason::DecisionReply;
        }
        next_remaining.retain(|candidate_index| *candidate_index != best_candidate.index);
        remaining = next_remaining;
        let candidate = &request.candidates[best_candidate.index];
        let (visible, was_truncated, _) = &prepared_excerpts[best_candidate.index];
        let mut selected_excerpt = visible.clone();
        let mut excerpt_truncated = *was_truncated;

        let remaining_tokens = diagnostics
            .budget
            .evidence_tokens
            .saturating_sub(used_tokens);
        if best_candidate.score.token_cost > remaining_tokens {
            let max_chars = remaining_tokens.saturating_mul(TOKEN_ESTIMATE_CHARS_PER_TOKEN);
            let retained_chars = max_chars.saturating_sub(3);
            // Fit the already-redacted excerpt before dropping relevant
            // evidence. Keep real source text, never just an ellipsis.
            if selected_excerpt
                .chars()
                .take(retained_chars)
                .any(|character| !character.is_whitespace())
            {
                let (excerpt, _) = truncate_excerpt(&selected_excerpt, max_chars);
                best_candidate.score.token_cost = estimated_tokens(&excerpt);
                selected_excerpt = excerpt;
                excerpt_truncated = true;
            }
        }
        if used_tokens.saturating_add(best_candidate.score.token_cost)
            > diagnostics.budget.evidence_tokens
        {
            omitted.push(omitted_candidate(
                candidate,
                PackOmittedReason::TokenBudgetExhausted,
                best_candidate.score,
            ));
            continue;
        }

        let session_key = candidate.session_key();
        if !selected_state.sessions.contains(&session_key)
            && selected_state.sessions.len() >= request.limits.max_sessions
        {
            omitted.push(omitted_candidate(
                candidate,
                PackOmittedReason::MaxSessionsReached,
                best_candidate.score,
            ));
            continue;
        }

        used_tokens = used_tokens.saturating_add(best_candidate.score.token_cost);
        selected_state
            .source_ids
            .insert(candidate.source_id.clone());
        selected_state.sessions.insert(session_key);
        selected_state
            .span_hashes
            .insert(candidate.span_hash.clone());
        selected_state
            .content_hashes
            .insert(candidate.content_hash.clone());
        if let Some(fingerprint) = body_fingerprints[best_candidate.index] {
            selected_state.body_fingerprints.insert(fingerprint);
        }
        if let Some(span) = VerifiedPackFileSpan::from_candidate(candidate) {
            selected_state.verified_ranges.push(span);
        }

        selected.push(PlannedPackEvidence {
            id: evidence_id(candidate),
            rank: selected.len() + 1,
            excerpt: selected_excerpt,
            excerpt_truncated,
            estimated_tokens: best_candidate.score.token_cost,
            candidate: candidate.clone(),
            selection: best_candidate.score,
            redactions: prepared_excerpts[best_candidate.index].2.clone(),
        });
    }

    for candidate_index in remaining {
        let candidate = &request.candidates[candidate_index];
        let score = score_candidate(
            candidate,
            body_fingerprints[candidate_index],
            &request,
            &selected_state,
            lexical_range,
            semantic_range,
            estimated_tokens(&prepared_excerpts[candidate_index].0),
        );
        omitted.push(omitted_candidate(
            candidate,
            if candidate.is_answer_context() {
                PackOmittedReason::ContextNotSelected
            } else {
                PackOmittedReason::MaxEvidenceReached
            },
            score,
        ));
    }

    Ok(PlannedAnswerPack {
        candidate_count,
        selected_evidence_count: selected.len(),
        selected_session_count: selected_state.sessions.len(),
        estimated_tokens: used_tokens,
        diagnostics,
        evidence: selected,
        omitted,
    })
}

/// Verify local Codex and Claude Code citations against their ingestion projections.
/// Unknown formats, remote paths, missing files and ambiguous records keep
/// their archived excerpts, with no invented source coordinates or verification.
/// Called inside the CLI's existing bounded planner worker.
pub(crate) fn verify_pack_source_citations(
    plan: &mut PlannedAnswerPack,
    deadline: std::time::Instant,
) {
    use std::io::Read as _;
    use std::ops::ControlFlow;

    use source_citations::SourceFormat;

    const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
    let mut remaining_bytes = 32 * 1024 * 1024u64;
    let mut by_path: BTreeMap<(String, SourceFormat), Vec<usize>> = BTreeMap::new();
    for (index, item) in plan.evidence.iter_mut().enumerate() {
        let candidate = &mut item.candidate;
        candidate.citation_verified = false;
        candidate.line_start = None;
        candidate.line_end = None;
        candidate.source_readiness = PackSourceReadiness::IncompleteMetadata;
        let Some(format) = SourceFormat::for_agent(&candidate.agent) else {
            continue;
        };
        let path = std::path::Path::new(&candidate.source_path);
        if candidate.source_id == "local"
            && candidate.origin_kind == "local"
            && path.is_absolute()
            && path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
        {
            by_path
                .entry((candidate.source_path.clone(), format))
                .or_default()
                .push(index);
        }
    }
    'source_files: for ((path, format), indices) in by_path {
        if std::time::Instant::now() >= deadline || remaining_bytes == 0 {
            break;
        }
        let Ok(before) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !before.is_file() || before.len() > MAX_FILE_BYTES.min(remaining_bytes) {
            continue;
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            // Do not block if a regular file is replaced by a FIFO, or follow a
            // replacement symlink between the metadata probe and the open.
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let Ok(file) = options.open(&path) else {
            continue;
        };
        let Ok(metadata) = file.metadata() else {
            continue;
        };
        if !metadata.is_file()
            || metadata.file_type().is_symlink()
            || metadata.len() > MAX_FILE_BYTES.min(remaining_bytes)
        {
            continue;
        }
        let Ok(identity) = file.try_clone().and_then(same_file::Handle::from_file) else {
            continue;
        };
        let read_limit = metadata.len().saturating_add(1).min(remaining_bytes);
        let mut bytes = Vec::new();
        let read_result = (&file).take(read_limit).read_to_end(&mut bytes);
        remaining_bytes = remaining_bytes.saturating_sub(bytes.len() as u64);
        if read_result.is_err()
            || bytes.len() as u64 != metadata.len()
            || !file.metadata().is_ok_and(|after| {
                after.len() == metadata.len() && after.modified().ok() == metadata.modified().ok()
            })
        {
            continue;
        }
        let mut matches = vec![(0usize, 0usize, None); indices.len()];
        for (line_index, line) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
            if std::time::Instant::now() >= deadline {
                break 'source_files;
            }
            // Only CR immediately before LF is a line terminator. A final
            // bare CR remains part of the physical span and its digest.
            let line = line
                .strip_suffix(b"\n")
                .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
                .unwrap_or(line);
            let visited = format.visit_line(line, |message| {
                if std::time::Instant::now() >= deadline {
                    return ControlFlow::Break(());
                }
                let mut redacted_content = None;
                for (slot, evidence_index) in matches.iter_mut().zip(&indices) {
                    let candidate = &plan.evidence[*evidence_index].candidate;
                    if !source_citations::role_matches(candidate.role, message.role)
                        || candidate
                            .created_at_ms
                            .is_some_and(|created| message.created_at != Some(created))
                    {
                        continue;
                    }
                    // Compare the full archived message using only the
                    // provider's boundary normalization and ingestion redaction.
                    // Never match the shortened/rendered excerpt. Multiple
                    // messages on one physical line still make a proof ambiguous.
                    let excerpt = format.archived_content(&candidate.excerpt);
                    let same_content = if message.content == excerpt {
                        true
                    } else {
                        let redacted =
                            redacted_content.get_or_insert_with(|| redact_text(message.content));
                        redacted.as_ref() == excerpt
                    };
                    if same_content {
                        slot.0 += 1;
                        slot.1 = line_index + 1;
                        slot.2 = Some(blake3::hash(line));
                    }
                }
                ControlFlow::Continue(())
            });
            if visited.is_break() {
                break 'source_files;
            }
        }
        // Keep the original descriptor alive through projection. The cited
        // path must still name it, and its bytes must not have changed while
        // parsing. Reuse the non-following/nonblocking open for this check.
        if !options
            .open(&path)
            .and_then(same_file::Handle::from_file)
            .is_ok_and(|current| current == identity)
            || !file.metadata().is_ok_and(|after| {
                after.len() == metadata.len() && after.modified().ok() == metadata.modified().ok()
            })
        {
            continue;
        }
        for (evidence_index, (count, line, hash)) in indices.into_iter().zip(matches) {
            if count == 1 {
                let candidate = &mut plan.evidence[evidence_index].candidate;
                candidate.line_start = Some(line);
                candidate.line_end = Some(line);
                candidate.citation_verified = true;
                candidate.source_readiness = PackSourceReadiness::Healthy;
                if let Some(hash) = hash {
                    candidate.span_hash = hash.to_hex().to_string();
                }
            }
        }
    }
    // Verification can replace both physical coordinates and the span hash.
    // Bind IDs to the resulting citation, including unverified deadline exits,
    // before renderers use them in evidence, outlines and handoffs.
    for item in &mut plan.evidence {
        item.id = evidence_id(&item.candidate);
    }
}

fn hard_omission_reason(
    candidate: &PackCandidate,
    body_fingerprint: Option<blake3::Hash>,
    request: &PackPlanRequest,
    selected_state: &SelectedState,
) -> Option<PackOmittedReason> {
    if matches!(candidate.source_readiness, PackSourceReadiness::Unavailable) {
        return Some(PackOmittedReason::SourceUnavailable);
    }
    if is_stale_under_strict_policy(candidate, request) {
        return Some(PackOmittedReason::StaleUnderStrictPolicy);
    }
    if selected_state.span_hashes.contains(&candidate.span_hash)
        || selected_state
            .content_hashes
            .contains(&candidate.content_hash)
        || body_fingerprint
            .is_some_and(|fingerprint| selected_state.body_fingerprints.contains(&fingerprint))
        || selected_state
            .verified_ranges
            .iter()
            .any(|span| span.overlaps(candidate))
    {
        return Some(PackOmittedReason::DuplicateContent);
    }
    None
}

fn is_stale_under_strict_policy(candidate: &PackCandidate, request: &PackPlanRequest) -> bool {
    if !matches!(request.freshness_policy, PackFreshnessPolicy::Strict) {
        return false;
    }
    let Some(created_at_ms) = candidate.created_at_ms else {
        return true;
    };
    let max_age_ms = request.freshness_window_seconds.saturating_mul(1_000);
    request.now_ms.saturating_sub(created_at_ms) > max_age_ms
}

fn score_candidate(
    candidate: &PackCandidate,
    body_fingerprint: Option<blake3::Hash>,
    request: &PackPlanRequest,
    selected_state: &SelectedState,
    lexical_range: ScoreRange,
    semantic_range: ScoreRange,
    token_cost: usize,
) -> PackSelectionScore {
    let relevance_score = relevance_score(candidate, lexical_range, semantic_range);
    let coverage_score = coverage_score(candidate);
    let freshness_score = freshness_score(candidate, request);
    let source_diversity_score = source_diversity_score(candidate, selected_state);
    let source_authority_score = source_authority_score(candidate);
    let role_score = role_score(candidate.role);
    let citation_quality_score = citation_quality_score(candidate);
    let duplicate_penalty = duplicate_penalty(candidate, body_fingerprint, selected_state);
    let score = 0.35 * relevance_score
        + 0.20 * coverage_score
        + 0.15 * freshness_score
        + 0.10 * source_diversity_score
        + 0.10 * role_score
        + 0.05 * source_authority_score
        + 0.05 * citation_quality_score
        - duplicate_penalty;

    PackSelectionScore {
        score,
        relevance_score,
        coverage_score,
        freshness_score,
        source_diversity_score,
        source_authority_score,
        role_score,
        citation_quality_score,
        duplicate_penalty,
        token_cost,
        selected_reason: selected_reason(
            relevance_score,
            freshness_score,
            source_diversity_score,
            citation_quality_score,
        ),
    }
}

#[derive(Debug, Clone, Copy)]
struct ScoreRange {
    min: f64,
    max: f64,
    has_value: bool,
}

impl ScoreRange {
    fn from_values(values: impl Iterator<Item = f64>) -> Self {
        let mut range = Self {
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            has_value: false,
        };
        for value in values {
            range.has_value = true;
            range.min = range.min.min(value);
            range.max = range.max.max(value);
        }
        range
    }

    fn normalize(self, value: Option<f64>) -> f64 {
        let Some(value) = finite_score(value) else {
            return 0.0;
        };
        if !self.has_value {
            return 0.0;
        }
        if (self.max - self.min).abs() < f64::EPSILON {
            return if value > 0.0 { 1.0 } else { 0.0 };
        }
        ((value - self.min) / (self.max - self.min)).clamp(0.0, 1.0)
    }
}

fn finite_score(score: Option<f64>) -> Option<f64> {
    score.filter(|value| value.is_finite())
}

fn relevance_score(
    candidate: &PackCandidate,
    lexical_range: ScoreRange,
    semantic_range: ScoreRange,
) -> f64 {
    let lexical = lexical_range.normalize(candidate.lexical_score);
    let semantic = semantic_range.normalize(candidate.semantic_score);
    let hybrid = candidate
        .hybrid_rank
        .map(|rank| 1.0 / rank.max(1) as f64)
        .unwrap_or(0.0);
    lexical.max(semantic).max(hybrid).clamp(0.0, 1.0)
}

fn coverage_score(candidate: &PackCandidate) -> f64 {
    let denominator = candidate
        .query_term_count
        .saturating_add(candidate.query_phrase_count.saturating_mul(2));
    if denominator == 0 {
        return 0.0;
    }
    let numerator = candidate
        .matched_terms
        .len()
        .saturating_add(candidate.matched_phrases.len().saturating_mul(2));
    (numerator as f64 / denominator as f64).clamp(0.0, 1.0)
}

fn freshness_score(candidate: &PackCandidate, request: &PackPlanRequest) -> f64 {
    let Some(created_at_ms) = candidate.created_at_ms else {
        return match request.freshness_policy {
            PackFreshnessPolicy::PreferRecent => 0.25,
            PackFreshnessPolicy::Strict => 0.0,
            PackFreshnessPolicy::AllowStale => 1.0,
        };
    };
    let age_ms = request.now_ms.saturating_sub(created_at_ms).max(0);
    let window_ms = request
        .freshness_window_seconds
        .max(1)
        .saturating_mul(1_000);
    if age_ms <= window_ms {
        return 1.0;
    }
    let max_decay_ms = window_ms.saturating_mul(4);
    if age_ms >= max_decay_ms {
        0.0
    } else {
        1.0 - ((age_ms - window_ms) as f64 / (max_decay_ms - window_ms) as f64)
    }
}

fn source_diversity_score(candidate: &PackCandidate, selected_state: &SelectedState) -> f64 {
    let session_key = candidate.session_key();
    if selected_state.sessions.contains(&session_key) {
        0.0
    } else if selected_state.source_ids.contains(&candidate.source_id) {
        0.5
    } else {
        1.0
    }
}

fn source_authority_score(candidate: &PackCandidate) -> f64 {
    match (
        candidate.source_explicitly_requested,
        candidate.origin_kind.as_str(),
        candidate.source_readiness,
    ) {
        (true, _, PackSourceReadiness::Healthy) => 1.0,
        (_, "local", PackSourceReadiness::Healthy) => 1.0,
        (_, _, PackSourceReadiness::Healthy) => 0.9,
        (_, _, PackSourceReadiness::StaleReadable) => 0.6,
        (_, _, PackSourceReadiness::IncompleteMetadata) => 0.4,
        (_, _, PackSourceReadiness::Unavailable) => 0.0,
    }
}

fn role_score(role: PackEvidenceRole) -> f64 {
    match role {
        PackEvidenceRole::AssistantConclusion | PackEvidenceRole::ToolResult => 1.0,
        PackEvidenceRole::UserRequirement => 0.85,
        PackEvidenceRole::ToolCallArgument => 0.65,
        PackEvidenceRole::Unknown => 0.5,
    }
}

fn citation_quality_score(candidate: &PackCandidate) -> f64 {
    let has_path = !candidate.source_path.trim().is_empty();
    let has_source = !candidate.source_id.trim().is_empty();
    let has_agent = !candidate.agent.trim().is_empty();
    let has_line_span = candidate.verified_line_range().is_some();
    if has_path && has_source && has_agent && has_line_span {
        1.0
    } else if has_path && has_source && has_agent {
        0.75
    } else if has_path && has_agent {
        0.5
    } else {
        0.0
    }
}

fn duplicate_penalty(
    candidate: &PackCandidate,
    body_fingerprint: Option<blake3::Hash>,
    selected_state: &SelectedState,
) -> f64 {
    if selected_state.span_hashes.contains(&candidate.span_hash) {
        return 1.0;
    }
    if selected_state
        .content_hashes
        .contains(&candidate.content_hash)
        || body_fingerprint
            .is_some_and(|fingerprint| selected_state.body_fingerprints.contains(&fingerprint))
    {
        return 0.5;
    }
    if selected_state
        .verified_ranges
        .iter()
        .any(|span| span.overlaps(candidate))
    {
        return 0.25;
    }
    0.0
}

fn selected_reason(
    relevance_score: f64,
    freshness_score: f64,
    source_diversity_score: f64,
    citation_quality_score: f64,
) -> PackSelectedReason {
    let scores = [
        (relevance_score, PackSelectedReason::HighRelevance),
        (freshness_score, PackSelectedReason::FreshEvidence),
        (source_diversity_score, PackSelectedReason::SourceDiversity),
        (citation_quality_score, PackSelectedReason::StrongCitation),
        (0.0, PackSelectedReason::BudgetFit),
    ];
    scores
        .into_iter()
        .max_by(|(left, _), (right, _)| left.total_cmp(right))
        .map(|(_, reason)| reason)
        .unwrap_or(PackSelectedReason::BudgetFit)
}

/// Only displace a first-ranked decision question with an on-topic resolution
/// in its canonical turn, or a directly adjacent independent search match.
/// Identical prompts in other sessions may have different replies. Always keep
/// the answer's own identity, score, excerpt and citation.
fn preferred_decision_reply(
    best: ScoredCandidate,
    eligible: &[ScoredCandidate],
    candidates: &[PackCandidate],
    fingerprints: &[Option<blake3::Hash>],
    excerpts: &[(String, bool, Vec<RenderedRedaction>)],
    evidence_tokens: usize,
) -> Option<ScoredCandidate> {
    let question = excerpts[best.index].0.trim_end();
    if !matches!(
        candidates[best.index].role,
        PackEvidenceRole::UserRequirement | PackEvidenceRole::Unknown
    ) || !question.ends_with('?')
    {
        return None;
    }
    let question = question.to_lowercase();
    let words = || question.split(|ch: char| !ch.is_alphanumeric());
    let decision_words = [
        "choose", "chose", "decide", "decided", "decision", "agree", "agreed", "settle", "settled",
        "pick", "picked", "select", "selected",
    ];
    if !words().any(|word| decision_words.contains(&word)) {
        return None;
    }
    let stop_words = [
        "a", "an", "the", "we", "our", "you", "i", "they", "what", "which", "how", "why", "when",
        "did", "do", "was", "were", "is", "are", "have", "has", "had", "should", "would", "about",
        "on", "for", "of", "in", "with", "to", "and", "or",
    ];
    let topics: HashSet<_> = words()
        .filter(|word| {
            !word.is_empty() && !stop_words.contains(word) && !decision_words.contains(word)
        })
        .collect();
    if topics.is_empty() {
        return None;
    }
    let fingerprint = fingerprints[best.index]?;
    let prompts: Vec<_> = eligible
        .iter()
        .filter_map(|scored| {
            let prompt = &candidates[scored.index];
            if prompt.is_answer_context()
                || fingerprints[scored.index] != Some(fingerprint)
                || prompt.conversation_id.is_none()
                || !matches!(
                    prompt.role,
                    PackEvidenceRole::UserRequirement | PackEvidenceRole::Unknown
                )
            {
                return None;
            }
            prompt.message_index?;
            Some(prompt)
        })
        .collect();

    let ranks_ahead = |new: ScoredCandidate, old: Option<ScoredCandidate>| {
        old.is_none_or(|old| {
            candidate_ordering(&new, &candidates[new.index], &old, &candidates[old.index]).is_lt()
        })
    };
    let mut latest_replies = vec![None; prompts.len()];
    for &scored in eligible {
        let candidate = &candidates[scored.index];
        if !matches!(
            candidate.role,
            PackEvidenceRole::AssistantConclusion | PackEvidenceRole::Unknown
        ) {
            continue;
        }
        for (prompt, latest) in prompts.iter().zip(&mut latest_replies) {
            // Find the latest associated assistant reply before testing its
            // conclusion or budget. A later deferral or oversized reply must
            // not revive an earlier choice from this same prompt occurrence.
            if candidate.is_reply_to(prompt)
                && latest.is_none_or(|old: ScoredCandidate| {
                    candidate.message_index > candidates[old.index].message_index
                        || (candidate.message_index == candidates[old.index].message_index
                            && ranks_ahead(scored, Some(old)))
                })
            {
                *latest = Some(scored);
            }
        }
    }

    let mut own_reply = None;
    let mut alternative = None;
    let mut conflicting_alternatives = false;
    for scored in latest_replies.into_iter().flatten() {
        let candidate = &candidates[scored.index];
        if scored.score.token_cost > evidence_tokens
            || !states_decision_on(&excerpts[scored.index].0, &topics)
        {
            continue;
        }
        // A repeated question in the same conversation can also have a different answer.
        if candidate.is_reply_to(&candidates[best.index]) {
            if ranks_ahead(scored, own_reply) {
                own_reply = Some(scored);
            }
        } else {
            if alternative.is_some_and(|old: ScoredCandidate| {
                fingerprints[old.index] != fingerprints[scored.index]
            }) {
                conflicting_alternatives = true;
            }
            if ranks_ahead(scored, alternative) {
                alternative = Some(scored);
            }
        }
    }
    own_reply.or(alternative.filter(|_| !conflicting_alternatives))
}

fn states_decision_on(excerpt: &str, topics: &HashSet<&str>) -> bool {
    let text = excerpt.trim().to_lowercase();
    let prefixes = [
        "we chose ",
        "we selected ",
        "we decided ",
        "we agreed on ",
        "we settled on ",
        "we went with ",
        "the team chose ",
        "the decision was ",
        "decision: ",
    ];
    let Some(outcome) = prefixes
        .iter()
        .find_map(|prefix| text.strip_prefix(*prefix))
    else {
        return false;
    };
    let outcome = outcome.strip_prefix("on ").unwrap_or(outcome).trim_start();
    let words = || {
        outcome
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|w| !w.is_empty())
    };
    let mut opening = words();
    let Some(first) = opening.next() else {
        return false;
    };
    // A decision to investigate or defer does not resolve the original choice.
    // For infinitives accept concrete actions, leaving ambiguous prose to the
    // ordinary evidence ranking.
    if outcome.ends_with('?')
        || matches!(
            first,
            "no" | "not" | "nothing" | "undecided" | "pending" | "tbd"
        )
        || (first == "to"
            && !matches!(
                opening.next(),
                Some(
                    "use"
                        | "adopt"
                        | "keep"
                        | "retain"
                        | "switch"
                        | "replace"
                        | "remove"
                        | "enable"
                        | "disable"
                        | "implement"
                        | "ship"
                        | "store"
                        | "encode"
                        | "write"
                )
            ))
    {
        return false;
    }
    let outcome_words: HashSet<_> = words().collect();
    topics.intersection(&outcome_words).take(2).count() >= topics.len().min(2)
}

fn candidate_ordering(
    left: &ScoredCandidate,
    left_candidate: &PackCandidate,
    right: &ScoredCandidate,
    right_candidate: &PackCandidate,
) -> Ordering {
    right
        .score
        .score
        .total_cmp(&left.score.score)
        .then_with(|| {
            right
                .score
                .relevance_score
                .total_cmp(&left.score.relevance_score)
        })
        .then_with(|| {
            compare_newer_first(left_candidate.created_at_ms, right_candidate.created_at_ms)
        })
        .then_with(|| left_candidate.source_id.cmp(&right_candidate.source_id))
        .then_with(|| left_candidate.source_path.cmp(&right_candidate.source_path))
        .then_with(|| {
            match (
                left_candidate.conversation_id,
                right_candidate.conversation_id,
            ) {
                (Some(left), Some(right)) => left.cmp(&right),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            }
        })
        .then_with(|| left_candidate.agent.cmp(&right_candidate.agent))
        .then_with(|| {
            compare_optional_usize_low_first(
                left_candidate.message_index,
                right_candidate.message_index,
            )
        })
        .then_with(|| {
            compare_optional_usize_low_first(left_candidate.line_start, right_candidate.line_start)
        })
        .then_with(|| {
            left_candidate
                .content_hash
                .cmp(&right_candidate.content_hash)
        })
}

fn compare_newer_first(left: Option<i64>, right: Option<i64>) -> Ordering {
    match (left, right) {
        (Some(left), Some(right)) => right.cmp(&left),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn compare_optional_usize_low_first(left: Option<usize>, right: Option<usize>) -> Ordering {
    match (left, right) {
        (Some(left), Some(right)) => left.cmp(&right),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn omitted_candidate(
    candidate: &PackCandidate,
    reason: PackOmittedReason,
    score: PackSelectionScore,
) -> OmittedPackCandidate {
    OmittedPackCandidate {
        candidate_id: candidate.candidate_id.clone(),
        source_path: candidate.source_path.clone(),
        line_start: candidate.line_start,
        agent: candidate.agent.clone(),
        reason,
        score: score.score,
        estimated_tokens: score.token_cost,
    }
}

fn truncate_excerpt(excerpt: &str, max_chars: usize) -> (String, bool) {
    if excerpt.chars().count() <= max_chars {
        return (excerpt.to_string(), false);
    }
    let keep_chars = max_chars.saturating_sub(3);
    let mut out: String = excerpt.chars().take(keep_chars).collect();
    out.push_str("...");
    (out, true)
}

fn estimated_tokens(text: &str) -> usize {
    text.chars()
        .count()
        .div_ceil(TOKEN_ESTIMATE_CHARS_PER_TOKEN)
}

fn evidence_id(candidate: &PackCandidate) -> String {
    // Pathnames alone are not session identities: provider databases contain
    // many conversations at one path. Length-prefix strings so embedded
    // newlines/colons cannot move data into a neighboring identity component.
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"cass.pack.evidence.v2\0");
    for text in [
        &candidate.source_id,
        &candidate.source_path,
        &candidate.agent,
        &candidate.content_hash,
    ] {
        hasher.update(&(text.len() as u64).to_le_bytes());
        hasher.update(text.as_bytes());
    }
    match candidate.conversation_id {
        Some(id) => {
            hasher.update(&[1]);
            hasher.update(&id.to_le_bytes());
        }
        None => {
            hasher.update(&[0]);
        }
    }
    for coordinate in [
        candidate.message_index,
        candidate.line_start,
        candidate.line_end,
    ] {
        match coordinate {
            Some(number) => {
                hasher.update(&[1]);
                hasher.update(&(number as u64).to_le_bytes());
            }
            None => {
                hasher.update(&[0]);
            }
        }
    }
    hasher.update(&(candidate.span_hash.len() as u64).to_le_bytes());
    hasher.update(candidate.span_hash.as_bytes());
    let hash = hasher.finalize();
    encoded_evidence_id(hash.as_bytes())
}

fn encoded_evidence_id(hash: &[u8; 32]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut id = String::with_capacity(55);
    id.push_str("ev_");
    // RFC 4648 base32, without '=' padding: the digest is always 256 bits.
    // Keep the entire hash, including its final bit in the last character.
    for chunk in hash.chunks(5) {
        let mut block = [0u8; 8];
        block[3..3 + chunk.len()].copy_from_slice(chunk);
        let word = u64::from_be_bytes(block);
        for shift in (0..chunk.len() * 8).step_by(5) {
            let digit = ((word >> (35 - shift)) & 31) as usize;
            id.push(char::from(ALPHABET[digit]));
        }
    }
    id
}

pub fn render_answer_pack(
    plan: &PlannedAnswerPack,
    request: &PackRenderRequest,
) -> Result<String, PackRenderError> {
    let envelope = rendered_answer_pack(plan, request);
    match request.format {
        PackRenderFormat::Json => {
            serde_json::to_string_pretty(&envelope).map_err(|err| render_error(request, err))
        }
        PackRenderFormat::CompactJson => {
            serde_json::to_string(&envelope).map_err(|err| render_error(request, err))
        }
        PackRenderFormat::Jsonl => render_answer_pack_jsonl(&envelope, request),
        PackRenderFormat::Toon => {
            let value =
                serde_json::to_value(&envelope).map_err(|err| render_error(request, err))?;
            Ok(toon::encode(value, Some(pack_toon_encode_options())))
        }
        PackRenderFormat::Markdown => Ok(render_answer_pack_markdown(&envelope)),
    }
}

pub fn render_answer_pack_value(
    plan: &PlannedAnswerPack,
    request: &PackRenderRequest,
) -> Result<serde_json::Value, PackRenderError> {
    serde_json::to_value(rendered_answer_pack(plan, request))
        .map_err(|err| render_error(request, err))
}

/// Render without live commit/Bead/release correlation. This is the bounded
/// fallback when advisory trust collection misses the robot deadline.
pub fn render_answer_pack_without_trust_correlation(
    plan: &PlannedAnswerPack,
    request: &PackRenderRequest,
) -> Result<String, PackRenderError> {
    let correlation = crate::search::trust_correlation::CorrelationIndex::default();
    render_answer_pack_with_correlation(plan, request, &correlation)
}

pub(crate) fn render_answer_pack_with_correlation(
    plan: &PlannedAnswerPack,
    request: &PackRenderRequest,
    correlation: &crate::search::trust_correlation::CorrelationIndex,
) -> Result<String, PackRenderError> {
    let envelope = rendered_answer_pack_with_correlation(plan, request, correlation);
    match request.format {
        PackRenderFormat::Json => {
            serde_json::to_string_pretty(&envelope).map_err(|err| render_error(request, err))
        }
        PackRenderFormat::CompactJson => {
            serde_json::to_string(&envelope).map_err(|err| render_error(request, err))
        }
        PackRenderFormat::Jsonl => render_answer_pack_jsonl(&envelope, request),
        PackRenderFormat::Toon => {
            let value =
                serde_json::to_value(&envelope).map_err(|err| render_error(request, err))?;
            Ok(toon::encode(value, Some(pack_toon_encode_options())))
        }
        PackRenderFormat::Markdown => Ok(render_answer_pack_markdown(&envelope)),
    }
}

pub fn render_answer_pack_value_without_trust_correlation(
    plan: &PlannedAnswerPack,
    request: &PackRenderRequest,
) -> Result<serde_json::Value, PackRenderError> {
    let correlation = crate::search::trust_correlation::CorrelationIndex::default();
    render_answer_pack_value_with_correlation(plan, request, &correlation)
}

pub(crate) fn render_answer_pack_value_with_correlation(
    plan: &PlannedAnswerPack,
    request: &PackRenderRequest,
    correlation: &crate::search::trust_correlation::CorrelationIndex,
) -> Result<serde_json::Value, PackRenderError> {
    serde_json::to_value(rendered_answer_pack_with_correlation(
        plan,
        request,
        correlation,
    ))
    .map_err(|err| render_error(request, err))
}

fn render_error(error: &PackRenderRequest, err: serde_json::Error) -> PackRenderError {
    PackRenderError {
        format: error.format.label(),
        message: err.to_string(),
    }
}

fn rendered_answer_pack(
    plan: &PlannedAnswerPack,
    request: &PackRenderRequest,
) -> RenderedAnswerPack {
    // q4pau: build the commit/bead/release correlation index once per pack render
    // (fail-open empty index off-repo); its repo root anchors cwd-relative
    // workspace matching for each evidence item.
    let correlation = crate::search::trust_correlation::build_for_cwd();
    rendered_answer_pack_with_correlation(plan, request, &correlation)
}

fn rendered_answer_pack_with_correlation(
    plan: &PlannedAnswerPack,
    request: &PackRenderRequest,
    correlation: &crate::search::trust_correlation::CorrelationIndex,
) -> RenderedAnswerPack {
    let query_workspace = correlation.project_workspace();
    let mut envelope_redactions = Vec::new();
    let query_text = redact_pack_output_text(&request.query_text, &mut envelope_redactions);
    let query_redacted = query_text != request.query_text;
    let evidence = plan
        .evidence
        .iter()
        .map(|item| {
            let mut rendered =
                rendered_evidence(item, request, correlation, query_workspace.as_deref());
            // Tokenization can separate a credential from its label. The
            // outline also uses these terms, so suppress them before either
            // representation is built.
            if query_redacted {
                rendered.matched_terms.clear();
            }
            rendered
        })
        .collect::<Vec<_>>();
    // Normalization can discard the field name or punctuation that identified
    // a credential. Derive both labels from the protected original in that case.
    let normalized_query = if query_redacted || request.normalized_query.trim().is_empty() {
        query_text.trim().to_owned()
    } else {
        redact_pack_output_text(request.normalized_query.trim(), &mut envelope_redactions)
    };
    let pack_title = if normalized_query.is_empty() {
        "answer pack".to_owned()
    } else {
        normalized_query.clone()
    };
    let source_summary = rendered_source_summary(&evidence);
    let source_readiness = rendered_source_readiness(&evidence);
    let source_sync_gaps = rendered_source_sync_gaps(
        &request.readiness.source_sync_gaps,
        &mut envelope_redactions,
    );
    let stale_evidence_count = stale_evidence_count(&evidence, request);
    let redacted_count = plan
        .omitted
        .iter()
        // ubs:ignore — compares a public omission enum, not secret material.
        .filter(|omitted| omitted.reason == PackOmittedReason::RedactedToEmpty)
        .count();
    let (omitted_items, omitted_redactions) =
        rendered_omitted_items(&plan.omitted, plan.diagnostics.budget.omitted_tokens);
    let semantic_readiness = effective_semantic_readiness(request);
    let health_is_healthy = health_is_healthy(request, &source_readiness);
    // GH #507: the executor's own cause for its fallback, redacted like the
    // rest of the envelope. It is never inferred from which assets exist.
    let fallback_reason = request.fallback_mode.as_ref().and_then(|_| {
        trimmed_optional_string(request.fallback_reason.as_deref())
            .map(|reason| redact_pack_output_text(&reason, &mut envelope_redactions))
    });
    let mut warnings = readiness_warnings(
        request,
        semantic_readiness,
        fallback_reason.as_deref(),
        &source_readiness,
        evidence.is_empty(),
        &mut envelope_redactions,
    );
    let recommended_action = readiness_recommended_action(
        request,
        semantic_readiness,
        fallback_reason.as_deref(),
        health_is_healthy,
    )
    .map(|action| redact_pack_output_text(&action, &mut envelope_redactions));
    let index_generation = request
        .readiness
        .index_generation
        .as_deref()
        .map(|generation| redact_pack_output_text(generation, &mut envelope_redactions));
    let lock_state = request
        .readiness
        .lock_state
        .as_deref()
        .map(|state| redact_pack_output_text(state, &mut envelope_redactions));
    // `_meta.effective` echoes the raw query, its grouping, the database path
    // and the filters, so it is redacted like the rest of the envelope.
    let mut effective = request
        .effective
        .as_ref()
        .map(|value| redact_pack_output_json(value, &mut envelope_redactions));
    // The parser inserts operators between words. A redactor cannot
    // reconstruct a JSON field or a multiline assignment from those words.
    if query_redacted
        && let Some(structure) = effective
            .as_mut()
            .and_then(|value| value.get_mut("query_structure"))
        && !structure.is_null()
    {
        *structure = serde_json::Value::from(REDACTED_VALUE_MARKER);
    }
    let request_id = request
        .request_id
        .as_deref()
        .map(|id| redact_pack_output_text(id, &mut envelope_redactions));
    // A shell-quoted retry may split sensitive arguments. Never offer a
    // command that would replay them or run with substituted scope.
    let mut budget = request.budget.clone();
    if let Some(probe) = &budget.recommended_next_probe
        && (query_redacted
            || effective != request.effective
            || request_id != request.request_id
            || redact_pack_output_text(probe, &mut envelope_redactions) != *probe)
    {
        budget.recommended_next_probe = None;
    }
    let redaction_counts = redaction_counts(
        redacted_count,
        &evidence,
        &omitted_redactions,
        &envelope_redactions,
    );
    let redaction_applied = !redaction_counts.is_empty();
    if redaction_applied {
        warnings.push("privacy_redactions_applied".to_string());
    }

    RenderedAnswerPack {
        schema_version: "cass.pack.v2",
        query: RenderedQuery {
            text: query_text,
            normalized: normalized_query,
            filters: BTreeMap::new(),
        },
        meta: RenderedMeta {
            request_id,
            generated_at_ms: request.generated_at_ms,
            elapsed_ms: request.elapsed_ms,
            partial: request.budget.timed_out || !request.budget.skipped_sections.is_empty(),
            format: request.format.label(),
            warnings: warnings.clone(),
            effective,
        },
        budget,
        limits: RenderedLimits {
            max_tokens: request.limits.max_tokens,
            estimated_tokens: plan.estimated_tokens,
            max_sessions: request.limits.max_sessions,
            max_evidence: request.limits.max_evidence,
            context_lines: request.limits.context_lines,
            max_excerpt_chars: request.limits.max_excerpt_chars,
            field_mask: "standard",
        },
        realized: RenderedRealized {
            search_mode: request.search_mode.clone(),
            fallback_mode: request.fallback_mode.clone(),
            fallback_reason,
            semantic_joined: request.semantic_joined,
            candidate_count: plan.candidate_count,
            selected_evidence_count: plan.selected_evidence_count,
            selected_session_count: plan.selected_session_count,
        },
        health: RenderedHealth {
            healthy: health_is_healthy,
            recommended_action,
            index_state: lexical_readiness_label(request.readiness.lexical_readiness),
            index_generation,
            lexical_readiness: lexical_readiness_label(request.readiness.lexical_readiness),
            semantic_state: semantic_readiness_label(semantic_readiness),
            active_rebuild: request.readiness.active_rebuild,
            lock_state,
            missing_database: request.readiness.missing_database,
            source_sync_gaps,
            source_readiness,
        },
        freshness: RenderedFreshness {
            policy: freshness_policy_label(request.freshness_policy),
            window_seconds: request.freshness_window_seconds,
            newest_evidence_at_ms: evidence
                .iter()
                .filter_map(|item| item.citation.created_at_ms)
                .max(),
            oldest_evidence_at_ms: evidence
                .iter()
                .filter_map(|item| item.citation.created_at_ms)
                .min(),
            stale_evidence_count,
        },
        pack: RenderedPack {
            title: pack_title,
            answer_outline: rendered_outline(&evidence),
            source_summary,
            handoff: rendered_handoff(&evidence),
        },
        evidence,
        omitted: RenderedOmitted {
            count: plan.omitted.len(),
            items: omitted_items,
        },
        privacy: RenderedPrivacy {
            redaction_policy: request.redaction_policy.clone(),
            redaction_applied,
            sensitive_output: request.sensitive_output,
            skill_content_included: plan
                .evidence
                .iter()
                .any(|item| crate::export::is_skill_injection(&item.candidate.excerpt)),
            redaction_counts,
        },
        warnings,
    }
}

fn health_is_healthy(
    request: &PackRenderRequest,
    source_readiness: &[RenderedSourceReadiness],
) -> bool {
    matches!(
        request.readiness.lexical_readiness,
        PackLexicalReadiness::Ready
    ) && !request.readiness.active_rebuild
        && !request.readiness.missing_database
        && request.readiness.lock_state.is_none()
        && request.readiness.source_sync_gaps.is_empty()
        && source_readiness.iter().all(|source| source.healthy)
}

fn readiness_warnings(
    request: &PackRenderRequest,
    semantic_readiness: PackSemanticReadiness,
    fallback_reason: Option<&str>,
    source_readiness: &[RenderedSourceReadiness],
    no_evidence: bool,
    redactions: &mut Vec<RenderedRedaction>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    if no_evidence {
        warnings.push("no_evidence_found".to_string());
    }
    if request
        .effective
        .as_ref()
        .and_then(|effective| effective.get("answer_context"))
        .and_then(serde_json::Value::as_str)
        == Some("unavailable")
    {
        warnings.push("answer_context_unavailable".to_string());
    }
    match request.readiness.lexical_readiness {
        PackLexicalReadiness::Ready => {}
        PackLexicalReadiness::Stale => warnings.push("lexical_index_stale".to_string()),
        PackLexicalReadiness::Missing => warnings.push("lexical_index_missing".to_string()),
        PackLexicalReadiness::Rebuilding => warnings.push("lexical_index_rebuilding".to_string()),
        PackLexicalReadiness::Unknown => warnings.push("lexical_index_unknown".to_string()),
    }
    match semantic_readiness {
        PackSemanticReadiness::FallbackLexical => {
            warnings.push("semantic_fallback_lexical".to_string());
            // A fallback the executor did not explain stays visible as such.
            if fallback_reason.is_none() {
                warnings.push("semantic_fallback_reason_unreported".to_string());
            }
        }
        PackSemanticReadiness::Unavailable => {
            warnings.push("semantic_unavailable_lexical_fallback".to_string());
        }
        PackSemanticReadiness::Disabled => warnings.push("semantic_disabled".to_string()),
        PackSemanticReadiness::Joined | PackSemanticReadiness::NotReported => {}
    }
    if request.readiness.active_rebuild {
        warnings.push("active_rebuild".to_string());
    }
    if request.readiness.lock_state.is_some() {
        warnings.push("index_lock_active".to_string());
    }
    if request.readiness.missing_database {
        warnings.push("missing_database".to_string());
    }
    for gap in &request.readiness.source_sync_gaps {
        let source_id = redacted_source_label(&gap.source_id, &gap.origin_kind, redactions);
        warnings.push(format!(
            "source_sync_gap:{}:{}",
            source_id,
            source_sync_gap_kind_label(gap.kind)
        ));
    }
    for source in source_readiness.iter().filter(|source| !source.healthy) {
        warnings.push(format!(
            "source_readiness:{}:{}",
            source.source_id, source.readiness
        ));
    }
    warnings
}

fn readiness_recommended_action(
    request: &PackRenderRequest,
    semantic_readiness: PackSemanticReadiness,
    fallback_reason: Option<&str>,
    health_is_healthy: bool,
) -> Option<String> {
    if let Some(action) = trimmed_optional_string(request.readiness.recommended_action.as_deref()) {
        return Some(action);
    }
    if request.readiness.missing_database {
        return Some("run cass index --full".to_string());
    }
    match request.readiness.lexical_readiness {
        PackLexicalReadiness::Ready => {}
        PackLexicalReadiness::Stale => {
            return Some("refresh lexical index with cass index --full".to_string());
        }
        PackLexicalReadiness::Missing => {
            return Some("build lexical index with cass index --full".to_string());
        }
        PackLexicalReadiness::Rebuilding => {
            return Some("wait for active rebuild or inspect cass status --json".to_string());
        }
        PackLexicalReadiness::Unknown => {
            return Some("inspect cass health --json".to_string());
        }
    }
    if request.readiness.active_rebuild {
        return Some("wait for active rebuild or inspect cass status --json".to_string());
    }
    if request.readiness.lock_state.is_some() {
        return Some("inspect cass status --json for active locks".to_string());
    }
    if !request.readiness.source_sync_gaps.is_empty() {
        return Some("inspect cass sources sync --json and source status".to_string());
    }
    if !health_is_healthy {
        return Some("inspect cass health --json and source sync status".to_string());
    }
    if matches!(
        semantic_readiness,
        PackSemanticReadiness::FallbackLexical | PackSemanticReadiness::Unavailable
    ) {
        // Pack's own lexical evidence selection is not an asset problem, so a
        // model install would not change it (GH #507).
        if fallback_reason == Some("pack_enrichment_unavailable") {
            return Some(
                "continue with lexical evidence; pack selects evidence lexically, and cass search --mode hybrid ranks with semantics".to_string(),
            );
        }
        return Some(
            "continue with lexical evidence or install semantic model explicitly".to_string(),
        );
    }
    None
}

fn trimmed_optional_string(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn redact_pack_output_text(input: &str, redactions: &mut Vec<RenderedRedaction>) -> String {
    let encrypted_redacted = ENCRYPTED_PAYLOAD_RE
        .replace_all(input, |_: &Captures<'_>| REDACTED_ENCRYPTED_PAYLOAD_MARKER);
    if matches!(encrypted_redacted, Cow::Owned(_)) {
        push_full_redaction(
            redactions,
            "encrypted_payload",
            input,
            REDACTED_ENCRYPTED_PAYLOAD_MARKER,
        );
    }

    let mut output = redact_archived_content(&encrypted_redacted);
    if output != encrypted_redacted.as_ref() {
        push_full_redaction(
            redactions,
            "secret",
            &encrypted_redacted,
            REDACTED_VALUE_MARKER,
        );
    }

    let host_redacted =
        PRIVATE_HOST_LABEL_RE.replace_all(&output, |_: &Captures<'_>| REDACTED_REMOTE_HOST_MARKER);
    if let Cow::Owned(redacted) = host_redacted {
        push_full_redaction(
            redactions,
            "remote_host",
            &output,
            REDACTED_REMOTE_HOST_MARKER,
        );
        output = redacted;
    }

    let path_redacted = PRIVATE_PATH_RE.replace_all(&output, |captures: &Captures<'_>| {
        redacted_private_path_marker(&captures[0])
    });
    if let Cow::Owned(redacted) = path_redacted {
        push_full_redaction(
            redactions,
            "private_path",
            &output,
            &format!("{REDACTED_PATH_PREFIX}/<name>"),
        );
        output = redacted;
    }

    output
}

/// Redacts every string in a JSON value; keys are schema names and are kept.
fn redact_pack_output_json(
    value: &serde_json::Value,
    redactions: &mut Vec<RenderedRedaction>,
) -> serde_json::Value {
    match value {
        serde_json::Value::String(text) => {
            serde_json::Value::String(redact_pack_output_text(text, redactions))
        }
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|item| redact_pack_output_json(item, redactions))
                .collect(),
        ),
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), redact_pack_output_json(item, redactions)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn redacted_source_label(
    source_id: &str,
    origin_kind: &str,
    redactions: &mut Vec<RenderedRedaction>,
) -> String {
    if is_remote_origin(origin_kind) && !source_id.trim().is_empty() {
        push_full_redaction(redactions, "remote_host", source_id, REDACTED_SOURCE_MARKER);
        REDACTED_SOURCE_MARKER.to_string()
    } else {
        redact_pack_output_text(source_id, redactions)
    }
}

fn rendered_origin_host(
    origin_host: Option<&str>,
    redactions: &mut Vec<RenderedRedaction>,
) -> Option<String> {
    let host = origin_host?;
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return Some(String::new());
    }
    push_full_redaction(redactions, "remote_host", host, REDACTED_REMOTE_HOST_MARKER);
    Some(REDACTED_REMOTE_HOST_MARKER.to_string())
}

fn is_remote_origin(origin_kind: &str) -> bool {
    !origin_kind.trim().eq_ignore_ascii_case("local")
}

fn redacted_private_path_marker(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    let components = trimmed
        .split(['/', '\\'])
        .filter(|component| !component.is_empty())
        .collect::<Vec<_>>();
    let basename = match components.as_slice() {
        ["home", _] | ["Users", _] | [_, "Users", _] | ["~"] => "home",
        _ => components
            .last()
            .copied()
            .filter(|component| *component != "~")
            .unwrap_or("path"),
    };
    format!("{REDACTED_PATH_PREFIX}/{basename}")
}

fn push_full_redaction(
    redactions: &mut Vec<RenderedRedaction>,
    kind: &str,
    original: &str,
    replacement: &str,
) {
    if original.is_empty() {
        return;
    }
    redactions.push(RenderedRedaction {
        kind: kind.to_string(),
        start_char: 0,
        end_char: original.chars().count(),
        replacement: replacement.to_string(),
    });
}

/// Map a pack evidence candidate's source story to the trust source-kind. An
/// unavailable source is archive-only (source-unhealthy) for trust purposes;
/// otherwise classify by origin (live local file vs reachable remote mirror).
fn pack_trust_source_kind(
    readiness: PackSourceReadiness,
    origin_kind: &str,
) -> crate::search::trust_scoring::SourceTrustKind {
    use crate::search::trust_scoring::SourceTrustKind;
    if matches!(readiness, PackSourceReadiness::Unavailable) {
        SourceTrustKind::ArchiveOnly
    } else if origin_kind.eq_ignore_ascii_case(crate::sources::provenance::LOCAL_SOURCE_ID) {
        SourceTrustKind::LocalPresent
    } else {
        SourceTrustKind::RemoteMirror
    }
}

/// Map the pack's realized search mode (the requested mode plus any lexical
/// fallback) to the trust [`RealizedMode`](crate::search::trust_scoring::RealizedMode).
fn pack_trust_realized_mode(
    search_mode: &str,
    fallback_mode: Option<&str>,
) -> crate::search::trust_scoring::RealizedMode {
    use crate::search::trust_scoring::RealizedMode;
    if fallback_mode.is_some_and(|mode| mode.eq_ignore_ascii_case("lexical")) {
        return RealizedMode::Lexical;
    }
    match search_mode.to_ascii_lowercase().as_str() {
        "lexical" => RealizedMode::Lexical,
        "semantic" => RealizedMode::Semantic,
        _ => RealizedMode::Hybrid,
    }
}

/// Build the metadata-only trust verdict for one pack evidence item (beads
/// 5u82n.3 + q4pau). Advisory only; the same scoring core that powers the
/// per-hit `cass search` verdict. Recency/source/mode always contribute;
/// `query_workspace` drives a cwd-relative workspace match, and for on-project
/// evidence `correlation` links the excerpt to a closed bead / commit / proof /
/// release when it references a known identifier.
fn pack_trust_assessment(
    candidate: &PackCandidate,
    request: &PackRenderRequest,
    correlation: &crate::search::trust_correlation::CorrelationIndex,
    query_workspace: Option<&str>,
) -> crate::search::trust_scoring::TrustAssessment {
    use crate::search::trust_correlation::{correlate, proof_for, scan_text, workspace_matches};
    use crate::search::trust_scoring::{HitTrustContext, assess_trust, derive_trust_signals};
    let workspace = {
        let ws = candidate.workspace.trim();
        (!ws.is_empty()).then(|| ws.to_string())
    };
    let on_project = match (query_workspace, workspace.as_deref()) {
        (None, _) => None,
        (Some(q), Some(w)) => Some(workspace_matches(q, w)),
        (Some(_), None) => Some(false),
    };
    let mut ctx = HitTrustContext {
        created_at_ms: candidate.created_at_ms,
        now_ms: request.generated_at_ms,
        workspace,
        query_workspace: None,
        source_kind: if candidate.citation_verified {
            pack_trust_source_kind(candidate.source_readiness, &candidate.origin_kind)
        } else {
            crate::search::trust_scoring::SourceTrustKind::ArchiveOnly
        },
        realized_mode: pack_trust_realized_mode(
            &request.search_mode,
            request.fallback_mode.as_deref(),
        ),
        ..HitTrustContext::default()
    };
    if matches!(on_project, Some(true)) {
        let scan = scan_text(&[&candidate.excerpt]);
        let link = correlate(correlation, &scan);
        if !link.is_empty() {
            ctx.outcome = link.outcome;
            ctx.linked_closed_bead = link.linked_closed_bead;
            ctx.linked_lessons = link.linked_lessons;
            if let Some(commit) = link.linked_commit {
                ctx.release_tag = correlation.release_tag_for_commit(&commit);
                ctx.linked_commit = Some(commit);
            }
            ctx.proof = proof_for(
                ctx.outcome,
                ctx.linked_commit.is_some(),
                ctx.release_tag.is_some(),
            );
        }
    }
    let mut signals = derive_trust_signals(&ctx);
    signals.workspace_match = on_project.unwrap_or(true);
    assess_trust(&signals)
}

fn rendered_evidence(
    item: &PlannedPackEvidence,
    request: &PackRenderRequest,
    correlation: &crate::search::trust_correlation::CorrelationIndex,
    query_workspace: Option<&str>,
) -> RenderedEvidence {
    let candidate = &item.candidate;
    let mut redactions = item.redactions.clone();
    // Selection already sanitized and budgeted this text. Secret patterns are
    // not idempotent: another pass can rewrite markers and count events twice.
    let excerpt = item.excerpt.clone();
    let source_id = redacted_source_label(
        &candidate.source_id,
        &candidate.origin_kind,
        &mut redactions,
    );
    let source_path = redact_pack_output_text(&candidate.source_path, &mut redactions);
    let workspace = redact_pack_output_text(&candidate.workspace, &mut redactions);
    let workspace_original = candidate
        .workspace_original
        .as_deref()
        .map(|workspace| redact_pack_output_text(workspace, &mut redactions));
    let origin_host = rendered_origin_host(candidate.origin_host.as_deref(), &mut redactions);
    let citation = RenderedCitation {
        source_path,
        source_id,
        origin_kind: candidate.origin_kind.clone(),
        origin_host,
        workspace,
        workspace_original,
        agent: redact_pack_output_text(&candidate.agent, &mut redactions),
        line_start: candidate.line_start,
        line_end: candidate.line_end,
        message_index: candidate.message_index,
        message_index_base: 1,
        conversation_id: candidate.conversation_id,
        content_hash: candidate.content_hash.clone(),
        span_hash: candidate.span_hash.clone(),
        excerpt_sha256: sha256_hex(&excerpt),
        created_at_ms: candidate.created_at_ms,
        indexed_at_ms: candidate.indexed_at_ms,
        freshness_age_seconds: candidate
            .created_at_ms
            .map(|created| request.generated_at_ms.saturating_sub(created).max(0) / 1_000),
        // An independently ranked reply can also arrive through a verified
        // prompt anchor. Report how this evidence slot was actually chosen.
        match_type: if item.selection.selected_reason == PackSelectedReason::DecisionReply
            && !candidate.answer_context_anchors.is_empty()
        {
            "answer_context".to_string()
        } else {
            candidate.match_type.clone()
        },
        verified: candidate.citation_verified,
    };
    let trust = pack_trust_assessment(candidate, request, correlation, query_workspace);
    RenderedEvidence {
        id: item.id.clone(),
        rank: item.rank,
        excerpt,
        excerpt_truncated: item.excerpt_truncated,
        estimated_tokens: item.estimated_tokens,
        citation,
        trust,
        selection: rendered_selection(item.selection, request.explain_selection),
        roles: rendered_roles(candidate.role),
        matched_terms: candidate
            .matched_terms
            .iter()
            .map(|term| redact_pack_output_text(term, &mut redactions))
            .collect(),
        redactions,
        source_readiness: candidate.source_readiness,
        session_key: candidate.session_key(),
    }
}

fn rendered_selection(selection: PackSelectionScore, explain: bool) -> RenderedSelection {
    RenderedSelection {
        score: selection.score,
        token_cost: selection.token_cost,
        selected_reason: selection.selected_reason,
        relevance_score: explain.then_some(selection.relevance_score),
        coverage_score: explain.then_some(selection.coverage_score),
        freshness_score: explain.then_some(selection.freshness_score),
        source_diversity_score: explain.then_some(selection.source_diversity_score),
        source_authority_score: explain.then_some(selection.source_authority_score),
        role_score: explain.then_some(selection.role_score),
        citation_quality_score: explain.then_some(selection.citation_quality_score),
        duplicate_penalty: explain.then_some(selection.duplicate_penalty),
    }
}

fn rendered_roles(role: PackEvidenceRole) -> Vec<&'static str> {
    if matches!(role, PackEvidenceRole::Unknown) {
        Vec::new()
    } else {
        vec![evidence_role_label(role)]
    }
}

fn rendered_outline(evidence: &[RenderedEvidence]) -> Vec<RenderedOutlineItem> {
    evidence
        .iter()
        .map(|item| RenderedOutlineItem {
            rank: item.rank,
            heading: outline_heading(item),
            evidence_ids: vec![item.id.clone()],
        })
        .collect()
}

fn outline_heading(item: &RenderedEvidence) -> String {
    item.matched_terms
        .first()
        .map(|term| format!("Evidence for {term}"))
        .unwrap_or_else(|| {
            format!(
                "{} evidence from {}",
                item.citation.agent, item.citation.source_id
            )
        })
}

fn rendered_handoff(evidence: &[RenderedEvidence]) -> Vec<RenderedHandoffItem> {
    evidence
        .iter()
        .map(|item| RenderedHandoffItem {
            rank: item.rank,
            kind: handoff_kind(item),
            text: compact_excerpt(&item.excerpt, 220),
            evidence_ids: vec![item.id.clone()],
        })
        .collect()
}

fn handoff_kind(item: &RenderedEvidence) -> &'static str {
    match item.roles.first().copied() {
        Some("assistant_conclusion") => "decision",
        Some("tool_result") => "fact",
        Some("user_requirement") => "next_step",
        Some("tool_call_argument") => "fact",
        _ => "fact",
    }
}

fn rendered_source_summary(evidence: &[RenderedEvidence]) -> Vec<RenderedSourceSummary> {
    let mut sources: BTreeMap<(String, String), SourceAccumulator> = BTreeMap::new();
    for item in evidence {
        let key = (
            item.citation.source_id.clone(),
            item.citation.origin_kind.clone(),
        );
        let entry = sources.entry(key).or_insert_with(|| SourceAccumulator {
            origin_kind: item.citation.origin_kind.clone(),
            healthy: true,
            ..SourceAccumulator::default()
        });
        entry.sessions.insert(item.session_key.clone());
        entry.evidence_count += 1;
        entry.newest_evidence_at_ms =
            newer_timestamp(entry.newest_evidence_at_ms, item.citation.created_at_ms);
        let readiness = item.citation_source_readiness();
        entry.healthy &= matches!(readiness, PackSourceReadiness::Healthy);
        if source_readiness_rank(readiness) > source_readiness_rank(entry.worst_readiness) {
            entry.worst_readiness = readiness;
        }
    }

    sources
        .into_iter()
        .map(|((source_id, _), source)| RenderedSourceSummary {
            source_id,
            origin_kind: source.origin_kind,
            session_count: source.sessions.len(),
            evidence_count: source.evidence_count,
            newest_evidence_at_ms: source.newest_evidence_at_ms,
            healthy: source.healthy,
        })
        .collect()
}

fn rendered_source_readiness(evidence: &[RenderedEvidence]) -> Vec<RenderedSourceReadiness> {
    let mut sources: BTreeMap<(String, String), SourceAccumulator> = BTreeMap::new();
    for item in evidence {
        let key = (
            item.citation.source_id.clone(),
            item.citation.origin_kind.clone(),
        );
        let entry = sources.entry(key).or_insert_with(|| SourceAccumulator {
            origin_kind: item.citation.origin_kind.clone(),
            healthy: true,
            ..SourceAccumulator::default()
        });
        entry.evidence_count += 1;
        let readiness = item.citation_source_readiness();
        entry.healthy &= matches!(readiness, PackSourceReadiness::Healthy);
        if source_readiness_rank(readiness) > source_readiness_rank(entry.worst_readiness) {
            entry.worst_readiness = readiness;
        }
    }

    sources
        .into_iter()
        .map(|((source_id, _), source)| RenderedSourceReadiness {
            source_id,
            origin_kind: source.origin_kind,
            readiness: source_readiness_label(source.worst_readiness),
            healthy: source.healthy,
            evidence_count: source.evidence_count,
        })
        .collect()
}

fn rendered_source_sync_gaps(
    gaps: &[PackSourceSyncGap],
    redactions: &mut Vec<RenderedRedaction>,
) -> Vec<RenderedSourceSyncGap> {
    gaps.iter()
        .map(|gap| RenderedSourceSyncGap {
            source_id: redacted_source_label(&gap.source_id, &gap.origin_kind, redactions),
            origin_kind: gap.origin_kind.clone(),
            kind: source_sync_gap_kind_label(gap.kind),
            lag_seconds: gap.lag_seconds,
            last_synced_at_ms: gap.last_synced_at_ms,
            recommended_action: gap
                .recommended_action
                .as_deref()
                .map(|action| redact_pack_output_text(action, redactions)),
        })
        .collect()
}

fn stale_evidence_count(evidence: &[RenderedEvidence], request: &PackRenderRequest) -> usize {
    evidence
        .iter()
        .filter(|item| evidence_is_stale(item, request))
        .count()
}

fn evidence_is_stale(item: &RenderedEvidence, request: &PackRenderRequest) -> bool {
    let Some(created_at_ms) = item.citation.created_at_ms else {
        return !matches!(request.freshness_policy, PackFreshnessPolicy::AllowStale);
    };
    let window_ms = request
        .freshness_window_seconds
        .max(1)
        .saturating_mul(1_000);
    request.generated_at_ms.saturating_sub(created_at_ms).max(0) > window_ms
}

impl RenderedEvidence {
    fn citation_source_readiness(&self) -> PackSourceReadiness {
        if !self.citation.verified {
            PackSourceReadiness::IncompleteMetadata
        } else {
            self.source_readiness
        }
    }
}

fn newer_timestamp(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (Some(left), None) => Some(left),
        (None, Some(right)) => Some(right),
        (None, None) => None,
    }
}

/// Renders omitted candidates, in plan order, until the planner's omitted
/// share of the budget (`PackPlannerBudget::omitted_tokens`) is spent.
/// `omitted.count` still reports every omission. Without this bound a hybrid
/// query with many near misses listed every one of them (170 items, about
/// 15k tokens, on a 54-session archive) and `--max-tokens 4000` could never be
/// met, because the output-budget loop only trims evidence.
fn rendered_omitted_items(
    omitted: &[OmittedPackCandidate],
    token_budget: usize,
) -> (Vec<OmittedPackCandidate>, Vec<RenderedRedaction>) {
    let mut redactions = Vec::new();
    let mut items = Vec::new();
    let mut spent = 0usize;
    for item in omitted {
        let mut item_redactions = Vec::new();
        let mut rendered = item.clone();
        rendered.candidate_id =
            rendered_omitted_candidate_id(&rendered.candidate_id, &mut item_redactions);
        rendered.source_path = redact_pack_output_text(&rendered.source_path, &mut item_redactions);
        rendered.agent = redact_pack_output_text(&rendered.agent, &mut item_redactions);
        let cost = serde_json::to_string(&rendered)
            .map_or(usize::MAX, |encoded| estimated_tokens(&encoded));
        if spent.saturating_add(cost) > token_budget {
            break;
        }
        spent += cost;
        items.push(rendered);
        redactions.append(&mut item_redactions);
    }
    (items, redactions)
}

fn rendered_omitted_candidate_id(
    candidate_id: &str,
    redactions: &mut Vec<RenderedRedaction>,
) -> String {
    if candidate_id_contains_source_material(candidate_id) {
        let hash = sha256_hex(candidate_id);
        let replacement = format!("omitted_{}", &hash[..16]);
        push_full_redaction(redactions, "candidate_id", candidate_id, &replacement);
        return replacement;
    }
    redact_pack_output_text(candidate_id, redactions)
}

fn candidate_id_contains_source_material(candidate_id: &str) -> bool {
    candidate_id.contains(':')
        || candidate_id.contains('/')
        || candidate_id.contains('\\')
        || candidate_id.contains('~')
}

fn redaction_counts(
    redacted_count: usize,
    evidence: &[RenderedEvidence],
    omitted_redactions: &[RenderedRedaction],
    envelope_redactions: &[RenderedRedaction],
) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    if redacted_count > 0 {
        counts.insert("redacted_to_empty".to_string(), redacted_count);
    }
    for redaction in evidence
        .iter()
        .flat_map(|item| item.redactions.iter())
        .chain(omitted_redactions.iter())
        .chain(envelope_redactions.iter())
    {
        *counts.entry(redaction.kind.clone()).or_default() += 1;
    }
    counts
}

fn render_answer_pack_jsonl(
    envelope: &RenderedAnswerPack,
    request: &PackRenderRequest,
) -> Result<String, PackRenderError> {
    let mut lines = Vec::with_capacity(envelope.evidence.len() + 4);
    lines.push(json_line(
        serde_json::json!({
            "_meta": &envelope.meta,
            "schema_version": envelope.schema_version,
            "budget": &envelope.budget,
        }),
        request,
    )?);
    lines.push(json_line(
        serde_json::json!({ "pack": &envelope.pack }),
        request,
    )?);
    for evidence in &envelope.evidence {
        lines.push(json_line(
            serde_json::json!({ "evidence": evidence }),
            request,
        )?);
    }
    lines.push(json_line(
        serde_json::json!({ "omitted": &envelope.omitted }),
        request,
    )?);
    lines.push(json_line(
        serde_json::json!({ "privacy": &envelope.privacy }),
        request,
    )?);
    Ok(lines.join("\n"))
}

fn json_line(
    value: serde_json::Value,
    request: &PackRenderRequest,
) -> Result<String, PackRenderError> {
    serde_json::to_string(&value).map_err(|err| render_error(request, err))
}

fn render_answer_pack_markdown(envelope: &RenderedAnswerPack) -> String {
    let mut out = String::new();
    out.push_str("# ");
    out.push_str(&markdown_literal_line(&envelope.pack.title));
    if !envelope.warnings.is_empty() {
        out.push_str("\n\n## Warnings\n");
        for warning in &envelope.warnings {
            out.push_str("- ");
            out.push_str(&markdown_literal_line(warning));
            out.push('\n');
        }
    }
    out.push_str("\n## Handoff\n");
    if envelope.pack.handoff.is_empty() {
        out.push_str("- No evidence selected.\n");
    } else {
        for item in &envelope.pack.handoff {
            out.push_str("- ");
            out.push_str(&markdown_literal_line(&item.text));
            out.push_str(" [");
            out.push_str(&item.evidence_ids.join(", "));
            out.push_str("]\n");
        }
    }

    out.push_str("\n## Evidence\n");
    if envelope.evidence.is_empty() {
        out.push_str("- No cited evidence.\n");
    } else {
        for item in &envelope.evidence {
            out.push('[');
            out.push_str(&item.id);
            out.push_str("] ");
            out.push_str(&markdown_literal_line(&item.citation.agent));
            out.push(' ');
            out.push_str(&markdown_literal_line(&item.citation.source_id));
            out.push(' ');
            out.push_str(&markdown_literal_line(&item.citation.source_path));
            if let Some(line_start) = item.citation.line_start {
                out.push(':');
                out.push_str(&line_start.to_string());
                // ubs:ignore — compares public citation line numbers, not secret material.
                if item.citation.line_end != item.citation.line_start
                    && let Some(line_end) = item.citation.line_end
                {
                    out.push('-');
                    out.push_str(&line_end.to_string());
                }
            }
            if let Some(conversation_id) = item.citation.conversation_id {
                out.push_str(&format!(" conversation_id={conversation_id}"));
            }
            if let Some(message_index) = item.citation.message_index {
                out.push_str(&format!(" message_index={message_index} (1-based)"));
            }
            out.push_str("\n\n");
            // Preserve the complete prepared excerpt, including blank lines.
            // A longer fence keeps source fences, links and HTML literal.
            let fence_length = item
                .excerpt
                .split(|character| character != '`')
                .map(str::len)
                .max()
                .unwrap_or(0)
                .saturating_add(1)
                .max(3);
            let fence = "`".repeat(fence_length);
            out.push_str(&fence);
            out.push_str("text\n");
            out.push_str(&item.excerpt);
            if !item.excerpt.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&fence);
            out.push_str("\n\n");
        }
    }

    if envelope.omitted.count > 0 {
        out.push_str("\n## Omitted\n");
        for item in &envelope.omitted.items {
            out.push_str("- ");
            out.push_str(omitted_reason_label(item.reason));
            out.push_str(": ");
            out.push_str(&markdown_literal_line(&item.source_path));
            if let Some(line_start) = item.line_start {
                out.push(':');
                out.push_str(&line_start.to_string());
            }
            out.push('\n');
        }
        let unlisted = envelope
            .omitted
            .count
            .saturating_sub(envelope.omitted.items.len());
        if unlisted > 0 {
            out.push_str(&format!("- and {unlisted} more\n"));
        }
    }
    out
}

fn compact_excerpt(excerpt: &str, max_chars: usize) -> String {
    let line = markdown_line(excerpt);
    if line.chars().count() <= max_chars {
        return line;
    }
    let mut compact = line
        .chars()
        .take(max_chars.saturating_sub(3))
        .collect::<String>();
    compact.push_str("...");
    compact
}

fn markdown_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn markdown_literal_line(text: &str) -> String {
    let mut out = String::new();
    for character in markdown_line(text).chars() {
        if matches!(
            character,
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '!' | '|' | '~' | '&' | '#'
        ) {
            out.push('\\');
        }
        out.push(character);
    }
    out
}

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn pack_toon_encode_options() -> toon::EncodeOptions {
    toon::EncodeOptions {
        indent: None,
        delimiter: None,
        key_folding: Some(toon::options::KeyFoldingMode::Off),
        flatten_depth: None,
        replacer: None,
    }
}

fn freshness_policy_label(policy: PackFreshnessPolicy) -> &'static str {
    match policy {
        PackFreshnessPolicy::PreferRecent => "prefer-recent",
        PackFreshnessPolicy::Strict => "strict",
        PackFreshnessPolicy::AllowStale => "allow-stale",
    }
}

fn evidence_role_label(role: PackEvidenceRole) -> &'static str {
    match role {
        PackEvidenceRole::AssistantConclusion => "assistant_conclusion",
        PackEvidenceRole::ToolResult => "tool_result",
        PackEvidenceRole::UserRequirement => "user_requirement",
        PackEvidenceRole::ToolCallArgument => "tool_call_argument",
        PackEvidenceRole::Unknown => "unknown",
    }
}

fn omitted_reason_label(reason: PackOmittedReason) -> &'static str {
    match reason {
        PackOmittedReason::TokenBudgetExhausted => "token_budget_exhausted",
        PackOmittedReason::MaxSessionsReached => "max_sessions_reached",
        PackOmittedReason::MaxEvidenceReached => "max_evidence_reached",
        PackOmittedReason::DuplicateContent => "duplicate_content",
        PackOmittedReason::SameSessionLowerRank => "same_session_lower_rank",
        PackOmittedReason::StaleUnderStrictPolicy => "stale_under_strict_policy",
        PackOmittedReason::SourceUnavailable => "source_unavailable",
        PackOmittedReason::RedactedToEmpty => "redacted_to_empty",
        PackOmittedReason::FieldMaskExcluded => "field_mask_excluded",
        PackOmittedReason::ContextNotSelected => "context_not_selected",
    }
}

fn source_readiness_rank(readiness: PackSourceReadiness) -> usize {
    match readiness {
        PackSourceReadiness::Healthy => 0,
        PackSourceReadiness::StaleReadable => 1,
        PackSourceReadiness::IncompleteMetadata => 2,
        PackSourceReadiness::Unavailable => 3,
    }
}

fn source_readiness_label(readiness: PackSourceReadiness) -> &'static str {
    match readiness {
        PackSourceReadiness::Healthy => "healthy",
        PackSourceReadiness::StaleReadable => "stale_readable",
        PackSourceReadiness::IncompleteMetadata => "incomplete_metadata",
        PackSourceReadiness::Unavailable => "unavailable",
    }
}

fn lexical_readiness_label(readiness: PackLexicalReadiness) -> &'static str {
    match readiness {
        PackLexicalReadiness::Ready => "ready",
        PackLexicalReadiness::Stale => "stale",
        PackLexicalReadiness::Missing => "missing",
        PackLexicalReadiness::Rebuilding => "rebuilding",
        PackLexicalReadiness::Unknown => "unknown",
    }
}

fn semantic_readiness_label(readiness: PackSemanticReadiness) -> &'static str {
    match readiness {
        PackSemanticReadiness::NotReported => "not_reported",
        PackSemanticReadiness::Joined => "joined",
        PackSemanticReadiness::FallbackLexical => "fallback_lexical",
        PackSemanticReadiness::Unavailable => "unavailable",
        PackSemanticReadiness::Disabled => "disabled",
    }
}

fn source_sync_gap_kind_label(kind: PackSourceSyncGapKind) -> &'static str {
    match kind {
        PackSourceSyncGapKind::RemoteStale => "remote_stale",
        PackSourceSyncGapKind::SourcePruned => "source_pruned",
        PackSourceSyncGapKind::SyncDeferred => "sync_deferred",
        PackSourceSyncGapKind::Unknown => "unknown",
    }
}

fn effective_semantic_readiness(request: &PackRenderRequest) -> PackSemanticReadiness {
    if !matches!(
        request.readiness.semantic_readiness,
        PackSemanticReadiness::NotReported
    ) {
        return request.readiness.semantic_readiness;
    }
    if request.semantic_joined {
        return PackSemanticReadiness::Joined;
    }
    if request
        .fallback_mode
        .as_deref()
        .is_some_and(|mode| mode.eq_ignore_ascii_case("lexical"))
    {
        return PackSemanticReadiness::FallbackLexical;
    }
    PackSemanticReadiness::NotReported
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: &str, source_id: &str, source_path: &str, score: f64) -> PackCandidate {
        PackCandidate {
            candidate_id: id.to_string(),
            source_path: source_path.to_string(),
            source_id: source_id.to_string(),
            // ubs:ignore — compares a public source-kind fixture label, not a secret.
            origin_kind: if source_id == "local" {
                "local".to_string()
            } else {
                "ssh".to_string()
            },
            origin_host: None,
            workspace: "/work".to_string(),
            workspace_original: None,
            agent: "codex".to_string(),
            line_start: Some(10),
            line_end: Some(12),
            conversation_id: None,
            message_index: None,
            citation_verified: true,
            content_hash: format!("{id}_content"),
            span_hash: format!("{id}_span"),
            created_at_ms: Some(1_000_000),
            indexed_at_ms: Some(1_000_000),
            match_type: "exact".to_string(),
            excerpt: format!("Evidence for {id}."),
            role: PackEvidenceRole::AssistantConclusion,
            lexical_score: Some(score),
            semantic_score: None,
            hybrid_rank: None,
            matched_terms: vec!["pack".to_string()],
            matched_phrases: Vec::new(),
            query_term_count: 1,
            query_phrase_count: 0,
            source_readiness: PackSourceReadiness::Healthy,
            source_explicitly_requested: false,
            answer_context_anchors: Vec::new(),
            credential_masked: false,
        }
    }

    fn request(candidates: Vec<PackCandidate>) -> PackPlanRequest {
        PackPlanRequest {
            now_ms: 1_000_000,
            limits: PackPlannerLimits {
                max_tokens: 1_024,
                max_sessions: 8,
                max_evidence: 24,
                context_lines: 3,
                max_excerpt_chars: 80,
            },
            freshness_policy: PackFreshnessPolicy::PreferRecent,
            freshness_window_seconds: 60,
            candidates,
            explain_selection: false,
            include_skill_content: false,
        }
    }

    fn render_request(format: PackRenderFormat) -> PackRenderRequest {
        PackRenderRequest {
            effective: None,
            query_text: "pack handoff".to_string(),
            normalized_query: "pack handoff".to_string(),
            generated_at_ms: 1_060_000,
            elapsed_ms: 7,
            budget: BudgetBlock {
                elapsed_ms: 7,
                budget_ms: 8_000,
                timed_out: false,
                skipped_sections: Vec::new(),
                recommended_next_probe: None,
            },
            request_id: Some("req-1".to_string()),
            format,
            limits: PackPlannerLimits {
                max_tokens: 1_024,
                max_sessions: 8,
                max_evidence: 24,
                context_lines: 3,
                max_excerpt_chars: 80,
            },
            search_mode: "hybrid".to_string(),
            fallback_mode: Some("lexical".to_string()),
            fallback_reason: Some("semantic_absent".to_string()),
            semantic_joined: false,
            freshness_policy: PackFreshnessPolicy::PreferRecent,
            freshness_window_seconds: 60,
            redaction_policy: "strict".to_string(),
            sensitive_output: false,
            explain_selection: false,
            readiness: PackReadinessSnapshot::default(),
        }
    }

    fn timed_out_budget() -> BudgetBlock {
        BudgetBlock {
            elapsed_ms: 125,
            budget_ms: 100,
            timed_out: true,
            skipped_sections: vec![
                "semantic_refinement".to_string(),
                "source_health".to_string(),
            ],
            recommended_next_probe: Some("cass health --json".to_string()),
        }
    }

    #[test]
    fn pack_omits_skill_injections_before_truncation_and_preserves_safe_evidence() {
        let mut safe = candidate("safe", "local", "/work/safe.jsonl", 1.0);
        safe.excerpt = "Ordinary skill design discussion stays useful.".to_string();
        let mut candidates = vec![safe.clone()];
        for (index, marker) in [
            "Base directory for this skill:",
            "<system-reminder>",
            "The following skills are available for use with the Skill tool:",
            "skillInjection: matchedSkills",
            "<!-- skillInjection:",
        ]
        .into_iter()
        .enumerate()
        {
            let mut injected = candidate(
                &format!("skill-{index}"),
                "local",
                &format!("/work/skill-{index}.jsonl"),
                100.0,
            );
            injected.excerpt = format!("PROPRIETARY PLAYBOOK {} {marker}", "界".repeat(120));
            candidates.push(injected);
        }
        let plan = plan_answer_pack(request(candidates.clone())).unwrap();
        assert_eq!(plan.candidate_count, 6);
        assert_eq!(plan.selected_evidence_count, 1);
        assert_eq!(plan.evidence[0].candidate, safe);
        assert_eq!(plan.evidence[0].excerpt, safe.excerpt);
        assert_eq!(plan.omitted.len(), 5);
        let mut omitted_ids = HashSet::new();
        for omitted in &plan.omitted {
            assert_eq!(omitted.reason, PackOmittedReason::RedactedToEmpty);
            assert_eq!(omitted.estimated_tokens, 0);
            assert!(omitted_ids.insert(&omitted.candidate_id));
        }
        let value = render_answer_pack_value_without_trust_correlation(
            &plan,
            &render_request(PackRenderFormat::Json),
        )
        .unwrap();
        assert_eq!(value["privacy"]["redaction_applied"], true);
        assert_eq!(value["privacy"]["skill_content_included"], false);
        assert_eq!(value["privacy"]["redaction_counts"]["redacted_to_empty"], 5);
        assert!(!value.to_string().contains("PROPRIETARY PLAYBOOK"));

        candidates.remove(0);
        let excluded = plan_answer_pack(request(candidates)).unwrap();
        assert!(excluded.evidence.is_empty());
        assert_eq!(excluded.omitted.len(), 5);
        assert_eq!(excluded.estimated_tokens, 0);
    }

    #[test]
    fn pack_skill_opt_in_keeps_credentials_redacted_and_reports_retained_evidence() {
        let credential = "abcdefghijklmnopqrst";
        let mut injected = candidate("skill", "local", "/work/skill.jsonl", 1.0);
        injected.excerpt = format!(
            "Base directory for this skill: /work/playbook\nUseful skill instructions.\nAuthorization: Bearer {credential}"
        );
        let mut plan_request = request(vec![injected]);
        plan_request.limits.max_excerpt_chars = 800;
        let excluded = plan_answer_pack(plan_request.clone()).unwrap();
        assert!(excluded.evidence.is_empty());
        assert_eq!(
            excluded.omitted[0].reason,
            PackOmittedReason::RedactedToEmpty
        );

        plan_request.include_skill_content = true;
        let plan = plan_answer_pack(plan_request).unwrap();
        assert_eq!(plan.selected_evidence_count, 1);
        assert!(plan.omitted.is_empty());
        assert!(
            plan.evidence[0]
                .excerpt
                .contains("Useful skill instructions.")
        );
        assert!(!plan.evidence[0].excerpt.contains(credential));
        assert!(plan.evidence[0].excerpt.contains(REDACTED_VALUE_MARKER));

        let render_request = render_request(PackRenderFormat::Json);
        let value =
            render_answer_pack_value_without_trust_correlation(&plan, &render_request).unwrap();
        assert_eq!(value["privacy"]["skill_content_included"], true);
        assert_eq!(value["privacy"]["redaction_applied"], true);
        assert!(!value.to_string().contains(credential));

        // Rendering is repeated after output-budget trimming. An opt-in alone
        // cannot claim that a fallback or reduced pack still contains skills.
        let empty = budget_fallback_answer_pack(&render_request.limits, 1).unwrap();
        let value =
            render_answer_pack_value_without_trust_correlation(&empty, &render_request).unwrap();
        assert_eq!(value["privacy"]["skill_content_included"], false);
        let ordinary = plan_answer_pack(request(vec![candidate(
            "ordinary",
            "local",
            "/work/ordinary.jsonl",
            1.0,
        )]))
        .unwrap();
        let value =
            render_answer_pack_value_without_trust_correlation(&ordinary, &render_request).unwrap();
        assert_eq!(value["privacy"]["skill_content_included"], false);
    }

    #[test]
    fn from_search_hit_uses_robot_match_type_spelling() {
        let hit = SearchHit {
            title: "session".to_string(),
            snippet: "fallback".to_string(),
            content: "fallback content".to_string(),
            content_hash: 42,
            conversation_id: Some(7),
            score: 3.5,
            source_path: "/s/fallback.jsonl".to_string(),
            agent: "codex".to_string(),
            workspace: "/work".to_string(),
            workspace_original: None,
            created_at: Some(1_000_000),
            line_number: Some(12),
            match_type: MatchType::ImplicitWildcard,
            source_id: "local".to_string(),
            origin_kind: "local".to_string(),
            origin_host: None,
        };

        let candidate = PackCandidate::from_search_hit(&hit, 1, 0);

        assert_eq!(candidate.match_type, "implicit_wildcard");
        assert_eq!(candidate.message_index, Some(12));
        assert_eq!(candidate.line_start, None);
        assert_eq!(candidate.line_end, None);
        assert!(!candidate.citation_verified);
    }

    fn pack_search_hit(content: &str, source_path: &str, hash: u64) -> SearchHit {
        SearchHit {
            title: "Decision lookup".to_string(),
            snippet: content.to_string(),
            content: content.to_string(),
            content_hash: hash,
            conversation_id: Some(1),
            score: 10.0,
            source_path: source_path.to_string(),
            agent: "codex".to_string(),
            workspace: "/work".to_string(),
            workspace_original: None,
            created_at: Some(990_000),
            line_number: Some(1),
            match_type: MatchType::Exact,
            source_id: "local".to_string(),
            origin_kind: "local".to_string(),
            origin_host: None,
        }
    }

    #[test]
    fn repeated_search_hit_bodies_do_not_spend_the_evidence_budget_twice() {
        let question = "What did we decide about the CSV format for Excel?";
        let answer = "We chose UTF-8 with a BOM because the customer opens the CSV in Excel.";
        for answer_in_newer_session in [false, true] {
            let older = pack_search_hit(question, "/s/older.jsonl", 11);
            let mut newer = pack_search_hit(question, "/s/newer.jsonl", 22);
            newer.conversation_id = Some(2);
            newer.created_at = Some(999_000);
            newer.score = 9.0;
            let (mut answered, mut deferred) = if answer_in_newer_session {
                (newer.clone(), older.clone())
            } else {
                (older.clone(), newer.clone())
            };
            answered.content = answer.to_string();
            answered.snippet = answered.content.clone();
            answered.content_hash = 33;
            answered.line_number = Some(2);
            answered.score = 8.0;
            deferred.content = "I'll check and get back to you.".to_string();
            deferred.snippet = deferred.content.clone();
            deferred.content_hash = 44;
            deferred.line_number = Some(2);
            deferred.score = 7.0;
            let candidates = [older, newer, answered, deferred]
                .iter()
                .map(|hit| PackCandidate::from_search_hit(hit, 2, 0))
                .collect::<Vec<_>>();
            assert_ne!(candidates[0].content_hash, candidates[1].content_hash);
            assert_ne!(candidates[0].span_hash, candidates[1].span_hash);
            let expected_answer = candidates[2].clone();
            let question_ids = [
                candidates[0].candidate_id.clone(),
                candidates[1].candidate_id.clone(),
            ];
            for reverse in [false, true] {
                let mut candidates = candidates.clone();
                if reverse {
                    candidates.reverse();
                }
                let mut req = request(candidates);
                req.limits.max_evidence = 1;
                let single = plan_answer_pack(req.clone()).unwrap();
                assert_eq!(single.evidence.len(), 1);
                assert_eq!(single.evidence[0].candidate, expected_answer);
                assert_eq!(
                    single.evidence[0].selection.selected_reason,
                    PackSelectedReason::DecisionReply
                );
                req.limits.max_evidence = 2;
                let plan = plan_answer_pack(req.clone()).unwrap();
                req.limits.max_evidence = 4;
                let full = plan_answer_pack(req).unwrap();
                assert_eq!(full.evidence.len(), 3);
                assert!(full.omitted.iter().any(|omitted| {
                    question_ids.contains(&omitted.candidate_id)
                        && omitted.reason == PackOmittedReason::DuplicateContent
                }));
                assert_eq!(plan.candidate_count, 4);
                assert_eq!(plan.evidence.len(), 2);
                assert_eq!(plan.evidence[0].excerpt, answer);
                assert_eq!(plan.evidence[1].excerpt, question);
                assert_eq!(plan.evidence[0].candidate, expected_answer);
                assert_eq!(plan.evidence[0].id, expected_answer.candidate_id);
                assert_eq!(
                    plan.evidence
                        .iter()
                        .filter(|item| question_ids.contains(&item.candidate.candidate_id))
                        .count(),
                    1
                );
                let rendered = render_answer_pack_value_without_trust_correlation(
                    &plan,
                    &render_request(PackRenderFormat::Json),
                )
                .unwrap();
                assert_eq!(
                    rendered["evidence"][0]["citation"]["content_hash"],
                    expected_answer.content_hash
                );
                assert_eq!(
                    rendered["evidence"][0]["citation"]["span_hash"],
                    expected_answer.span_hash
                );
            }
        }
    }

    #[test]
    fn decision_reply_requires_an_eligible_adjacent_resolution_in_the_same_session() {
        let question = "Which compression codec did we choose for backups?";
        let answer =
            "We selected zstd for the backup compression codec because restore time matters.";
        let mut prompt =
            PackCandidate::from_search_hit(&pack_search_hit(question, "/s/store.db", 10), 2, 0);
        prompt.role = PackEvidenceRole::UserRequirement;
        let mut reply =
            PackCandidate::from_search_hit(&pack_search_hit(answer, "/s/store.db", 11), 2, 0);
        reply.message_index = Some(2);
        reply.lexical_score = Some(2.0);
        let first = |item| {
            let mut req = request(vec![prompt.clone(), item]);
            req.limits.max_evidence = 1;
            plan_answer_pack(req).unwrap().evidence.remove(0)
        };
        assert_eq!(
            first(reply.clone()).selection.selected_reason,
            PackSelectedReason::DecisionReply
        );
        let long_reply = PackCandidate {
            excerpt: format!(
                "We selected {} zstd for the backup compression codec.",
                "option ".repeat(450)
            ),
            ..reply.clone()
        };
        let mut tight = request(vec![prompt.clone(), long_reply]);
        tight.limits.max_evidence = 1;
        tight.limits.max_excerpt_chars = 8_000;
        assert_eq!(
            plan_answer_pack(tight).unwrap().evidence[0].excerpt,
            question
        );

        for changed in [
            PackCandidate { message_index: Some(3), ..reply.clone() },
            PackCandidate { conversation_id: Some(2), ..reply.clone() },
            PackCandidate { source_id: "other-source".into(), ..reply.clone() },
            PackCandidate { role: PackEvidenceRole::ToolCallArgument, ..reply.clone() },
            PackCandidate { source_readiness: PackSourceReadiness::Unavailable, ..reply.clone() },
            PackCandidate { excerpt: "I'll check the backup compression codec and get back to you.".into(), ..reply.clone() },
            PackCandidate { excerpt: "We decided to wait before choosing a backup compression codec.".into(), ..reply.clone() },
            PackCandidate { excerpt: "We agreed on nothing about the backup compression codec.".into(), ..reply.clone() },
            PackCandidate { excerpt: "We chose PostgreSQL for account data.".into(), ..reply.clone() },
            PackCandidate { excerpt: "<system-reminder>We chose zstd for the backup compression codec.</system-reminder>".into(), ..reply },
        ] {
            assert_eq!(first(changed).excerpt, question);
        }
    }

    #[test]
    fn conflicting_resolutions_prefer_the_winning_prompts_own_turn() {
        let question = "Which compression codec did we choose for backups?";
        let mut primary = pack_search_hit(question, "/s/a.jsonl", 1);
        primary.score = 20.0;
        let second = pack_search_hit(question, "/s/b.jsonl", 2);
        let third = pack_search_hit(question, "/s/c.jsonl", 3);
        let answer = |path, hash, text| {
            let mut hit = pack_search_hit(text, path, hash);
            hit.line_number = Some(2);
            hit.score = 1.0;
            hit
        };
        let zstd = "We chose zstd for the backup compression codec.";
        let gzip = "We chose gzip for the backup compression codec.";
        let mut hits = vec![
            primary,
            second,
            third,
            answer("/s/b.jsonl", 4, zstd),
            answer("/s/c.jsonl", 5, gzip),
        ];
        let first = |hits: &[SearchHit]| {
            let mut req = request(
                hits.iter()
                    .map(|hit| PackCandidate::from_search_hit(hit, 2, 0))
                    .collect(),
            );
            req.limits.max_evidence = 1;
            plan_answer_pack(req).unwrap().evidence.remove(0)
        };
        assert_eq!(first(&hits).excerpt, question);
        hits.push(answer("/s/a.jsonl", 6, gzip));
        let winner = first(&hits);
        assert_eq!(winner.excerpt, gzip);
        assert_eq!(winner.candidate.source_path, "/s/a.jsonl");
    }

    #[test]
    fn unranked_answer_context_can_supply_the_canonical_decision_reply() {
        let question = "What did we decide about the CSV format for Excel?";
        let answer = "We chose UTF-8 with a BOM because the customer opens the CSV in Excel.";
        let prompt = PackCandidate::from_search_hit(
            &pack_search_hit(question, "/s/decision.jsonl", 1),
            0,
            1,
        );
        let mut answer_hit = pack_search_hit(answer, "/s/decision.jsonl", 2);
        answer_hit.line_number = Some(2);
        let mut reply = PackCandidate::from_search_hit(&answer_hit, 0, 0);
        reply.match_type = "answer_context".into();
        reply.lexical_score = None;
        reply.semantic_score = None;
        reply.hybrid_rank = None;
        reply.answer_context_anchors.push(PackContextAnchor {
            message_index: prompt.message_index.unwrap(),
            content_hash: prompt.content_hash.clone(),
        });
        let mut unrelated_hit = pack_search_hit("The weather is sunny.", "/s/other.jsonl", 3);
        unrelated_hit.conversation_id = Some(2);
        unrelated_hit.line_number = Some(2);
        let mut unrelated = PackCandidate::from_search_hit(&unrelated_hit, 0, 0);
        unrelated.match_type = "answer_context".into();
        unrelated.lexical_score = None;
        unrelated.created_at_ms = Some(1_000_000);

        for max_evidence in [1, 3] {
            for reverse in [false, true] {
                let mut candidates = vec![prompt.clone(), reply.clone(), unrelated.clone()];
                if reverse {
                    candidates.reverse();
                }
                let mut req = request(candidates);
                req.limits.max_evidence = max_evidence;
                let plan = plan_answer_pack(req).unwrap();
                assert_eq!(plan.candidate_count, 3);
                assert_eq!(plan.evidence[0].candidate, reply);
                assert_eq!(plan.evidence[0].candidate.message_index, Some(2));
                assert_eq!(plan.evidence[0].candidate.role, PackEvidenceRole::Unknown);
                assert_eq!(plan.evidence[0].selection.relevance_score, 0.0);
                assert_eq!(
                    plan.evidence[0].selection.selected_reason,
                    PackSelectedReason::DecisionReply
                );
                assert_eq!(plan.evidence.len(), max_evidence.min(2));
                if max_evidence > 1 {
                    assert_eq!(plan.evidence[1].candidate, prompt);
                }
                assert!(plan.omitted.iter().any(|item| {
                    item.candidate_id == unrelated.candidate_id
                        && item.reason == PackOmittedReason::ContextNotSelected
                }));
            }
        }
    }

    #[test]
    fn canonical_turn_context_selects_the_latest_decision_after_analysis_and_tools() {
        let question = "What did we decide about the CSV format for Excel?";
        let answer = "We chose UTF-8 with a BOM for the CSV format in Excel.";
        let prompt =
            PackCandidate::from_search_hit(&pack_search_hit(question, "/s/turn.jsonl", 1), 0, 1);
        let context = |index, role, body| {
            let mut hit = pack_search_hit(body, "/s/turn.jsonl", index as u64);
            hit.line_number = Some(index);
            let mut candidate = PackCandidate::from_search_hit(&hit, 0, 0);
            candidate.match_type = "answer_context".into();
            candidate.lexical_score = None;
            candidate.role = role;
            candidate.answer_context_anchors.push(PackContextAnchor {
                message_index: 1,
                content_hash: prompt.content_hash.clone(),
            });
            candidate
        };
        for analysis in [
            "I'll check the CSV format expected by Excel.",
            "We chose Latin-1 for the CSV format in Excel.",
        ] {
            let reply = context(4, PackEvidenceRole::Unknown, answer);
            let candidates = vec![
                prompt.clone(),
                context(2, PackEvidenceRole::Unknown, analysis),
                context(
                    3,
                    PackEvidenceRole::ToolResult,
                    "We chose ASCII for the CSV format in Excel.",
                ),
                reply.clone(),
            ];
            for reverse in [false, true] {
                let mut candidates = candidates.clone();
                if reverse {
                    candidates.reverse();
                }
                let mut req = request(candidates);
                req.limits.max_evidence = 1;
                let plan = plan_answer_pack(req).unwrap();
                assert_eq!(plan.evidence.len(), 1);
                assert_eq!(plan.evidence[0].excerpt, answer);
                assert_eq!(plan.evidence[0].candidate, reply);
                assert_eq!(plan.evidence[0].candidate.message_index, Some(4));
                assert_eq!(plan.evidence[0].selection.relevance_score, 0.0);
                assert_eq!(
                    plan.evidence[0].selection.selected_reason,
                    PackSelectedReason::DecisionReply
                );
            }
        }
    }

    #[test]
    fn canonical_turn_context_does_not_revive_a_choice_before_a_later_reply() {
        let question = "Which compression codec did we choose for backups?";
        let prompt = PackCandidate::from_search_hit(
            &pack_search_hit(question, "/s/deferred-turn.jsonl", 1),
            2,
            0,
        );
        let context = |index, role, body| {
            let mut hit = pack_search_hit(body, &prompt.source_path, index as u64);
            hit.line_number = Some(index);
            let mut candidate = PackCandidate::from_search_hit(&hit, 0, 0);
            candidate.match_type = "answer_context".into();
            candidate.lexical_score = None;
            candidate.role = role;
            candidate.answer_context_anchors.push(PackContextAnchor {
                message_index: prompt.message_index.unwrap(),
                content_hash: prompt.content_hash.clone(),
            });
            candidate
        };
        let early = context(
            4,
            PackEvidenceRole::Unknown,
            "We chose gzip for the backup compression codec.",
        );
        let base = vec![
            prompt.clone(),
            context(
                2,
                PackEvidenceRole::Unknown,
                "I'll inspect the backup compression settings.",
            ),
            context(
                3,
                PackEvidenceRole::ToolResult,
                "We chose lz4 for the backup compression codec.",
            ),
            early.clone(),
        ];
        let first = |candidates, max_tokens| {
            let mut req = request(candidates);
            req.limits.max_tokens = max_tokens;
            req.limits.max_evidence = 1;
            req.limits.max_excerpt_chars = 8_000;
            plan_answer_pack(req).unwrap().evidence.remove(0)
        };
        assert_eq!(first(base.clone(), 1_024).candidate, early);

        let oversized = format!(
            "We chose zstd for the backup compression codec. {}",
            "Further explanation. ".repeat(200),
        );
        let evidence_tokens = pack_planner_budget(&request(Vec::new()).limits)
            .unwrap()
            .evidence_tokens;
        assert!(estimated_tokens(&oversized) > evidence_tokens);
        assert!(oversized.chars().count() < 8_000);
        for (case, body) in [
            (
                "deferral",
                "We decided to wait before choosing a backup compression codec.",
            ),
            (
                "nonconclusion",
                "I'll verify the backup compression settings before making a choice.",
            ),
            ("token budget", oversized.as_str()),
        ] {
            let later = context(5, PackEvidenceRole::Unknown, body);
            for reverse in [false, true] {
                let mut candidates = base.clone();
                candidates.push(later.clone());
                if reverse {
                    candidates.reverse();
                }
                let evidence = first(candidates, 1_024);
                assert_eq!(evidence.candidate, prompt, "later reply: {case}");
                assert_ne!(
                    evidence.selection.selected_reason,
                    PackSelectedReason::DecisionReply,
                );
            }
        }
        // The longer latest reply qualifies when the budget actually fits it;
        // the smaller budget must withhold it, never substitute the old choice.
        let later = context(5, PackEvidenceRole::Unknown, &oversized);
        let mut candidates = base;
        candidates.push(later.clone());
        assert_eq!(first(candidates, 2_048).candidate, later);
    }

    #[test]
    fn alternative_turn_revisions_are_resolved_before_cross_turn_conflicts() {
        let question = "Which compression codec did we choose for backups?";
        let mut primary_hit = pack_search_hit(question, "/s/primary.jsonl", 10);
        primary_hit.score = 20.0;
        let primary = PackCandidate::from_search_hit(&primary_hit, 2, 0);
        let mut second_hit = pack_search_hit(question, "/s/shared.db", 20);
        second_hit.conversation_id = Some(2);
        let second = PackCandidate::from_search_hit(&second_hit, 2, 0);
        let mut third_hit = pack_search_hit(question, "/s/shared.db", 30);
        third_hit.conversation_id = Some(3);
        third_hit.score = 9.0;
        let third = PackCandidate::from_search_hit(&third_hit, 2, 0);
        let context = |prompt: &PackCandidate, index, hash, body| {
            let mut hit = pack_search_hit(body, &prompt.source_path, hash);
            hit.conversation_id = prompt.conversation_id;
            hit.line_number = Some(index);
            let mut candidate = PackCandidate::from_search_hit(&hit, 0, 0);
            candidate.match_type = "answer_context".into();
            candidate.lexical_score = None;
            candidate.answer_context_anchors.push(PackContextAnchor {
                message_index: prompt.message_index.unwrap(),
                content_hash: prompt.content_hash.clone(),
            });
            candidate
        };
        let early = context(
            &second,
            2,
            21,
            "We chose gzip for the backup compression codec.",
        );
        let latest = context(
            &second,
            4,
            22,
            "We chose zstd for the backup compression codec.",
        );
        let conflicting = context(
            &third,
            4,
            31,
            "We chose lz4 for the backup compression codec.",
        );
        let first = |candidates| {
            let mut req = request(candidates);
            req.limits.max_evidence = 1;
            plan_answer_pack(req).unwrap().evidence.remove(0)
        };
        for reverse in [false, true] {
            let mut candidates = vec![
                primary.clone(),
                second.clone(),
                early.clone(),
                latest.clone(),
            ];
            if reverse {
                candidates.reverse();
            }
            assert_eq!(first(candidates.clone()).candidate, latest);
            candidates.extend([third.clone(), conflicting.clone()]);
            assert_eq!(first(candidates).candidate, primary);
        }
    }

    #[test]
    fn later_context_requires_the_exact_prompt_and_session_binding() {
        let question = "Which compression codec did we choose for backups?";
        let answer = "We selected zstd for the backup compression codec.";
        let mut prompt =
            PackCandidate::from_search_hit(&pack_search_hit(question, "/s/store.db", 10), 2, 0);
        prompt.role = PackEvidenceRole::UserRequirement;
        let mut hit = pack_search_hit(answer, "/s/store.db", 11);
        hit.line_number = Some(4);
        let mut reply = PackCandidate::from_search_hit(&hit, 0, 0);
        reply.match_type = "answer_context".into();
        reply.lexical_score = None;
        reply.answer_context_anchors.push(PackContextAnchor {
            message_index: 1,
            content_hash: prompt.content_hash.clone(),
        });
        let first = |item| {
            let mut req = request(vec![prompt.clone(), item]);
            req.limits.max_evidence = 1;
            plan_answer_pack(req).unwrap().evidence.remove(0)
        };
        assert_eq!(first(reply.clone()).candidate, reply);

        for changed in [
            PackCandidate {
                answer_context_anchors: Vec::new(),
                ..reply.clone()
            },
            PackCandidate {
                message_index: Some(2),
                answer_context_anchors: Vec::new(),
                ..reply.clone()
            },
            PackCandidate {
                answer_context_anchors: vec![PackContextAnchor {
                    message_index: 2,
                    content_hash: prompt.content_hash.clone(),
                }],
                ..reply.clone()
            },
            PackCandidate {
                answer_context_anchors: vec![PackContextAnchor {
                    message_index: 1,
                    content_hash: "stale".into(),
                }],
                ..reply.clone()
            },
            PackCandidate {
                conversation_id: Some(2),
                ..reply.clone()
            },
            PackCandidate {
                source_id: "other-source".into(),
                ..reply.clone()
            },
            PackCandidate {
                source_path: "/s/other.db".into(),
                ..reply.clone()
            },
            PackCandidate {
                agent: "other-agent".into(),
                ..reply.clone()
            },
            PackCandidate {
                role: PackEvidenceRole::ToolResult,
                ..reply.clone()
            },
            PackCandidate {
                excerpt: "We decided to wait before choosing a backup compression codec.".into(),
                ..reply.clone()
            },
            PackCandidate {
                match_type: "exact".into(),
                lexical_score: Some(1.0),
                answer_context_anchors: Vec::new(),
                ..reply.clone()
            },
        ] {
            assert_eq!(first(changed).candidate, prompt);
        }

        // JSON cannot confer the authority of a canonical archive read, even
        // if it supplies a field with the internal association's spelling.
        let mut serialized = serde_json::to_value(&reply).unwrap();
        assert!(serialized.get("answer_context_anchors").is_none());
        serialized["answer_context_anchors"] = serde_json::json!([{
            "message_index": 1,
            "content_hash": prompt.content_hash.clone(),
        }]);
        let restored: PackCandidate = serde_json::from_value(serialized).unwrap();
        assert!(restored.answer_context_anchors.is_empty());
        assert_eq!(first(restored).candidate, prompt);
    }

    #[test]
    fn answer_context_never_fills_spare_slots_or_anchors_another_reply() {
        let question = "Which compression codec did we choose for backups?";
        let answer = "We selected zstd for the backup compression codec.";
        let prompt = PackCandidate::from_search_hit(
            &pack_search_hit(question, "/s/decision.jsonl", 1),
            2,
            0,
        );
        let mut answer_hit = pack_search_hit(answer, "/s/decision.jsonl", 2);
        answer_hit.line_number = Some(2);
        let mut reply = PackCandidate::from_search_hit(&answer_hit, 0, 0);
        reply.match_type = "answer_context".into();
        reply.lexical_score = None;

        for context in [
            PackCandidate {
                excerpt: "I'll check the backup compression codec and get back to you.".into(),
                ..reply.clone()
            },
            PackCandidate {
                excerpt: "We chose PostgreSQL for account data.".into(),
                ..reply.clone()
            },
            PackCandidate {
                role: PackEvidenceRole::ToolResult,
                ..reply.clone()
            },
            PackCandidate {
                message_index: Some(3),
                ..reply.clone()
            },
            PackCandidate {
                conversation_id: Some(2),
                ..reply.clone()
            },
        ] {
            let plan = plan_answer_pack(request(vec![prompt.clone(), context.clone()])).unwrap();
            assert_eq!(plan.evidence.len(), 1);
            assert_eq!(plan.evidence[0].candidate, prompt);
            assert_eq!(plan.omitted.len(), 1);
            assert_eq!(plan.omitted[0].candidate_id, context.candidate_id);
            assert_eq!(
                plan.omitted[0].reason,
                PackOmittedReason::ContextNotSelected
            );
        }

        // A context row repeating the question is not an independently
        // retrieved anchor for another session's reply.
        let mut repeated_hit = pack_search_hit(question, "/s/other.jsonl", 3);
        repeated_hit.conversation_id = Some(2);
        let mut repeated = PackCandidate::from_search_hit(&repeated_hit, 0, 0);
        repeated.match_type = "answer_context".into();
        repeated.lexical_score = None;
        answer_hit.source_path = repeated_hit.source_path;
        answer_hit.conversation_id = repeated_hit.conversation_id;
        let mut other_reply = PackCandidate::from_search_hit(&answer_hit, 0, 0);
        other_reply.match_type = "answer_context".into();
        other_reply.lexical_score = None;
        let context_only =
            plan_answer_pack(request(vec![repeated.clone(), other_reply.clone()])).unwrap();
        assert!(context_only.evidence.is_empty());
        assert!(
            context_only
                .omitted
                .iter()
                .all(|item| { item.reason == PackOmittedReason::ContextNotSelected })
        );
        let plan = plan_answer_pack(request(vec![prompt.clone(), repeated, other_reply])).unwrap();
        assert_eq!(plan.evidence.len(), 1);
        assert_eq!(plan.evidence[0].candidate, prompt);
    }

    #[test]
    fn body_dedup_does_not_merge_distinct_truncated_redacted_or_indented_text() {
        let cases = [
            (
                format!("{} first conclusion", "x".repeat(100)),
                format!("{} second conclusion", "x".repeat(100)),
                true,
            ),
            (
                format!("Credential sk-{}", "a".repeat(24)),
                format!("Credential sk-{}", "b".repeat(24)),
                true,
            ),
            (
                "if ready:\n    start()\n    finish()".to_string(),
                "if ready:\n    start()\nfinish()".to_string(),
                false,
            ),
        ];
        for (first, second, same_rendered_excerpt) in cases {
            let first = PackCandidate::from_search_hit(
                &pack_search_hit(&first, "/s/first.jsonl", 51),
                1,
                0,
            );
            let second = PackCandidate::from_search_hit(
                &pack_search_hit(&second, "/s/second.jsonl", 52),
                1,
                0,
            );
            let plan = plan_answer_pack(request(vec![first, second])).unwrap();
            assert_eq!(plan.evidence.len(), 2);
            assert!(plan.omitted.is_empty());
            assert_eq!(
                plan.evidence[0].excerpt == plan.evidence[1].excerpt,
                same_rendered_excerpt
            );
            assert!(
                plan.evidence
                    .iter()
                    .all(|item| !item.excerpt.contains("sk-"))
            );
        }
    }

    #[test]
    fn body_dedup_keeps_empty_search_hits_on_the_empty_omission_path() {
        let candidates = ["", " \n\t ", "Useful decision evidence."]
            .into_iter()
            .enumerate()
            .map(|(index, body)| {
                PackCandidate::from_search_hit(
                    &pack_search_hit(body, &format!("/s/{index}.jsonl"), index as u64 + 61),
                    1,
                    0,
                )
            })
            .collect();
        let plan = plan_answer_pack(request(candidates)).unwrap();
        assert_eq!(plan.evidence.len(), 1);
        assert_eq!(plan.evidence[0].excerpt, "Useful decision evidence.");
        assert_eq!(plan.omitted.len(), 2);
        assert!(
            plan.omitted
                .iter()
                .all(|item| item.reason == PackOmittedReason::RedactedToEmpty)
        );
    }

    #[test]
    fn body_dedup_preserves_the_selected_search_hit_source_citation() {
        let temp = tempfile::TempDir::new().unwrap();
        let first_path = temp.path().join("first.jsonl");
        let second_path = temp.path().join("second.jsonl");
        let body = "Repeated question with distinct source records.";
        let record = serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": body}]
            }
        })
        .to_string();
        let source = format!("\n{record}\n");
        std::fs::write(&first_path, &source).unwrap();
        std::fs::write(&second_path, &source).unwrap();
        let mut first = pack_search_hit(body, first_path.to_str().unwrap(), 71);
        first.created_at = None;
        let mut second = pack_search_hit(body, second_path.to_str().unwrap(), 72);
        second.created_at = None;
        second.score = 9.0;
        let first = PackCandidate::from_search_hit(&first, 1, 0);
        let second = PackCandidate::from_search_hit(&second, 1, 0);
        let mut plan = plan_answer_pack(request(vec![first.clone(), second])).unwrap();
        assert_eq!(plan.evidence.len(), 1);
        assert_eq!(plan.evidence[0].id, first.candidate_id);
        verify_pack_source_citations(
            &mut plan,
            std::time::Instant::now() + std::time::Duration::from_secs(1),
        );
        let selected = &plan.evidence[0];
        assert!(selected.candidate.citation_verified);
        assert_eq!(selected.candidate.source_path, first.source_path);
        assert_eq!(selected.candidate.content_hash, first.content_hash);
        assert_eq!(selected.candidate.message_index, first.message_index);
        assert_eq!(selected.candidate.line_start, Some(2));
        assert_eq!(selected.candidate.line_end, Some(2));
        assert_eq!(
            selected.candidate.span_hash,
            blake3::hash(record.as_bytes()).to_hex().to_string()
        );
        assert_eq!(selected.excerpt, body);
        assert_eq!(std::fs::read_to_string(first_path).unwrap(), source);
        assert_eq!(std::fs::read_to_string(second_path).unwrap(), source);
    }

    #[test]
    fn source_citations_require_a_unique_matching_record_and_preserve_archived_evidence() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("rollout-citation.jsonl");
        let raw = serde_json::json!({
            "timestamp": "2026-01-02T03:04:05Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "verifiedneedle"}]
            }
        })
        .to_string();
        let source = format!("{{\"type\":\"session_meta\"}}\n\ninvalid json\n{raw}\n");
        let mut item = candidate("verify", "local", path.to_str().unwrap(), 10.0);
        item.role = PackEvidenceRole::UserRequirement;
        item.created_at_ms = None;
        item.excerpt = "verifiedneedle".to_string();
        item.message_index = Some(1);
        let base = plan_answer_pack(request(vec![item])).unwrap();

        let recovered = format!("torn-prefix {raw}");
        let bom = format!("\u{feff}{raw}");
        for (contents, expected_line) in [
            (source.clone(), Some(4)),
            (source.replace('\n', "\r\n"), Some(4)),
            (format!("{bom}\n"), Some(1)),
            (format!("\r\n{recovered}\r\n"), Some(2)),
            (format!("{raw}\n{raw}\n"), None),
            (format!("{raw}\n{recovered}\n"), None),
            (format!("{recovered}{raw}\n"), None),
            (source.replace("verifiedneedle", "changed source"), None),
            (String::new(), None),
        ] {
            std::fs::write(&path, &contents).unwrap();
            let mut plan = base.clone();
            verify_pack_source_citations(
                &mut plan,
                std::time::Instant::now() + std::time::Duration::from_secs(1),
            );
            assert_eq!(plan.evidence.len(), 1);
            assert_eq!(plan.evidence[0].excerpt, "verifiedneedle");
            let citation = &plan.evidence[0].candidate;
            assert_eq!(citation.line_start, expected_line);
            assert_eq!(citation.line_end, expected_line);
            assert_eq!(citation.citation_verified, expected_line.is_some());
            assert_eq!(citation.message_index, Some(1));
            if let Some(line) = expected_line {
                let physical_line = contents.lines().nth(line - 1).unwrap();
                assert_eq!(
                    citation.span_hash,
                    blake3::hash(physical_line.as_bytes()).to_hex().to_string()
                );
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        }

        std::fs::write(&path, source).unwrap();
        let future = std::time::Instant::now() + std::time::Duration::from_secs(1);
        for (agent, origin, deadline) in [
            ("claude_code", "local", future),
            ("codex", "remote", future),
            ("codex", "local", std::time::Instant::now()),
        ] {
            let mut plan = base.clone();
            plan.evidence[0].candidate.agent = agent.to_string();
            plan.evidence[0].candidate.origin_kind = origin.to_string();
            verify_pack_source_citations(&mut plan, deadline);
            assert!(!plan.evidence[0].candidate.citation_verified);
            assert_eq!(plan.evidence[0].candidate.line_start, None);
            assert_eq!(plan.evidence[0].excerpt, "verifiedneedle");
        }
        std::fs::rename(&path, temp.path().join("retained-source.jsonl")).unwrap();
        let mut missing = base.clone();
        verify_pack_source_citations(
            &mut missing,
            std::time::Instant::now() + std::time::Duration::from_secs(1),
        );
        assert!(!missing.evidence[0].candidate.citation_verified);
        assert_eq!(missing.evidence[0].candidate.line_start, None);
        assert_eq!(missing.evidence[0].excerpt, "verifiedneedle");

        std::fs::File::create_new(&path)
            .unwrap()
            .set_len(8 * 1024 * 1024 + 1)
            .unwrap();
        let mut oversized = base;
        verify_pack_source_citations(
            &mut oversized,
            std::time::Instant::now() + std::time::Duration::from_secs(1),
        );
        assert!(!oversized.evidence[0].candidate.citation_verified);
        assert_eq!(oversized.evidence[0].candidate.line_start, None);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 8 * 1024 * 1024 + 1);
    }

    #[test]
    fn source_citations_normalize_only_message_boundary_whitespace() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("rollout-whitespace.jsonl");
        let excerpt = "\n\nverified needle \t\n";
        let record = |text: &str| {
            serde_json::json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": text}]
                }
            })
            .to_string()
        };
        let mut item = candidate("whitespace", "local", path.to_str().unwrap(), 10.0);
        item.role = PackEvidenceRole::UserRequirement;
        item.created_at_ms = None;
        item.excerpt = excerpt.to_string();
        let base = plan_answer_pack(request(vec![item])).unwrap();
        let raw = record(excerpt);
        for (source, verified) in [
            (raw.clone(), true),
            (record("verified needle"), true),
            (record("verified  needle"), false),
            (format!("{raw}\n{}", record("verified needle")), false),
        ] {
            std::fs::write(&path, &source).unwrap();
            let mut plan = base.clone();
            verify_pack_source_citations(
                &mut plan,
                std::time::Instant::now() + std::time::Duration::from_secs(1),
            );
            let evidence = &plan.evidence[0];
            assert_eq!(evidence.excerpt, excerpt);
            assert_eq!(evidence.candidate.excerpt, excerpt);
            assert_eq!(evidence.candidate.citation_verified, verified);
            assert_eq!(evidence.candidate.line_start, verified.then_some(1));
            assert_eq!(evidence.candidate.line_end, verified.then_some(1));
            if verified {
                assert_eq!(
                    evidence.candidate.span_hash,
                    blake3::hash(source.as_bytes()).to_hex().to_string()
                );
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        }
    }

    #[test]
    fn source_citations_match_ingestion_redaction_without_ignoring_ambiguity() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("rollout-redacted.jsonl");
        let first = format!("verifiedneedle sk-{}", "A".repeat(40));
        let second = format!("verifiedneedle sk-{}", "B".repeat(40));
        let archived = "verifiedneedle [REDACTED]";
        let record = |text: &str| {
            serde_json::json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": text}]
                }
            })
            .to_string()
        };
        let raw = record(&first);
        for (excerpt, source, timestamp, verified) in [
            (archived, raw.clone(), None, true),
            (first.as_str(), raw.clone(), None, true),
            (first.as_str(), record(&second), None, false),
            (archived, format!("{raw}\n{}", record(&second)), None, false),
            (archived, record("different content"), None, false),
            (archived, raw.clone(), Some(1), false),
        ] {
            std::fs::write(&path, &source).unwrap();
            let mut item = candidate("redacted", "local", path.to_str().unwrap(), 10.0);
            item.role = PackEvidenceRole::UserRequirement;
            item.excerpt = excerpt.to_string();
            item.created_at_ms = timestamp;
            let mut plan = plan_answer_pack(request(vec![item])).unwrap();
            let prepared = plan.evidence[0].excerpt.clone();
            verify_pack_source_citations(
                &mut plan,
                std::time::Instant::now() + std::time::Duration::from_secs(1),
            );
            let evidence = &plan.evidence[0];
            assert_eq!(evidence.candidate.citation_verified, verified);
            assert_eq!(evidence.candidate.line_start, verified.then_some(1));
            assert_eq!(evidence.candidate.line_end, verified.then_some(1));
            assert_eq!(evidence.candidate.excerpt, excerpt);
            assert_eq!(evidence.excerpt, prepared);
            assert_eq!(evidence.id, evidence_id(&evidence.candidate));
            if verified {
                assert_eq!(
                    evidence.candidate.span_hash,
                    blake3::hash(raw.as_bytes()).to_hex().to_string()
                );
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        }
    }

    #[test]
    fn evidence_ids_encode_the_full_digest_as_base32() {
        // Independent known answers from Python's base64.b32encode, with
        // padding removed because these IDs always carry a 32-byte digest.
        for (hash, expected) in [
            (
                [0u8; 32],
                "ev_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            ),
            (
                [255u8; 32],
                "ev_777777777777777777777777777777777777777777777777777Q",
            ),
            (
                std::array::from_fn(|index| index as u8),
                "ev_AAAQEAYEAUDAOCAJBIFQYDIOB4IBCEQTCQKRMFYYDENBWHA5DYPQ",
            ),
            (
                std::array::from_fn(|index| (31 - index) as u8),
                "ev_D4PB2HA3DIMRQFYWCUKBGEQRCAHQ4DIMBMFASCAHAYCQIAYCAEAA",
            ),
        ] {
            assert_eq!(encoded_evidence_id(&hash), expected);
        }
        let first = [0u8; 32];
        let mut last_bit_changed = first;
        last_bit_changed[31] = 1;
        assert_ne!(
            encoded_evidence_id(&first),
            encoded_evidence_id(&last_bit_changed),
            "IDs must distinguish hashes sharing their first 255 bits"
        );
    }

    #[test]
    fn source_citation_ids_follow_verified_spans_and_unverified_exits() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("rollout-identity.jsonl");
        let raw = serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "identity needle"}]
            }
        })
        .to_string();
        let mut item = candidate("identity", "local", path.to_str().unwrap(), 10.0);
        item.role = PackEvidenceRole::UserRequirement;
        item.created_at_ms = None;
        item.excerpt = "identity needle".to_string();
        let base = plan_answer_pack(request(vec![item])).unwrap();
        let mut verified_ids = Vec::new();
        for prefix in ["", "\n"] {
            let source = format!("{prefix}{raw}\n");
            std::fs::write(&path, &source).unwrap();
            let mut plan = base.clone();
            let expected_line = prefix.len() + 1;
            for _ in 0..2 {
                verify_pack_source_citations(
                    &mut plan,
                    std::time::Instant::now() + std::time::Duration::from_secs(1),
                );
                let evidence = &plan.evidence[0];
                assert!(evidence.candidate.citation_verified);
                assert_eq!(evidence.candidate.line_start, Some(expected_line));
                assert_eq!(evidence.id, evidence_id(&evidence.candidate));
                assert_ne!(evidence.id, base.evidence[0].id);
                assert_eq!(evidence.excerpt, base.evidence[0].excerpt);
                assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
                verified_ids.push(evidence.id.clone());
            }

            let verified = plan.clone();
            for unavailable in [false, true] {
                let mut plan = verified.clone();
                if unavailable {
                    plan.evidence[0].candidate.agent = "unsupported".to_string();
                }
                verify_pack_source_citations(&mut plan, std::time::Instant::now());
                let evidence = &plan.evidence[0];
                assert!(!evidence.candidate.citation_verified);
                assert_eq!(evidence.candidate.line_start, None);
                assert_eq!(evidence.id, evidence_id(&evidence.candidate));
                assert_ne!(evidence.id, verified.evidence[0].id);
                assert_eq!(evidence.excerpt, verified.evidence[0].excerpt);
            }
        }
        assert_eq!(verified_ids[0], verified_ids[1]);
        assert_eq!(verified_ids[2], verified_ids[3]);
        assert_ne!(verified_ids[0], verified_ids[2]);
    }

    #[cfg(unix)]
    #[test]
    fn source_citations_do_not_follow_symlinks_or_wait_for_fifo_writers() {
        let temp = tempfile::TempDir::new().unwrap();
        let source = temp.path().join("source.jsonl");
        std::fs::write(
            &source,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"verifiedneedle"}]}}"#,
        )
        .unwrap();
        let link = temp.path().join("link.jsonl");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        let fifo = temp.path().join("fifo.jsonl");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        for path in [link, fifo] {
            let mut item = candidate("special", "local", path.to_str().unwrap(), 10.0);
            item.created_at_ms = None;
            item.excerpt = "verifiedneedle".to_string();
            let mut plan = plan_answer_pack(request(vec![item])).unwrap();
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            std::thread::spawn(move || {
                verify_pack_source_citations(
                    &mut plan,
                    std::time::Instant::now() + std::time::Duration::from_millis(100),
                );
                let _ = sender.send(plan);
            });
            let plan = receiver
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("citation verification must not wait for a FIFO writer");
            assert!(!plan.evidence[0].candidate.citation_verified);
            assert_eq!(plan.evidence[0].candidate.line_start, None);
            assert_eq!(plan.evidence[0].excerpt, "verifiedneedle");
        }
    }

    #[test]
    fn claude_source_citations_match_real_connector_emissions() {
        use crate::connectors::{Connector, ScanContext, ScanRoot};

        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("claude-citations.jsonl");
        // Includes multiple messages on one source line, skipped records,
        // fallback fields, a queued prompt, BOM and torn-prefix recovery.
        let lines = [
            r#"{"type":"file-history-snapshot"}"#.to_string(),
            String::new(),
            r#"{"type":"user","message":{"role":"user","content":"  Preserve prompt boundaries.\n"},"timestamp":"2026-01-02T03:04:05Z"}"#.to_string(),
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Inspect the input."},{"type":"tool_use","id":"call-1","name":"Read","input":{"path":"/work/input.rs"}}]}}"#.to_string(),
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"  first tool result\n"},{"type":"tool_result","content":[{"text":"second tool result"},"ignored string",{"text":""},{"text":"last part"}]},{"type":"text","text":"Tool follow-up prompt."}]}}"#.to_string(),
            r#"{"type":"message","role":"assistant","content":[{"type":"text","text":"Top-level content fallback."}]}"#.to_string(),
            r#"{"type":"attachment","timestamp":"invalid","attachment":{"type":"queued_command","commandMode":"prompt","origin":{"kind":"human"},"prompt":"Queued human request.","timestamp":"2026-01-02T03:04:06Z"}}"#.to_string(),
            r#"{"type":"queue-operation","content":"Never a second prompt."}"#.to_string(),
            r#"{"type":"attachment","attachment":{"type":"queued_command","commandMode":"prompt","origin":{"kind":"peer"},"prompt":"Relayed content is not a human request."}}"#.to_string(),
            r#"{"type":"attachment","isMeta":true,"attachment":{"type":"queued_command","commandMode":"prompt","prompt":"Queued metadata is omitted."}}"#.to_string(),
            r#"{"type":"user","message":{"content":null},"content":"Null nested content blocks this fallback."}"#.to_string(),
            r#"{"type":"user","content":"Top-level user content."}"#.to_string(),
            r#"{"type":"assistant","message":{"role":"tool","content":"Nested role takes precedence."}}"#.to_string(),
            r#"torn-prefix {"type":"user","message":{"role":"user","content":"Recovered complete prompt."}}"#.to_string(),
            format!("\u{feff}{}", r#"{"type":"assistant","message":{"content":"BOM-prefixed conclusion."}}"#),
            r#"{"type":"user","isMeta":true,"message":{"content":"Ordinary records retain this metadata flag."}}"#.to_string(),
            r#"{"type":"message","role":"user","message":{"role":null,"content":"Null nested role falls back."}}"#.to_string(),
            r#"{"type":"assistant","message":{"timestamp":"2026-01-02T03:04:07Z","content":"Nested-only timestamp stays absent."}}"#.to_string(),
        ];
        let source = format!("{}\r\n", lines.join("\r\n"));
        std::fs::write(&path, &source).unwrap();
        let context = ScanContext::with_roots(
            temp.path().join("data"),
            vec![ScanRoot::local(path.clone())],
            None,
        );
        let conversations =
            franken_agent_detection::connectors::claude_code::ClaudeCodeConnector::new()
                .scan(&context)
                .unwrap();
        assert_eq!(conversations.len(), 1);
        let messages = &conversations[0].messages;
        let expected_lines = [3, 4, 5, 5, 5, 6, 7, 12, 13, 14, 15, 16, 17, 18];
        assert_eq!(messages.len(), expected_lines.len());
        assert_eq!(messages[2].role, "tool");
        assert_eq!(messages[3].content, "second tool result\n\nlast part");
        assert_eq!(messages[6].created_at, Some(1_767_323_046_000));
        assert_eq!(messages.last().unwrap().created_at, None);

        // Check both directions: skipped metadata and relayed prompts must not
        // become projector-only evidence, even when their text is unique.
        let mut projected = Vec::new();
        for line in source.lines() {
            assert!(
                source_citations::SourceFormat::ClaudeCode
                    .visit_line(line.as_bytes(), |message| {
                        projected.push((
                            message.role.to_string(),
                            message.created_at,
                            message.content.to_string(),
                        ));
                        std::ops::ControlFlow::Continue(())
                    })
                    .is_continue()
            );
        }
        let native: Vec<_> = messages
            .iter()
            .map(|message| {
                (
                    message.role.clone(),
                    message.created_at,
                    message.content.clone(),
                )
            })
            .collect();
        assert_eq!(projected, native);

        for (message, line) in messages.iter().zip(expected_lines) {
            let mut item = candidate("claude", "local", path.to_str().unwrap(), 10.0);
            item.agent = "claude_code".to_string();
            item.excerpt = message.content.clone();
            item.created_at_ms = message.created_at;
            item.message_index = Some(usize::try_from(message.idx).unwrap() + 1);
            item.role = match message.role.as_str() {
                "user" => PackEvidenceRole::UserRequirement,
                "assistant" => PackEvidenceRole::AssistantConclusion,
                "tool" => PackEvidenceRole::ToolResult,
                _ => PackEvidenceRole::Unknown,
            };
            let mut plan = plan_answer_pack(request(vec![item])).unwrap();
            let prepared_excerpt = plan.evidence[0].excerpt.clone();
            verify_pack_source_citations(
                &mut plan,
                std::time::Instant::now() + std::time::Duration::from_secs(1),
            );
            let evidence = &plan.evidence[0];
            assert!(
                evidence.candidate.citation_verified,
                "message {}",
                message.idx
            );
            assert_eq!(evidence.candidate.line_start, Some(line));
            assert_eq!(evidence.candidate.line_end, Some(line));
            assert_eq!(
                evidence.candidate.message_index,
                Some(message.idx as usize + 1)
            );
            assert_eq!(evidence.candidate.excerpt, message.content);
            assert_eq!(evidence.excerpt, prepared_excerpt);
            assert_eq!(
                evidence.candidate.span_hash,
                blake3::hash(lines[line - 1].as_bytes())
                    .to_hex()
                    .to_string()
            );
            assert_eq!(evidence.id, evidence_id(&evidence.candidate));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
    }

    #[test]
    fn claude_source_citations_require_exact_content_time_and_known_role() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("claude-mutated.jsonl");
        let content = "  Preserve the complete conclusion.\n";
        let record = |role: &str, text: &str, timestamp: &str| {
            serde_json::json!({
                "type": "assistant",
                "timestamp": timestamp,
                "message": {"role": role, "content": text}
            })
            .to_string()
        };
        let timestamp = "2026-01-02T03:04:05Z";
        let raw = record("assistant", content, timestamp);
        let user = record("user", content, timestamp);
        for (source, role, verified) in [
            (raw.clone(), PackEvidenceRole::AssistantConclusion, true),
            (
                record("assistant", content.trim(), timestamp),
                PackEvidenceRole::AssistantConclusion,
                false,
            ),
            (
                record("assistant", content, "2026-01-02T03:04:06Z"),
                PackEvidenceRole::AssistantConclusion,
                false,
            ),
            (user.clone(), PackEvidenceRole::AssistantConclusion, false),
            (
                format!("{raw}\n{raw}"),
                PackEvidenceRole::AssistantConclusion,
                false,
            ),
            (
                format!("torn-prefix {raw}{raw}"),
                PackEvidenceRole::AssistantConclusion,
                false,
            ),
            (format!("{raw}\n{user}"), PackEvidenceRole::Unknown, false),
            (user, PackEvidenceRole::Unknown, true),
        ] {
            std::fs::write(&path, &source).unwrap();
            let mut item = candidate("claude", "local", path.to_str().unwrap(), 10.0);
            item.agent = "claude_code".to_string();
            item.excerpt = content.to_string();
            item.created_at_ms = Some(1_767_323_045_000);
            item.role = role;
            let mut plan = plan_answer_pack(request(vec![item])).unwrap();
            let archived = plan.evidence[0].excerpt.clone();
            verify_pack_source_citations(
                &mut plan,
                std::time::Instant::now() + std::time::Duration::from_secs(1),
            );
            let evidence = &plan.evidence[0];
            assert_eq!(evidence.candidate.citation_verified, verified, "{source}");
            assert_eq!(evidence.candidate.line_start, verified.then_some(1));
            assert_eq!(evidence.excerpt, archived);
            assert_eq!(evidence.candidate.role, role);
            assert_eq!(evidence.id, evidence_id(&evidence.candidate));
        }
    }

    #[test]
    fn claude_source_citations_reject_duplicate_tool_outputs_on_one_line() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("claude-tools.jsonl");
        for (count, verified) in [(1, true), (2, false)] {
            let blocks: Vec<_> = (0..count)
                .map(
                    |_| serde_json::json!({"type": "tool_result", "content": "Exact tool output."}),
                )
                .collect();
            let raw = serde_json::json!({
                "type": "user", "message": {"role": "user", "content": blocks}
            })
            .to_string();
            std::fs::write(&path, &raw).unwrap();
            let mut item = candidate("tool", "local", path.to_str().unwrap(), 10.0);
            item.agent = "claude_code".to_string();
            item.excerpt = "Exact tool output.".to_string();
            item.created_at_ms = None;
            item.role = PackEvidenceRole::ToolResult;
            let mut plan = plan_answer_pack(request(vec![item])).unwrap();
            verify_pack_source_citations(
                &mut plan,
                std::time::Instant::now() + std::time::Duration::from_secs(1),
            );
            assert_eq!(plan.evidence[0].candidate.citation_verified, verified);
            assert_eq!(plan.evidence[0].candidate.line_start, verified.then_some(1));
        }
    }

    #[test]
    fn claude_source_citations_keep_redaction_collisions_ambiguous() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("claude-redacted.jsonl");
        let record = |suffix: &str| {
            serde_json::json!({
                "type": "assistant",
                "message": {"content": format!("Credential sk-{}", suffix.repeat(40))}
            })
            .to_string()
        };
        let raw = record("A");
        for (source, verified) in [
            (raw.clone(), true),
            (format!("{raw}\n{}", record("B")), false),
        ] {
            std::fs::write(&path, source).unwrap();
            let mut item = candidate("redacted", "local", path.to_str().unwrap(), 10.0);
            item.agent = "claude_code".to_string();
            item.excerpt = "Credential [REDACTED]".to_string();
            item.created_at_ms = None;
            let mut plan = plan_answer_pack(request(vec![item])).unwrap();
            verify_pack_source_citations(
                &mut plan,
                std::time::Instant::now() + std::time::Duration::from_secs(1),
            );
            assert_eq!(plan.evidence[0].candidate.citation_verified, verified);
            assert_eq!(plan.evidence[0].excerpt, "Credential [REDACTED]");
            if verified {
                assert_eq!(
                    plan.evidence[0].candidate.span_hash,
                    blake3::hash(raw.as_bytes()).to_hex().to_string()
                );
            }
        }
    }

    #[test]
    fn claude_source_citations_count_invalid_utf8_lines_and_hash_a_final_bare_cr() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("claude-physical-lines.jsonl");
        let raw = b"{\"type\":\"assistant\",\"message\":{\"content\":\"Physical line proof.\"}}\r";
        let mut source = b"\xff\n\n".to_vec();
        source.extend_from_slice(raw);
        std::fs::write(&path, &source).unwrap();
        let mut item = candidate("physical", "local", path.to_str().unwrap(), 10.0);
        item.agent = "claude_code".to_string();
        item.excerpt = "Physical line proof.".to_string();
        item.created_at_ms = None;
        let mut plan = plan_answer_pack(request(vec![item])).unwrap();
        verify_pack_source_citations(
            &mut plan,
            std::time::Instant::now() + std::time::Duration::from_secs(1),
        );
        let evidence = &plan.evidence[0];
        assert!(evidence.candidate.citation_verified);
        assert_eq!(evidence.candidate.line_start, Some(3));
        assert_eq!(
            evidence.candidate.span_hash,
            blake3::hash(raw).to_hex().to_string()
        );
        assert_eq!(std::fs::read(&path).unwrap(), source);
    }

    #[test]
    fn render_compact_json_base_pack_matches_golden_shape() {
        let mut item = candidate("base", "local", "/s/base.jsonl", 10.0);
        item.excerpt = "Planner output cites existing evidence.".to_string();
        item.match_type = "implicit_wildcard".to_string();
        let plan = plan_answer_pack(request(vec![item])).unwrap();
        let req = render_request(PackRenderFormat::CompactJson);

        let rendered = render_answer_pack(&plan, &req).unwrap();
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();

        assert!(!rendered.contains('\n'));
        assert_eq!(value, render_answer_pack_value(&plan, &req).unwrap());
        assert_eq!(value["schema_version"], "cass.pack.v2");
        assert_eq!(value["_meta"]["format"], "compact");
        assert_eq!(value["_meta"]["partial"], false);
        assert_eq!(
            value["budget"],
            serde_json::json!({
                "elapsed_ms": 7,
                "budget_ms": 8_000,
                "timed_out": false,
                "skipped_sections": [],
                "recommended_next_probe": null,
            })
        );
        assert_eq!(value["query"]["text"], "pack handoff");
        assert_eq!(value["realized"]["fallback_mode"], "lexical");
        assert_eq!(
            value["evidence"][0]["citation"]["source_path"],
            "/s/base.jsonl"
        );
        assert_eq!(
            value["evidence"][0]["citation"]["match_type"],
            "implicit_wildcard"
        );
        assert_eq!(
            value["pack"]["handoff"][0]["evidence_ids"][0],
            value["evidence"][0]["id"]
        );
    }

    #[test]
    fn render_jsonl_empty_pack_matches_golden_line_order() {
        let plan = plan_answer_pack(request(Vec::new())).unwrap();
        let req = render_request(PackRenderFormat::Jsonl);

        let rendered = render_answer_pack(&plan, &req).unwrap();
        let lines: Vec<_> = rendered.lines().collect();

        assert_eq!(lines.len(), 4);
        assert!(lines[0].starts_with("{\"_meta\":"));
        assert!(lines[1].starts_with("{\"pack\":"));
        assert!(lines[2].starts_with("{\"omitted\":"));
        assert!(lines[3].starts_with("{\"privacy\":"));
        let meta: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(meta["schema_version"], "cass.pack.v2");
        let omitted: serde_json::Value = serde_json::from_str(lines[2]).unwrap();
        assert_eq!(
            meta["_meta"]["warnings"],
            serde_json::json!(["no_evidence_found", "semantic_fallback_lexical"])
        );
        assert_eq!(meta["_meta"]["partial"], false);
        assert_eq!(meta["budget"]["budget_ms"], 8_000);
        assert_eq!(meta["budget"]["skipped_sections"], serde_json::json!([]));
        assert_eq!(omitted["omitted"]["count"], 0);
    }

    #[test]
    fn render_budget_timeout_is_partial_across_structured_formats() -> Result<(), String> {
        let plan = plan_answer_pack(request(vec![candidate(
            "budget-timeout",
            "local",
            "/s/budget-timeout.jsonl",
            10.0,
        )]))
        .map_err(|err| format!("{err:?}"))?;
        let expected_budget = serde_json::json!({
            "elapsed_ms": 125,
            "budget_ms": 100,
            "timed_out": true,
            "skipped_sections": ["semantic_refinement", "source_health"],
            "recommended_next_probe": "cass health --json",
        });

        for format in [PackRenderFormat::Json, PackRenderFormat::CompactJson] {
            let mut req = render_request(format);
            req.budget = timed_out_budget();

            let rendered = render_answer_pack(&plan, &req)
                .map_err(|err| format!("{} render failed: {}", err.format, err.message))?;
            let value: serde_json::Value =
                serde_json::from_str(&rendered).map_err(|err| err.to_string())?;

            assert_eq!(value["_meta"]["partial"], true);
            assert_eq!(value["budget"], expected_budget);
            let evidence = value["evidence"]
                .as_array()
                .ok_or_else(|| "structured pack evidence must be an array".to_string())?;
            assert_eq!(evidence.len(), 1);
        }

        let mut jsonl_req = render_request(PackRenderFormat::Jsonl);
        jsonl_req.budget = timed_out_budget();
        let jsonl = render_answer_pack(&plan, &jsonl_req)
            .map_err(|err| format!("{} render failed: {}", err.format, err.message))?;
        let header_line = jsonl
            .lines()
            .next()
            .ok_or_else(|| "JSONL pack must include a header line".to_string())?;
        let header: serde_json::Value =
            serde_json::from_str(header_line).map_err(|err| err.to_string())?;
        assert_eq!(header["_meta"]["partial"], true);
        assert_eq!(header["budget"], expected_budget);

        let mut toon_req = render_request(PackRenderFormat::Toon);
        toon_req.budget = timed_out_budget();
        let value = render_answer_pack_value(&plan, &toon_req)
            .map_err(|err| format!("{} render failed: {}", err.format, err.message))?;
        let toon = render_answer_pack(&plan, &toon_req)
            .map_err(|err| format!("{} render failed: {}", err.format, err.message))?;
        assert_eq!(value["_meta"]["partial"], true);
        assert_eq!(value["budget"], expected_budget);
        assert_eq!(toon, toon::encode(value, Some(pack_toon_encode_options())));
        Ok(())
    }

    #[test]
    fn render_budget_skips_are_partial_without_timeout() -> Result<(), String> {
        let plan = plan_answer_pack(request(Vec::new())).map_err(|err| format!("{err:?}"))?;
        let mut req = render_request(PackRenderFormat::Json);
        req.budget = BudgetBlock {
            elapsed_ms: 75,
            budget_ms: 100,
            timed_out: false,
            skipped_sections: vec!["selection_explanations".to_string()],
            recommended_next_probe: Some("cass pack --help".to_string()),
        };

        let value = render_answer_pack_value(&plan, &req)
            .map_err(|err| format!("{} render failed: {}", err.format, err.message))?;

        assert_eq!(value["_meta"]["partial"], true);
        assert_eq!(value["budget"]["timed_out"], false);
        assert_eq!(
            value["budget"]["skipped_sections"],
            serde_json::json!(["selection_explanations"])
        );
        Ok(())
    }

    #[test]
    fn render_markdown_duplicate_omission_matches_golden_text() {
        let mut first = candidate("a", "local", "/s/a.jsonl", 10.0);
        first.excerpt = "0123456789abcdef".to_string();
        let mut duplicate = candidate("b", "local", "/s/b.jsonl", 9.0);
        duplicate.content_hash = first.content_hash.clone();
        let plan = plan_answer_pack(request(vec![first, duplicate])).unwrap();
        let req = render_request(PackRenderFormat::Markdown);
        let evidence_id = &plan.evidence[0].id;

        let rendered = render_answer_pack(&plan, &req).unwrap();

        assert_eq!(
            rendered,
            format!(
                "# pack handoff\n\n\
                 ## Warnings\n\
                 - semantic\\_fallback\\_lexical\n\n\
                 ## Handoff\n\
                 - 0123456789abcdef [{evidence_id}]\n\n\
                 ## Evidence\n\
                 [{evidence_id}] codex local /s/a.jsonl:10-12\n\n\
                 ```text\n0123456789abcdef\n```\n\n\n\
                 ## Omitted\n\
                 - duplicate_content: /s/b.jsonl:10\n"
            )
        );
    }

    #[test]
    fn render_markdown_preserves_complete_redacted_excerpts_as_literal_code() {
        use pulldown_cmark::{Event, Parser, Tag, TagEnd};

        let mut first = candidate("literal", "local", "/s/[literal].jsonl", 10.0);
        first.excerpt = format!(
            "\n\n<script>alert(1)</script> [link](https://example.invalid)\n{}\n\n\
             ```rust\nfn main() {{}}\n```\n~~~\n# source heading\n\
             Authorization: Bearer abcdefghijklmnopqrst\nfinal preserved context",
            "Unicode αβ 🚀 context. ".repeat(25)
        );
        let mut second = candidate("second", "local", "/s/second.jsonl", 9.0);
        second.excerpt =
            "Second record\n    original indentation\n\ttab and trailing spaces  \n\n".into();
        let mut plan_request = request(vec![first, second]);
        plan_request.limits.max_tokens = 12_000;
        plan_request.limits.max_excerpt_chars = 1_600;
        let plan = plan_answer_pack(plan_request).expect("plan literal excerpts");
        assert_eq!(plan.evidence.len(), 2);
        assert!(plan.evidence[0].excerpt.chars().count() > 220);
        assert!(plan.evidence[0].excerpt.starts_with("\n\n"));
        assert!(
            plan.evidence[0]
                .excerpt
                .ends_with("final preserved context")
        );
        assert!(plan.evidence[1].excerpt.ends_with("\n\n"));
        let mut req = render_request(PackRenderFormat::Markdown);
        req.limits.max_tokens = 12_000;
        req.limits.max_excerpt_chars = 1_600;
        req.query_text = "handoff <img src=x> [query](https://example.invalid)".into();

        for rendered in [
            render_answer_pack(&plan, &req).expect("render Markdown"),
            render_answer_pack_without_trust_correlation(&plan, &req)
                .expect("render Markdown without advisory correlation"),
        ] {
            assert!(!rendered.contains("abcdefghijklmnopqrst"));
            let mut excerpts = Vec::new();
            let mut current_excerpt = None::<String>;
            for event in Parser::new(&rendered) {
                match event {
                    Event::Start(Tag::CodeBlock(_)) => {
                        current_excerpt = Some(String::new());
                    }
                    Event::Text(text) => {
                        if let Some(excerpt) = current_excerpt.as_mut() {
                            excerpt.push_str(&text);
                        }
                    }
                    Event::End(TagEnd::CodeBlock) => {
                        excerpts.push(current_excerpt.take().expect("open evidence block"));
                    }
                    Event::Html(_)
                    | Event::InlineHtml(_)
                    | Event::Start(Tag::Link { .. } | Tag::Image { .. }) => {
                        panic!("source markup must remain literal text");
                    }
                    _ => {}
                }
            }
            let expected = plan
                .evidence
                .iter()
                .map(|item| {
                    if item.excerpt.ends_with('\n') {
                        item.excerpt.clone()
                    } else {
                        format!("{}\n", item.excerpt)
                    }
                })
                .collect::<Vec<_>>();
            assert_eq!(
                excerpts, expected,
                "each complete excerpt must survive Markdown parsing"
            );
        }
    }

    #[test]
    fn render_markdown_empty_pack_does_not_invent_evidence_blocks() {
        let plan = plan_answer_pack(request(Vec::new())).expect("empty plan");
        let rendered = render_answer_pack(&plan, &render_request(PackRenderFormat::Markdown))
            .expect("empty Markdown pack");
        assert!(rendered.contains("No evidence selected."));
        assert!(rendered.contains("No cited evidence."));
        assert!(
            !pulldown_cmark::Parser::new(&rendered).any(|event| matches!(
                event,
                pulldown_cmark::Event::Start(pulldown_cmark::Tag::CodeBlock(_))
            ))
        );
    }

    #[test]
    fn render_stale_source_pack_marks_health_and_freshness() {
        let mut stale = candidate("stale", "remote", "/s/stale.jsonl", 10.0);
        stale.source_readiness = PackSourceReadiness::StaleReadable;
        let plan = plan_answer_pack(request(vec![stale])).unwrap();
        let req = render_request(PackRenderFormat::Json);

        let value = render_answer_pack_value(&plan, &req).unwrap();

        assert_eq!(value["health"]["healthy"], false);
        assert_eq!(
            value["health"]["recommended_action"],
            "inspect cass health --json and source sync status"
        );
        assert_eq!(
            value["health"]["source_readiness"][0]["readiness"],
            "stale_readable"
        );
        assert_eq!(value["freshness"]["stale_evidence_count"], 0);
        assert_eq!(value["pack"]["source_summary"][0]["healthy"], false);
    }

    #[test]
    fn render_stale_evidence_count_uses_age_not_source_readiness() {
        let mut old_healthy = candidate("old-healthy", "local", "/s/old.jsonl", 10.0);
        old_healthy.created_at_ms = Some(999_999);
        let mut recent_stale_source =
            candidate("recent-stale-source", "remote", "/s/recent.jsonl", 9.0);
        recent_stale_source.created_at_ms = Some(1_060_000);
        recent_stale_source.source_readiness = PackSourceReadiness::StaleReadable;

        let plan = plan_answer_pack(request(vec![old_healthy, recent_stale_source])).unwrap();
        let req = render_request(PackRenderFormat::Json);

        let value = render_answer_pack_value(&plan, &req).unwrap();

        assert_eq!(value["freshness"]["window_seconds"], 60);
        assert_eq!(value["freshness"]["stale_evidence_count"], 1);
        assert_eq!(value["health"]["healthy"], false);
        assert!(
            value["health"]["source_readiness"]
                .as_array()
                .unwrap()
                .iter()
                // ubs:ignore — compares a public readiness wire label, not a secret.
                .any(|source| source["readiness"] == "stale_readable")
        );
    }

    #[test]
    fn render_healthy_readiness_reports_generation_and_ready_states() {
        let plan = plan_answer_pack(request(vec![candidate(
            "healthy",
            "local",
            "/s/healthy.jsonl",
            10.0,
        )]))
        .unwrap();
        let mut req = render_request(PackRenderFormat::Json);
        req.fallback_mode = None;
        req.semantic_joined = true;
        req.readiness.index_generation = Some("lexical-generation-42".to_string());
        req.readiness.semantic_readiness = PackSemanticReadiness::Joined;

        let value = render_answer_pack_value(&plan, &req).unwrap();

        assert_eq!(value["health"]["healthy"], true);
        assert_eq!(value["health"]["index_state"], "ready");
        assert_eq!(value["health"]["index_generation"], "lexical-generation-42");
        assert_eq!(value["health"]["lexical_readiness"], "ready");
        assert_eq!(value["health"]["semantic_state"], "joined");
        assert_eq!(
            value["health"]["recommended_action"],
            serde_json::Value::Null
        );
        assert_eq!(value["warnings"], serde_json::json!([]));
    }

    #[test]
    fn render_stale_lexical_readiness_reports_action() {
        let plan = plan_answer_pack(request(vec![candidate(
            "stale-index",
            "local",
            "/s/stale-index.jsonl",
            10.0,
        )]))
        .unwrap();
        let mut req = render_request(PackRenderFormat::Json);
        req.readiness.lexical_readiness = PackLexicalReadiness::Stale;

        let value = render_answer_pack_value(&plan, &req).unwrap();

        assert_eq!(value["health"]["healthy"], false);
        assert_eq!(value["health"]["index_state"], "stale");
        assert_eq!(value["health"]["lexical_readiness"], "stale");
        assert_eq!(
            value["health"]["recommended_action"],
            "refresh lexical index with cass index --full"
        );
        assert_eq!(value["warnings"][0], "lexical_index_stale");
    }

    #[test]
    fn render_semantic_unavailable_keeps_lexical_health_truthful() {
        let plan = plan_answer_pack(request(vec![candidate(
            "semantic",
            "local",
            "/s/semantic.jsonl",
            10.0,
        )]))
        .unwrap();
        let mut req = render_request(PackRenderFormat::Json);
        req.readiness.semantic_readiness = PackSemanticReadiness::Unavailable;

        let value = render_answer_pack_value(&plan, &req).unwrap();

        assert_eq!(value["health"]["healthy"], true);
        assert_eq!(value["health"]["semantic_state"], "unavailable");
        assert_eq!(
            value["health"]["recommended_action"],
            "continue with lexical evidence or install semantic model explicitly"
        );
        assert_eq!(
            value["warnings"],
            serde_json::json!(["semantic_unavailable_lexical_fallback"])
        );
    }

    fn fallback_plan() -> PlannedAnswerPack {
        plan_answer_pack(request(vec![candidate(
            "fallback",
            "local",
            "/s/fallback.jsonl",
            10.0,
        )]))
        .unwrap()
    }

    fn warning_list(value: &serde_json::Value) -> Vec<String> {
        value["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|warning| warning.as_str().map(str::to_string))
            .collect()
    }

    /// GH #507: a fallback the executor explains carries that cause.
    #[test]
    fn render_fallback_reports_the_executor_cause() {
        let mut req = render_request(PackRenderFormat::Json);
        req.fallback_reason = Some("semantic_budget_limited".to_string());
        let value = render_answer_pack_value(&fallback_plan(), &req).unwrap();

        assert_eq!(value["realized"]["fallback_mode"], "lexical");
        assert_eq!(
            value["realized"]["fallback_reason"],
            "semantic_budget_limited"
        );
        assert_eq!(value["health"]["semantic_state"], "fallback_lexical");
        let warnings = warning_list(&value);
        assert!(warnings.contains(&"semantic_fallback_lexical".to_string()));
        assert!(!warnings.contains(&"semantic_fallback_reason_unreported".to_string()));
    }

    /// A fallback without a supplied cause is flagged, never given one.
    #[test]
    fn render_unexplained_fallback_is_flagged_not_filled_in() {
        for reason in [None, Some("   ".to_string())] {
            let mut req = render_request(PackRenderFormat::Json);
            req.fallback_reason = reason;
            let value = render_answer_pack_value(&fallback_plan(), &req).unwrap();

            assert!(value["realized"]["fallback_reason"].is_null());
            let warnings = warning_list(&value);
            assert!(warnings.contains(&"semantic_fallback_lexical".to_string()));
            assert!(warnings.contains(&"semantic_fallback_reason_unreported".to_string()));
        }
    }

    /// An explicit lexical request is not a fallback, and a stray cause
    /// without a fallback is not reported.
    #[test]
    fn render_lexical_request_reports_no_fallback_or_cause() {
        let mut req = render_request(PackRenderFormat::Json);
        req.search_mode = "lexical".to_string();
        req.fallback_mode = None;
        req.fallback_reason = Some("semantic_absent".to_string());
        req.readiness.semantic_readiness = PackSemanticReadiness::Disabled;
        let value = render_answer_pack_value(&fallback_plan(), &req).unwrap();

        assert!(value["realized"]["fallback_mode"].is_null());
        assert!(value["realized"]["fallback_reason"].is_null());
        let warnings = warning_list(&value);
        assert!(warnings.contains(&"semantic_disabled".to_string()));
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.starts_with("semantic_fallback"))
        );
    }

    /// Optional archive context does not replace a successful search result
    /// or invent a semantic fallback when it cannot be read.
    #[test]
    fn render_unavailable_answer_context_preserves_evidence_and_mode() {
        let plan = fallback_plan();
        for (mode, joined, readiness) in [
            ("lexical", false, PackSemanticReadiness::Disabled),
            ("hybrid", true, PackSemanticReadiness::Joined),
        ] {
            let mut req = render_request(PackRenderFormat::Json);
            req.search_mode = mode.to_string();
            req.fallback_mode = None;
            req.fallback_reason = None;
            req.semantic_joined = joined;
            req.readiness.semantic_readiness = readiness;
            let ordinary = render_answer_pack_value_without_trust_correlation(&plan, &req).unwrap();
            assert!(ordinary["_meta"].get("effective").is_none());
            assert!(
                !warning_list(&ordinary)
                    .iter()
                    .any(|warning| { warning == "answer_context_unavailable" })
            );

            req.effective = Some(serde_json::json!({
                "command": "pack",
                "answer_context": "unavailable",
            }));
            let unavailable =
                render_answer_pack_value_without_trust_correlation(&plan, &req).unwrap();
            assert_eq!(unavailable["evidence"].as_array().unwrap().len(), 1);
            assert_eq!(unavailable["evidence"], ordinary["evidence"]);
            assert_eq!(unavailable["realized"], ordinary["realized"]);
            assert_eq!(unavailable["health"], ordinary["health"]);
            assert_eq!(unavailable["realized"]["search_mode"], mode);
            assert_eq!(unavailable["realized"]["semantic_joined"], joined);
            assert!(unavailable["realized"]["fallback_mode"].is_null());
            assert!(unavailable["realized"]["fallback_reason"].is_null());
            assert_eq!(
                unavailable["_meta"]["effective"]["answer_context"],
                "unavailable"
            );
            let warnings = warning_list(&unavailable);
            assert!(warnings.contains(&"answer_context_unavailable".to_string()));
            assert_eq!(warnings.len(), warning_list(&ordinary).len() + 1);
            assert!(
                !warnings
                    .iter()
                    .any(|warning| warning.starts_with("semantic_fallback"))
            );

            req.effective = Some(serde_json::json!({"command": "pack"}));
            let available =
                render_answer_pack_value_without_trust_correlation(&plan, &req).unwrap();
            assert!(
                available["_meta"]["effective"]
                    .get("answer_context")
                    .is_none()
            );
            assert_eq!(warning_list(&available), warning_list(&ordinary));
            assert_eq!(available["evidence"], ordinary["evidence"]);
        }
    }

    /// Pack's own lexical selection is not an asset problem, so it must not
    /// send the operator to install a model; an absent model still does.
    #[test]
    fn render_pack_policy_fallback_does_not_recommend_a_model_install() {
        let mut req = render_request(PackRenderFormat::Json);
        req.fallback_reason = Some("pack_enrichment_unavailable".to_string());
        let value = render_answer_pack_value(&fallback_plan(), &req).unwrap();
        assert_eq!(value["health"]["healthy"], true);
        let action = value["health"]["recommended_action"].as_str().unwrap();
        assert!(action.contains("cass search --mode hybrid"), "{action}");
        assert!(!action.contains("install semantic model"), "{action}");

        req.fallback_reason = Some("semantic_absent".to_string());
        let value = render_answer_pack_value(&fallback_plan(), &req).unwrap();
        assert_eq!(
            value["health"]["recommended_action"],
            "continue with lexical evidence or install semantic model explicitly"
        );
    }

    /// The cause passes through the envelope redaction and is counted.
    #[test]
    fn render_fallback_reason_is_redacted_and_counted() {
        let mut req = render_request(PackRenderFormat::Json);
        req.fallback_reason = Some("semantic_absent".to_string());
        let value = render_answer_pack_value(&fallback_plan(), &req).unwrap();
        assert_eq!(value["privacy"]["redaction_applied"], false);

        req.fallback_reason =
            Some("model at /home/alice/.cache/cass/model.bin unreadable".to_string());
        let value = render_answer_pack_value(&fallback_plan(), &req).unwrap();

        let reason = value["realized"]["fallback_reason"].as_str().unwrap();
        assert!(!reason.contains("/home/alice"), "{reason}");
        assert_eq!(value["privacy"]["redaction_applied"], true);
    }

    #[test]
    fn render_active_rebuild_marks_pack_not_fresh() {
        let plan = plan_answer_pack(request(vec![candidate(
            "rebuild",
            "local",
            "/s/rebuild.jsonl",
            10.0,
        )]))
        .unwrap();
        let mut req = render_request(PackRenderFormat::Json);
        req.readiness.active_rebuild = true;
        req.readiness.lock_state = Some("writer-lock".to_string());

        let value = render_answer_pack_value(&plan, &req).unwrap();

        assert_eq!(value["health"]["healthy"], false);
        assert_eq!(value["health"]["active_rebuild"], true);
        assert_eq!(value["health"]["lock_state"], "writer-lock");
        assert_eq!(
            value["health"]["recommended_action"],
            "wait for active rebuild or inspect cass status --json"
        );
        assert!(
            value["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning == "active_rebuild")
        );
    }

    #[test]
    fn render_missing_db_reports_reindex_action() {
        let plan = plan_answer_pack(request(Vec::new())).unwrap();
        let mut req = render_request(PackRenderFormat::Json);
        req.readiness.missing_database = true;
        req.readiness.lexical_readiness = PackLexicalReadiness::Missing;

        let value = render_answer_pack_value(&plan, &req).unwrap();

        assert_eq!(value["health"]["healthy"], false);
        assert_eq!(value["health"]["missing_database"], true);
        assert_eq!(value["health"]["index_state"], "missing");
        assert_eq!(
            value["health"]["recommended_action"],
            "run cass index --full"
        );
        assert!(
            value["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning == "missing_database")
        );
    }

    #[test]
    fn render_source_sync_gap_and_pruned_source_metadata() {
        let plan = plan_answer_pack(request(vec![candidate(
            "remote-gap",
            "remote",
            "/s/remote-gap.jsonl",
            10.0,
        )]))
        .unwrap();
        let mut req = render_request(PackRenderFormat::Json);
        req.readiness.source_sync_gaps = vec![
            PackSourceSyncGap {
                source_id: "remote".to_string(),
                origin_kind: "ssh".to_string(),
                kind: PackSourceSyncGapKind::RemoteStale,
                lag_seconds: Some(3_600),
                last_synced_at_ms: Some(1_000_000),
                recommended_action: Some("run cass sources sync --json".to_string()),
            },
            PackSourceSyncGap {
                source_id: "old-laptop".to_string(),
                origin_kind: "ssh".to_string(),
                kind: PackSourceSyncGapKind::SourcePruned,
                lag_seconds: None,
                last_synced_at_ms: None,
                recommended_action: Some("remove or refresh pruned source".to_string()),
            },
        ];

        let value = render_answer_pack_value(&plan, &req).unwrap();

        assert_eq!(value["health"]["healthy"], false);
        assert_eq!(
            value["health"]["source_sync_gaps"][0]["kind"],
            "remote_stale"
        );
        assert_eq!(
            value["health"]["source_sync_gaps"][1]["kind"],
            "source_pruned"
        );
        assert_eq!(
            value["health"]["recommended_action"],
            "inspect cass sources sync --json and source status"
        );
        assert!(
            value["warnings"]
                .as_array()
                .unwrap()
                .iter()
                // ubs:ignore — compares a public diagnostic fixture string, not a secret.
                .any(|warning| warning == "source_sync_gap:[REDACTED_SOURCE]:source_pruned")
        );
        assert_eq!(
            value["health"]["source_sync_gaps"][1]["source_id"],
            REDACTED_SOURCE_MARKER
        );
    }

    #[test]
    fn render_pack_redacts_freeform_query_and_health_strings() {
        let home_path = "/home/alice/projects/private";
        let host = "alice-workstation.internal";
        let token = format!("sk-{}", "abcdefghijklmnopqrstuv");
        let plan = plan_answer_pack(request(vec![candidate(
            "health-redaction",
            "local",
            "/s/health.jsonl",
            10.0,
        )]))
        .unwrap();
        let mut req = render_request(PackRenderFormat::Json);
        req.query_text = format!("investigate {token} at {home_path}");
        req.normalized_query = req.query_text.clone();
        req.readiness.lexical_readiness = PackLexicalReadiness::Stale;
        req.readiness.index_generation = Some(format!("generation from {home_path}"));
        req.readiness.lock_state = Some(format!("writer lock held by {host}"));
        req.readiness.recommended_action = Some(format!("inspect {home_path} on {host}"));
        req.readiness.source_sync_gaps = vec![PackSourceSyncGap {
            source_id: host.to_string(),
            origin_kind: "ssh".to_string(),
            kind: PackSourceSyncGapKind::RemoteStale,
            lag_seconds: Some(60),
            last_synced_at_ms: Some(1_000_000),
            recommended_action: Some(format!("sync {home_path} from {host}")),
        }];
        req.effective = Some(serde_json::json!({
            "command": "pack",
            "query": req.query_text,
            "query_structure": format!("investigate AND {token}"),
            "db_path": format!("{home_path}/agent_search.db"),
            "filters": {"workspaces": [home_path]},
        }));

        let rendered = render_answer_pack(&plan, &req).unwrap();
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();

        for raw in [&token, home_path, host] {
            assert!(!rendered.contains(raw));
        }
        let effective = &value["_meta"]["effective"];
        assert_eq!(effective["command"], "pack");
        assert_eq!(effective["query"], value["query"]["text"]);
        assert_eq!(effective["db_path"], "[REDACTED_PATH]/agent_search.db");
        assert_eq!(
            effective["filters"]["workspaces"],
            serde_json::json!(["[REDACTED_PATH]/private"])
        );
        assert_eq!(
            value["query"]["text"],
            "investigate [REDACTED] at [REDACTED_PATH]/private"
        );
        assert_eq!(value["pack"]["title"], value["query"]["normalized"]);
        assert_eq!(
            value["health"]["source_sync_gaps"][0]["source_id"],
            REDACTED_SOURCE_MARKER
        );
        assert!(
            value["health"]["recommended_action"]
                .as_str()
                .unwrap()
                .contains("[REDACTED_PATH]/private")
        );
        assert!(
            value["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning == "privacy_redactions_applied")
        );
        assert!(
            value["privacy"]["redaction_counts"]["private_path"]
                .as_u64()
                .unwrap()
                >= 6
        );
    }

    #[test]
    fn a_credential_masked_by_search_is_reported_once() {
        let mut masked = candidate("masked", "local", "/s/masked.jsonl", 9.0);
        masked.excerpt = "header Authorization: [REDACTED]".to_string();
        let count = |candidate: PackCandidate| {
            let plan = plan_answer_pack(request(vec![candidate])).unwrap();
            let request = render_request(PackRenderFormat::Json);
            render_answer_pack_value(&plan, &request).unwrap()["privacy"]["redaction_counts"]
                ["secret"]
                .as_u64()
        };
        // Text that was already masked in the archive is nothing this pack hid.
        assert_eq!(count(masked.clone()), None);
        masked.credential_masked = true;
        assert_eq!(count(masked.clone()), Some(1));
        masked.excerpt.push_str(" password=hunter2hunter2");
        assert_eq!(count(masked), Some(1));
    }

    #[test]
    fn render_redacted_empty_pack_reports_privacy_counts() {
        let mut redacted = candidate("redacted", "local", "/s/redacted.jsonl", 9.0);
        redacted.excerpt = " \n\t ".to_string();
        let plan = plan_answer_pack(request(vec![redacted])).unwrap();
        let req = render_request(PackRenderFormat::Json);

        let value = render_answer_pack_value(&plan, &req).unwrap();

        assert_eq!(value["privacy"]["redaction_applied"], true);
        assert_eq!(value["privacy"]["redaction_counts"]["redacted_to_empty"], 1);
        assert_eq!(value["omitted"]["items"][0]["reason"], "redacted_to_empty");
        assert_eq!(
            value["warnings"],
            serde_json::json!([
                "no_evidence_found",
                "semantic_fallback_lexical",
                "privacy_redactions_applied"
            ])
        );
    }

    #[test]
    fn render_pack_protects_structured_queries_terms_and_retries_in_every_format() {
        let mut item = candidate("entry", "local", "/s/archive.jsonl", 10.0);
        item.excerpt = r#"{"pin":"orchidriver","title":"visiblecontext"}"#.into();
        item.matched_terms = vec!["cobaltnewt".into()];
        let plan = plan_answer_pack(request(vec![item])).unwrap();
        assert_eq!(plan.evidence.len(), 1);
        let mut req = render_request(PackRenderFormat::Json);
        req.query_text = r#"{"pin":"cobaltnewt","note":"visiblequery"}"#.into();
        req.normalized_query = "pin AND cobaltnewt AND note AND visiblequery".into();
        req.request_id = Some("DB_PASSWORD=rivercrossing".into());
        req.effective = Some(serde_json::json!({
            "query": req.query_text,
            "query_structure": crate::search::query::read_query(&req.query_text).structure,
        }));
        req.budget = timed_out_budget();
        req.budget.recommended_next_probe = Some(format!("cass pack '{}' --json", req.query_text));

        for format in [
            PackRenderFormat::Json,
            PackRenderFormat::CompactJson,
            PackRenderFormat::Jsonl,
            PackRenderFormat::Toon,
            PackRenderFormat::Markdown,
        ] {
            req.format = format;
            let rendered = render_answer_pack_without_trust_correlation(&plan, &req).unwrap();
            for marker in ["orchidriver", "cobaltnewt", "rivercrossing"] {
                assert!(!rendered.contains(marker), "{format:?} leaked {marker}");
            }
            assert!(rendered.contains("visiblecontext"), "{format:?}");
            assert!(rendered.contains("visiblequery"), "{format:?}");
        }
        let value = render_answer_pack_value(&plan, &req).unwrap();
        assert_eq!(value["privacy"]["redaction_applied"], true);
        assert_eq!(value["_meta"]["effective"]["query"], value["query"]["text"]);
        assert_eq!(value["query"]["normalized"], value["query"]["text"]);
        assert_eq!(value["pack"]["title"], value["query"]["normalized"]);
        assert_eq!(
            value["_meta"]["effective"]["query_structure"],
            REDACTED_VALUE_MARKER
        );
        assert!(value["budget"]["recommended_next_probe"].is_null());
        assert_eq!(value["evidence"][0]["matched_terms"], serde_json::json!([]));
        assert_eq!(
            value["evidence"][0]["citation"]["excerpt_sha256"],
            sha256_hex(value["evidence"][0]["excerpt"].as_str().unwrap())
        );
    }

    #[test]
    fn render_pack_preserves_clean_retries_and_omits_private_scope() {
        let plan = plan_answer_pack(request(Vec::new())).unwrap();
        let mut req = render_request(PackRenderFormat::Json);
        req.budget = timed_out_budget();
        let clean = "cass pack 'pack handoff' --sessions-from /tmp/ids --json";
        req.budget.recommended_next_probe = Some(clean.into());
        let value = render_answer_pack_value(&plan, &req).unwrap();
        assert_eq!(value["budget"]["recommended_next_probe"], clean);
        assert_eq!(value["_meta"]["request_id"], "req-1");

        req.budget.recommended_next_probe = Some(clean.replace("/tmp", "/home/alice"));
        let value = render_answer_pack_value(&plan, &req).unwrap();
        assert!(value["budget"]["recommended_next_probe"].is_null());
        assert_eq!(value["privacy"]["redaction_counts"]["private_path"], 1);

        req.effective = Some(serde_json::json!({
            "filters": {"workspaces": [r#"{"pin":"marigold"}"#]}
        }));
        req.budget.recommended_next_probe =
            Some(r#"cass pack handoff --workspace '{\"pin\":\"marigold\"}'"#.into());
        let value = render_answer_pack_value(&plan, &req).unwrap();
        assert!(value["budget"]["recommended_next_probe"].is_null());
        assert!(!value.to_string().contains("marigold"));
    }

    #[test]
    fn render_pack_redacts_api_keys_and_bearer_tokens_in_json_and_markdown() {
        let api_key = format!("sk-{}", "12345678901234567890");
        let bearer = "Bearer abcdefghijklmnopqrst";
        let mut secret = candidate("secret", "local", "/s/secret.jsonl", 10.0);
        secret.excerpt = format!("Use {api_key} and Authorization: {bearer}.");
        let plan = plan_answer_pack(request(vec![secret])).unwrap();
        let json_req = render_request(PackRenderFormat::Json);
        let markdown_req = render_request(PackRenderFormat::Markdown);

        let json_rendered = render_answer_pack(&plan, &json_req).unwrap();
        let markdown_rendered = render_answer_pack(&plan, &markdown_req).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json_rendered).unwrap();

        assert!(!json_rendered.contains(&api_key));
        assert!(!json_rendered.contains(bearer));
        assert!(!markdown_rendered.contains(&api_key));
        assert!(!markdown_rendered.contains(bearer));
        assert!(json_rendered.contains(REDACTED_VALUE_MARKER));
        assert!(markdown_rendered.contains(REDACTED_VALUE_MARKER));
        assert_eq!(value["privacy"]["redaction_applied"], true);
        assert_eq!(value["privacy"]["redaction_counts"]["secret"], 1);
        assert_eq!(value["evidence"][0]["redactions"][0]["kind"], "secret");
        let emitted_excerpt = value["evidence"][0]["excerpt"].as_str().unwrap();
        assert_ne!(emitted_excerpt, plan.evidence[0].candidate.excerpt);
        assert_eq!(emitted_excerpt, plan.evidence[0].excerpt);
        let emitted_digest = <sha2::Sha256 as sha2::Digest>::digest(emitted_excerpt.as_bytes());
        assert_eq!(
            hex::decode(
                value["evidence"][0]["citation"]["excerpt_sha256"]
                    .as_str()
                    .unwrap()
            )
            .unwrap(),
            emitted_digest.to_vec(),
            "the citation hash must verify the bytes the consumer actually receives"
        );
    }

    #[test]
    fn pack_redacts_credentials_before_excerpt_truncation() {
        let mut secret = candidate("cut-secret", "local", "/s/cut-secret.jsonl", 10.0);
        secret.excerpt = format!(
            "{} sk-12345678901234567890 trailing context",
            "x".repeat(68)
        );
        let mut request = request(vec![secret]);
        request.limits.max_excerpt_chars = 80;
        let plan = plan_answer_pack(request).unwrap();
        assert_eq!(plan.evidence.len(), 1);
        for format in [PackRenderFormat::Json, PackRenderFormat::Markdown] {
            let mut render_request = render_request(format);
            render_request.limits.max_excerpt_chars = 80;
            let output = render_answer_pack(&plan, &render_request).unwrap();
            assert!(!output.contains("sk-12345"), "partial credential leaked");
        }
        let excerpt = &plan.evidence[0].excerpt;
        assert!(!excerpt.contains("sk-"));
        assert!(excerpt.chars().count() <= 80);
        assert!(plan.evidence[0].excerpt_truncated);
        let value =
            render_answer_pack_value(&plan, &render_request(PackRenderFormat::Json)).unwrap();
        assert_eq!(value["privacy"]["redaction_counts"]["secret"], 1);
    }

    #[test]
    fn pack_shows_text_masked_at_indexing_without_masking_it_again() {
        let mut item = candidate("masked", "local", "/s/masked.jsonl", 10.0);
        item.excerpt = "header was Authorization: [REDACTED] in the log".into();
        let expected = item.excerpt.clone();
        let plan = plan_answer_pack(request(vec![item])).unwrap();
        assert_eq!(plan.evidence[0].excerpt, expected);
        let value =
            render_answer_pack_value(&plan, &render_request(PackRenderFormat::Json)).unwrap();
        assert_eq!(value["evidence"][0]["excerpt"], expected);
        assert!(value["privacy"]["redaction_counts"].get("secret").is_none());
    }

    #[test]
    fn pack_budgets_emitted_text_after_redaction_expansion_and_unicode() {
        for max_excerpt_chars in [80, 8_000] {
            let candidates = (0..8)
                .map(|index| {
                    let mut item = candidate(
                        &format!("expanded-{index}"),
                        "local",
                        &format!("/s/expanded-{index}.jsonl"),
                        10.0,
                    );
                    item.excerpt = format!("{}界e\u{301}{index}", "~/x ".repeat(100));
                    item
                })
                .collect();
            let mut request = request(candidates);
            request.limits.max_tokens = 1_024;
            request.limits.max_excerpt_chars = max_excerpt_chars;
            let plan = plan_answer_pack(request).unwrap();
            assert!(!plan.evidence.is_empty());
            let value =
                render_answer_pack_value(&plan, &render_request(PackRenderFormat::Json)).unwrap();
            let mut emitted_total = 0;
            for item in value["evidence"].as_array().unwrap() {
                let excerpt = item["excerpt"].as_str().unwrap();
                assert!(!excerpt.contains("~/x"));
                assert!(excerpt.chars().count() <= max_excerpt_chars);
                let estimated = excerpt.chars().count().div_ceil(4);
                assert_eq!(item["estimated_tokens"], estimated);
                assert_eq!(item["selection"]["token_cost"], estimated);
                emitted_total += estimated;
            }
            assert_eq!(value["limits"]["estimated_tokens"], emitted_total);
            assert_eq!(plan.estimated_tokens, emitted_total);
            assert!(emitted_total <= plan.diagnostics.budget.evidence_tokens);
        }
    }

    #[test]
    fn render_pack_lists_omitted_candidates_within_the_omitted_budget() {
        // Twelve sessions against max_sessions 8: four or more are omitted.
        // The minimum 1,024-token budget leaves 104 tokens for the omitted
        // list, room for two of these long-path items (~50 tokens each),
        // while count still reports them all.
        let long = "/work/a/very/long/session/path/that/costs/tokens/to/list";
        let candidates = (0..12)
            .map(|i| {
                let mut item = candidate(
                    &format!("c{i}"),
                    "local",
                    &format!("{long}/{i}.jsonl"),
                    1.0 - f64::from(i) / 100.0,
                );
                item.content_hash = format!("hash{i}");
                item.span_hash = format!("span{i}");
                item
            })
            .collect();
        let plan = plan_answer_pack(request(candidates)).unwrap();
        assert!(plan.omitted.len() >= 4, "{:?}", plan.omitted);
        let budget = plan.diagnostics.budget.omitted_tokens;
        assert_eq!(budget, 104);

        let render = render_request(PackRenderFormat::Json);
        let value: serde_json::Value =
            serde_json::from_str(&render_answer_pack(&plan, &render).unwrap()).unwrap();
        let items = value["omitted"]["items"].as_array().unwrap();
        assert_eq!(value["omitted"]["count"], plan.omitted.len());
        assert!(items.len() < plan.omitted.len());
        let listed: usize = items
            .iter()
            .map(|item| estimated_tokens(&serde_json::to_string(item).unwrap()))
            .sum();
        assert!(listed <= budget, "{listed} > {budget}");

        let markdown =
            render_answer_pack(&plan, &render_request(PackRenderFormat::Markdown)).unwrap();
        let unlisted = plan.omitted.len() - items.len();
        assert!(
            markdown.contains(&format!("- and {unlisted} more")),
            "{markdown}"
        );

        // The same plan at the default 12k budget lists every omission.
        let (all, _) = rendered_omitted_items(&plan.omitted, 1_200);
        assert_eq!(all.len(), plan.omitted.len());
    }

    #[test]
    fn render_pack_redacts_home_directory_paths_in_evidence_and_omitted_output() {
        use pulldown_cmark::{Event, Parser};

        let source_path = "/home/alice/projects/private/session.jsonl";
        let duplicate_path = "/Users/alice/projects/private/duplicate.jsonl";
        let mut first = candidate("private-path", "local", source_path, 10.0);
        first.workspace = "/home/alice/projects/private".to_string();
        first.workspace_original = Some("/home/alice/projects/private".to_string());
        first.excerpt = format!("Open {source_path} before reading ~/notes/private.md");
        let mut duplicate = candidate("duplicate-private-path", "local", duplicate_path, 9.0);
        duplicate.candidate_id = format!("old-laptop:{duplicate_path}:10");
        duplicate.content_hash = first.content_hash.clone();
        let plan = plan_answer_pack(request(vec![first, duplicate])).unwrap();
        let json_req = render_request(PackRenderFormat::Json);
        let markdown_req = render_request(PackRenderFormat::Markdown);

        let json_rendered = render_answer_pack(&plan, &json_req).unwrap();
        let markdown_rendered = render_answer_pack(&plan, &markdown_req).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json_rendered).unwrap();
        let markdown_text = Parser::new(&markdown_rendered)
            .filter_map(|event| match event {
                Event::Text(text) | Event::Code(text) => Some(text),
                _ => None,
            })
            .fold(String::new(), |mut output, text| {
                output.push_str(&text);
                output
            });

        for raw in ["/home/alice", "/Users/alice", "~/notes", "old-laptop"] {
            assert!(!json_rendered.contains(raw));
            assert!(!markdown_rendered.contains(raw));
            assert!(!markdown_text.contains(raw));
        }
        assert_eq!(
            value["evidence"][0]["citation"]["source_path"],
            "[REDACTED_PATH]/session.jsonl"
        );
        assert_eq!(
            value["omitted"]["items"][0]["source_path"],
            "[REDACTED_PATH]/duplicate.jsonl"
        );
        assert!(
            value["omitted"]["items"][0]["candidate_id"]
                .as_str()
                .unwrap()
                .starts_with("omitted_")
        );
        assert!(markdown_text.contains("[REDACTED_PATH]/session.jsonl"));
        assert!(markdown_text.contains("[REDACTED_PATH]/duplicate.jsonl"));
        assert_eq!(value["privacy"]["redaction_applied"], true);
        assert!(
            value["privacy"]["redaction_counts"]["private_path"]
                .as_u64()
                .unwrap()
                >= 2
        );
        assert_eq!(value["privacy"]["redaction_counts"]["candidate_id"], 1);
    }

    #[test]
    fn render_pack_redacts_remote_host_details_from_citation_contract() {
        let mut remote = candidate(
            "remote-host",
            "alice-workstation.internal",
            "/s/remote.jsonl",
            10.0,
        );
        remote.origin_kind = "ssh".to_string();
        remote.origin_host = Some("alice@workstation.internal".to_string());
        let plan = plan_answer_pack(request(vec![remote])).unwrap();
        let req = render_request(PackRenderFormat::Json);

        let rendered = render_answer_pack(&plan, &req).unwrap();
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();

        assert!(!rendered.contains("alice-workstation.internal"));
        assert!(!rendered.contains("alice@workstation.internal"));
        assert_eq!(
            value["evidence"][0]["citation"]["source_id"],
            REDACTED_SOURCE_MARKER
        );
        assert_eq!(
            value["evidence"][0]["citation"]["origin_host"],
            REDACTED_REMOTE_HOST_MARKER
        );
        assert_eq!(value["privacy"]["redaction_counts"]["remote_host"], 2);
    }

    #[test]
    fn render_pack_redacts_encrypted_payload_material() {
        let payload = "encrypted_payload_material=abcdef0123456789abcdef0123456789";
        let mut encrypted = candidate("encrypted", "local", "/s/chatgpt.jsonl", 10.0);
        encrypted.agent = "chatgpt".to_string();
        encrypted.excerpt = format!("Skipped encrypted ChatGPT block: {payload}.");
        let plan = plan_answer_pack(request(vec![encrypted])).unwrap();
        let json_req = render_request(PackRenderFormat::Json);
        let markdown_req = render_request(PackRenderFormat::Markdown);

        let json_rendered = render_answer_pack(&plan, &json_req).unwrap();
        let markdown_rendered = render_answer_pack(&plan, &markdown_req).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json_rendered).unwrap();

        assert!(!json_rendered.contains(payload));
        assert!(!markdown_rendered.contains(payload));
        assert!(json_rendered.contains(REDACTED_ENCRYPTED_PAYLOAD_MARKER));
        assert!(markdown_rendered.contains(REDACTED_ENCRYPTED_PAYLOAD_MARKER));
        assert_eq!(value["privacy"]["redaction_counts"]["encrypted_payload"], 1);
        assert_eq!(
            value["evidence"][0]["redactions"][0]["replacement"],
            REDACTED_ENCRYPTED_PAYLOAD_MARKER
        );
    }

    #[test]
    fn render_toon_matches_existing_toon_encoder() {
        let plan = plan_answer_pack(request(vec![candidate(
            "toon",
            "local",
            "/s/toon.jsonl",
            10.0,
        )]))
        .unwrap();
        let req = render_request(PackRenderFormat::Toon);
        let value = render_answer_pack_value(&plan, &req).unwrap();

        let rendered = render_answer_pack(&plan, &req).unwrap();

        assert_eq!(
            rendered,
            toon::encode(value, Some(pack_toon_encode_options()))
        );
    }

    #[test]
    fn empty_corpus_returns_empty_plan() {
        let plan = plan_answer_pack(request(Vec::new())).unwrap();

        assert_eq!(plan.candidate_count, 0);
        assert_eq!(plan.selected_evidence_count, 0);
        assert_eq!(plan.diagnostics.candidate_fetch_limit, 192);
        assert!(plan.evidence.is_empty());
        assert!(plan.omitted.is_empty());
    }

    #[test]
    fn budget_fallback_preserves_candidate_count_with_normal_diagnostics() {
        let limits = PackPlannerLimits {
            max_tokens: 20_000,
            max_sessions: 2,
            max_evidence: 3,
            context_lines: 5,
            max_excerpt_chars: 800,
        };
        let normal_plan = plan_answer_pack(PackPlanRequest {
            limits: limits.clone(),
            ..PackPlanRequest::default()
        })
        .unwrap();
        let fallback = budget_fallback_answer_pack(&limits, usize::MAX).unwrap();

        assert_eq!(fallback.candidate_count, usize::MAX);
        assert_eq!(fallback.selected_evidence_count, 0);
        assert_eq!(fallback.selected_session_count, 0);
        assert_eq!(fallback.estimated_tokens, 0);
        assert_eq!(fallback.diagnostics, normal_plan.diagnostics);
        assert!(fallback.evidence.is_empty());
        assert!(fallback.omitted.is_empty());
    }

    #[test]
    fn budget_fallback_rejects_invalid_limits() {
        let limits = PackPlannerLimits {
            max_tokens: 1_023,
            ..PackPlannerLimits::default()
        };
        let error = budget_fallback_answer_pack(&limits, 17).unwrap_err();

        assert_eq!(error.field, "max_tokens");
        assert_eq!(error.value, 1_023);
        assert_eq!(error.min, 1_024);
        assert_eq!(error.max, 200_000);
    }

    #[test]
    fn candidate_fetch_limit_matches_contract_formula() {
        let mut limits = PackPlannerLimits {
            max_tokens: 12_000,
            max_sessions: 2,
            max_evidence: 3,
            context_lines: 3,
            max_excerpt_chars: 1_600,
        };

        assert_eq!(pack_candidate_fetch_limit(&limits).unwrap(), 64);

        limits.max_sessions = 20;
        assert_eq!(pack_candidate_fetch_limit(&limits).unwrap(), 320);

        limits.max_sessions = 64;
        limits.max_evidence = 256;
        assert_eq!(
            pack_candidate_fetch_limit(&limits).unwrap(),
            PACK_CANDIDATE_LIMIT_CAP
        );
    }

    #[test]
    fn token_budget_reserves_documented_sections() {
        let budget = pack_planner_budget(&PackPlannerLimits {
            max_tokens: 12_000,
            max_sessions: 8,
            max_evidence: 24,
            context_lines: 3,
            max_excerpt_chars: 1_600,
        })
        .unwrap();

        assert_eq!(budget.metadata_tokens, 1_800);
        assert_eq!(budget.outline_tokens, 1_800);
        assert_eq!(budget.evidence_tokens, 7_200);
        assert_eq!(budget.omitted_tokens, 1_200);
        assert_eq!(budget.max_output_tokens_with_overflow, 12_600);
        assert_eq!(
            budget.metadata_tokens
                + budget.outline_tokens
                + budget.evidence_tokens
                + budget.omitted_tokens,
            budget.max_tokens
        );
    }

    #[test]
    fn duplicate_content_is_omitted_after_first_selection() {
        let first = candidate("a", "local", "/s/a.jsonl", 10.0);
        let mut duplicate = candidate("b", "local", "/s/b.jsonl", 9.0);
        duplicate.content_hash = first.content_hash.clone();

        let plan = plan_answer_pack(request(vec![first, duplicate])).unwrap();

        assert_eq!(plan.selected_evidence_count, 1);
        assert_eq!(plan.omitted.len(), 1);
        assert_eq!(plan.omitted[0].reason, PackOmittedReason::DuplicateContent);
    }

    #[test]
    fn duplicate_span_and_overlapping_ranges_are_omitted_once() {
        let span_source = candidate("span-source", "local", "/s/span.jsonl", 10.0);
        let mut span_duplicate = candidate("span-dup", "remote", "/s/other.jsonl", 9.0);
        span_duplicate.span_hash = span_source.span_hash.clone();

        let range_source = candidate("range-source", "local", "/s/range.jsonl", 8.0);
        let mut range_duplicate = candidate("range-dup", "local", "/s/range.jsonl", 7.0);
        range_duplicate.line_start = Some(11);
        range_duplicate.line_end = Some(14);

        let plan = plan_answer_pack(request(vec![
            span_source,
            span_duplicate,
            range_source,
            range_duplicate,
        ]))
        .unwrap();

        let omitted_ids: Vec<_> = plan
            .omitted
            .iter()
            .map(|omitted| (omitted.candidate_id.as_str(), omitted.reason))
            .collect();
        assert_eq!(
            omitted_ids,
            vec![
                ("span-dup", PackOmittedReason::DuplicateContent),
                ("range-dup", PackOmittedReason::DuplicateContent),
            ]
        );
    }

    #[test]
    fn unavailable_and_redacted_empty_candidates_are_omitted_once() {
        let mut unavailable = candidate("unavailable", "remote", "/s/down.jsonl", 10.0);
        unavailable.source_readiness = PackSourceReadiness::Unavailable;
        let mut redacted = candidate("redacted", "local", "/s/redacted.jsonl", 9.0);
        redacted.excerpt = " \n\t ".to_string();

        let plan = plan_answer_pack(request(vec![unavailable, redacted])).unwrap();

        assert!(plan.evidence.is_empty());
        let omitted_reasons: Vec<_> = plan
            .omitted
            .iter()
            .map(|omitted| (omitted.candidate_id.as_str(), omitted.reason))
            .collect();
        assert_eq!(
            omitted_reasons,
            vec![
                ("unavailable", PackOmittedReason::SourceUnavailable),
                ("redacted", PackOmittedReason::RedactedToEmpty),
            ]
        );
    }

    #[test]
    fn exact_token_budget_boundary_selects_until_budget_exhausted() {
        let mut first = candidate("a", "local", "/s/a.jsonl", 10.0);
        first.excerpt = "12345678".to_string();
        let mut second = candidate("b", "remote", "/s/b.jsonl", 9.0);
        second.excerpt = "abcdefgh".to_string();

        let mut req = request(vec![first, second]);
        req.limits.max_tokens = 1_024;
        req.limits.max_excerpt_chars = 4_096;
        let evidence_budget = pack_planner_budget(&req.limits).unwrap().evidence_tokens;
        req.candidates[0].excerpt = "x".repeat(evidence_budget * TOKEN_ESTIMATE_CHARS_PER_TOKEN);
        req.candidates[1].excerpt = "y".repeat(4);

        let plan = plan_answer_pack(req).unwrap();

        assert_eq!(plan.selected_evidence_count, 1);
        assert_eq!(plan.estimated_tokens, evidence_budget);
        assert_eq!(
            plan.omitted[0].reason,
            PackOmittedReason::TokenBudgetExhausted
        );
    }

    #[test]
    fn oversized_high_score_candidate_is_shortened_before_lower_ranked_evidence() {
        let mut oversized = candidate("oversized", "local", "/s/oversized.jsonl", 10.0);
        let mut fitting = candidate("fit", "remote", "/s/fit.jsonl", 9.0);

        let mut req = request(vec![oversized.clone(), fitting.clone()]);
        req.limits.max_excerpt_chars = 8_000;
        let evidence_budget = pack_planner_budget(&req.limits).unwrap().evidence_tokens;
        oversized.excerpt = "x".repeat((evidence_budget + 1) * TOKEN_ESTIMATE_CHARS_PER_TOKEN);
        fitting.excerpt = "y".repeat(TOKEN_ESTIMATE_CHARS_PER_TOKEN);
        req.candidates = vec![oversized.clone(), fitting];

        let plan = plan_answer_pack(req).unwrap();

        let selected = &plan.evidence[0];
        assert_eq!(selected.candidate, oversized);
        assert_eq!(selected.id, evidence_id(&oversized));
        assert_eq!(selected.estimated_tokens, evidence_budget);
        assert_eq!(selected.selection.token_cost, evidence_budget);
        assert!(selected.excerpt_truncated);
        assert_eq!(
            selected.excerpt,
            format!("{}...", "x".repeat(evidence_budget * 4 - 3))
        );
        assert_eq!(plan.omitted.len(), 1);
        assert_eq!(plan.omitted[0].candidate_id, "fit");
        assert_eq!(
            plan.omitted[0].reason,
            PackOmittedReason::TokenBudgetExhausted
        );
    }

    #[test]
    fn final_output_reduction_preserves_citations_and_reconciles_dropped_evidence() {
        let first = candidate("first", "local", "/s/first.jsonl", 10.0);
        let mut last = candidate("last", "remote", "/s/last.jsonl", 9.0);
        last.excerpt = "界😀e\u{301}".repeat(20);
        let mut plan = plan_answer_pack(request(vec![first, last.clone()])).unwrap();
        let original_first = plan.evidence[0].clone();
        let original_last_id = plan.evidence[1].id.clone();
        assert!(plan.reduce_for_output_budget(10_000, true));
        assert_eq!(plan.evidence[0], original_first);
        assert_eq!(plan.evidence[1].candidate, last);
        assert_eq!(plan.evidence[1].id, original_last_id);
        assert_eq!(plan.evidence[1].excerpt, "界...");
        assert_eq!(plan.evidence[1].estimated_tokens, 1);
        assert_eq!(plan.evidence[1].selection.token_cost, 1);
        assert_eq!(plan.estimated_tokens, original_first.estimated_tokens + 1);
        assert!(plan.omitted.is_empty());

        assert!(plan.reduce_for_output_budget(10_000, true));
        assert_eq!(plan.evidence, vec![original_first.clone()]);
        assert_eq!(plan.selected_evidence_count, 1);
        assert_eq!(plan.selected_session_count, 1);
        assert_eq!(plan.estimated_tokens, original_first.estimated_tokens);
        assert_eq!(plan.omitted.len(), 1);
        assert_eq!(plan.omitted[0].candidate_id, last.candidate_id);
        assert_eq!(
            plan.omitted[0].reason,
            PackOmittedReason::TokenBudgetExhausted
        );
        let rendered = render_answer_pack_value_without_trust_correlation(
            &plan,
            &render_request(PackRenderFormat::Json),
        )
        .unwrap();
        assert_eq!(
            rendered["pack"]["answer_outline"].as_array().unwrap().len(),
            1
        );
        assert_eq!(
            rendered["pack"]["handoff"][0]["evidence_ids"][0],
            original_first.id
        );
        assert_eq!(
            rendered["pack"]["source_summary"].as_array().unwrap().len(),
            1
        );

        assert!(plan.reduce_for_output_budget(10_000, true));
        assert!(!plan.reduce_for_output_budget(10_000, true));
        assert_eq!(plan.evidence.len(), 1, "required evidence cannot disappear");
        assert!(plan.reduce_for_output_budget(10_000, false));
        assert!(plan.evidence.is_empty());
        assert_eq!(plan.selected_session_count, 0);
        assert_eq!(plan.selected_evidence_count, 0);
        assert_eq!(plan.estimated_tokens, 0);
        assert_eq!(plan.omitted.len(), 2);
        assert!(!plan.reduce_for_output_budget(10_000, false));
    }

    #[test]
    fn final_output_reduction_drops_whitespace_prefix_without_fabricating_text() {
        let mut item = candidate("space", "local", "/s/space.jsonl", 10.0);
        item.excerpt = " \t\n meaningful text".to_string();
        let mut plan = plan_answer_pack(request(vec![item])).unwrap();
        let before = plan.clone();
        assert!(!plan.reduce_for_output_budget(10_000, true));
        assert_eq!(plan, before);
        assert!(plan.reduce_for_output_budget(10_000, false));
        assert!(plan.evidence.is_empty());
        assert_eq!(plan.omitted.len(), 1);
    }

    #[test]
    fn budget_truncation_uses_remaining_tokens_and_preserves_unicode_citations() {
        for remaining_tokens in [1, 2, 20] {
            let mut first = candidate("first", "local", "/s/first.jsonl", 10.0);
            let mut second = candidate("second", "remote", "/s/second.jsonl", 9.0);
            let mut req = request(Vec::new());
            req.limits.max_excerpt_chars = 8_000;
            let budget = pack_planner_budget(&req.limits).unwrap().evidence_tokens;
            first.excerpt = "x".repeat((budget - remaining_tokens) * 4);
            second.excerpt = "界😀e\u{301}".repeat(100);
            req.candidates = vec![first, second.clone()];

            let plan = plan_answer_pack(req).unwrap();
            assert_eq!(plan.evidence.len(), 2);
            let selected = &plan.evidence[1];
            let expected: String = second
                .excerpt
                .chars()
                .take(remaining_tokens * 4 - 3)
                .collect();
            assert_eq!(selected.excerpt, format!("{expected}..."));
            assert!(selected.excerpt_truncated);
            assert_eq!(selected.candidate, second);
            assert_eq!(selected.id, evidence_id(&second));
            assert_eq!(selected.estimated_tokens, remaining_tokens);
            assert_eq!(selected.selection.token_cost, remaining_tokens);
            assert_eq!(plan.estimated_tokens, budget);
            assert!(plan.omitted.is_empty());
        }
    }

    #[test]
    fn budget_truncation_does_not_replace_source_text_with_only_an_ellipsis() {
        let mut first = candidate("first", "local", "/s/first.jsonl", 10.0);
        let mut whitespace = candidate("whitespace", "remote", "/s/space.jsonl", 9.0);
        let mut req = request(Vec::new());
        req.limits.max_excerpt_chars = 8_000;
        let budget = pack_planner_budget(&req.limits).unwrap().evidence_tokens;
        first.excerpt = "x".repeat((budget - 1) * 4);
        whitespace.excerpt = " \t\n meaningful evidence".to_string();
        req.candidates = vec![first, whitespace];

        let plan = plan_answer_pack(req).unwrap();
        assert_eq!(plan.evidence.len(), 1);
        assert!(!plan.evidence[0].excerpt_truncated);
        assert_eq!(plan.estimated_tokens, budget - 1);
        assert_eq!(plan.omitted.len(), 1);
        assert_eq!(plan.omitted[0].candidate_id, "whitespace");
        assert_eq!(
            plan.omitted[0].reason,
            PackOmittedReason::TokenBudgetExhausted
        );
    }

    #[test]
    fn source_diversity_changes_second_pick() {
        let first = candidate("a", "local", "/s/a.jsonl", 10.0);
        let same_source = candidate("b", "local", "/s/b.jsonl", 9.9);
        let different_source = candidate("c", "remote", "/s/c.jsonl", 9.9);

        let mut req = request(vec![first, same_source, different_source]);
        req.limits.max_evidence = 2;

        let plan = plan_answer_pack(req).unwrap();

        assert_eq!(plan.evidence[0].candidate.candidate_id, "a");
        assert_eq!(plan.evidence[1].candidate.candidate_id, "c");
    }

    #[test]
    fn session_cap_omits_new_sessions_but_allows_existing_session_evidence() {
        let first = candidate("a", "local", "/s/a.jsonl", 10.0);
        let mut same_session = candidate("b", "local", "/s/a.jsonl", 9.0);
        same_session.line_start = Some(20);
        same_session.line_end = Some(22);
        let new_session = candidate("c", "remote", "/s/c.jsonl", 8.0);

        let mut req = request(vec![first, same_session, new_session]);
        req.limits.max_sessions = 1;
        req.limits.max_evidence = 3;

        let plan = plan_answer_pack(req).unwrap();

        let selected_ids: Vec<_> = plan
            .evidence
            .iter()
            .map(|evidence| evidence.candidate.candidate_id.as_str())
            .collect();
        assert_eq!(selected_ids, vec!["a", "b"]);
        assert_eq!(plan.omitted.len(), 1);
        assert_eq!(plan.omitted[0].candidate_id, "c");
        assert_eq!(
            plan.omitted[0].reason,
            PackOmittedReason::MaxSessionsReached
        );
    }

    #[test]
    fn evidence_cap_omits_remaining_candidates_once() {
        let first = candidate("a", "local", "/s/a.jsonl", 10.0);
        let second = candidate("b", "remote", "/s/b.jsonl", 9.0);
        let third = candidate("c", "remote", "/s/c.jsonl", 8.0);

        let mut req = request(vec![first, second, third]);
        req.limits.max_evidence = 1;

        let plan = plan_answer_pack(req).unwrap();

        assert_eq!(plan.evidence.len(), 1);
        assert_eq!(plan.evidence[0].candidate.candidate_id, "a");
        let omitted_reasons: Vec<_> = plan
            .omitted
            .iter()
            .map(|omitted| (omitted.candidate_id.as_str(), omitted.reason))
            .collect();
        assert_eq!(
            omitted_reasons,
            vec![
                ("b", PackOmittedReason::MaxEvidenceReached),
                ("c", PackOmittedReason::MaxEvidenceReached),
            ]
        );
    }

    #[test]
    fn strict_freshness_omits_stale_or_unknown_timestamps() {
        let mut stale = candidate("old", "local", "/s/old.jsonl", 10.0);
        stale.created_at_ms = Some(0);
        let mut unknown = candidate("unknown", "remote", "/s/unknown.jsonl", 9.0);
        unknown.created_at_ms = None;

        let mut req = request(vec![stale, unknown]);
        req.freshness_policy = PackFreshnessPolicy::Strict;
        req.freshness_window_seconds = 60;

        let plan = plan_answer_pack(req).unwrap();

        assert!(plan.evidence.is_empty());
        assert_eq!(plan.omitted.len(), 2);
        assert!(
            plan.omitted
                .iter()
                // ubs:ignore — compares a public omission enum, not secret material.
                .all(|omitted| omitted.reason == PackOmittedReason::StaleUnderStrictPolicy)
        );
    }

    #[test]
    fn null_timestamps_sort_last_when_scores_tie() {
        let mut unknown = candidate("unknown", "a", "/a.jsonl", 1.0);
        unknown.created_at_ms = None;
        let mut timestamped = candidate("timestamped", "z", "/z.jsonl", 1.0);
        timestamped.created_at_ms = Some(1_000_000);

        let mut req = request(vec![unknown, timestamped]);
        req.freshness_policy = PackFreshnessPolicy::AllowStale;

        let plan = plan_answer_pack(req).unwrap();

        assert_eq!(plan.evidence[0].candidate.candidate_id, "timestamped");
    }

    #[test]
    fn freshness_policy_scores_unknown_timestamps_explicitly() {
        let mut unknown = candidate("unknown", "local", "/s/unknown.jsonl", 1.0);
        unknown.created_at_ms = None;
        let mut req = request(vec![unknown.clone()]);

        req.freshness_policy = PackFreshnessPolicy::PreferRecent;
        assert_eq!(freshness_score(&unknown, &req), 0.25);

        req.freshness_policy = PackFreshnessPolicy::AllowStale;
        assert_eq!(freshness_score(&unknown, &req), 1.0);

        req.freshness_policy = PackFreshnessPolicy::Strict;
        assert_eq!(freshness_score(&unknown, &req), 0.0);
    }

    #[test]
    fn lexical_score_drives_relevance_when_semantic_is_absent() {
        let plan =
            plan_answer_pack(request(vec![candidate("a", "local", "/s/a.jsonl", 7.0)])).unwrap();

        assert_eq!(plan.selected_evidence_count, 1);
        assert!(plan.evidence[0].selection.relevance_score > 0.0);
    }

    #[test]
    fn stable_tie_breaks_do_not_depend_on_input_order() {
        let mut later_path = candidate("z", "remote", "/z.jsonl", 1.0);
        later_path.line_start = Some(50);
        let mut earlier_path = candidate("a", "local", "/a.jsonl", 1.0);
        earlier_path.line_start = Some(50);

        let left =
            plan_answer_pack(request(vec![later_path.clone(), earlier_path.clone()])).unwrap();
        let right = plan_answer_pack(request(vec![earlier_path, later_path])).unwrap();

        assert_eq!(left.evidence[0].candidate.source_path, "/a.jsonl");
        assert_eq!(right.evidence[0].candidate.source_path, "/a.jsonl");
    }

    #[test]
    fn stable_ordering_keeps_cursor_like_page_boundaries() {
        let candidates = vec![
            candidate("e", "remote", "/e.jsonl", 1.0),
            candidate("b", "remote", "/b.jsonl", 1.0),
            candidate("d", "remote", "/d.jsonl", 1.0),
            candidate("a", "remote", "/a.jsonl", 1.0),
            candidate("c", "remote", "/c.jsonl", 1.0),
        ];
        let mut reversed = candidates.clone();
        reversed.reverse();

        let left = plan_answer_pack(request(candidates)).unwrap();
        let right = plan_answer_pack(request(reversed)).unwrap();
        let left_ids: Vec<_> = left
            .evidence
            .iter()
            .map(|evidence| evidence.candidate.candidate_id.as_str())
            .collect();
        let right_ids: Vec<_> = right
            .evidence
            .iter()
            .map(|evidence| evidence.candidate.candidate_id.as_str())
            .collect();

        assert_eq!(
            left_ids.chunks(2).collect::<Vec<_>>(),
            right_ids.chunks(2).collect::<Vec<_>>()
        );
    }

    #[test]
    fn omitted_reasons_serialize_to_documented_snake_case() {
        let reasons = [
            (
                PackOmittedReason::TokenBudgetExhausted,
                "token_budget_exhausted",
            ),
            (
                PackOmittedReason::MaxSessionsReached,
                "max_sessions_reached",
            ),
            (
                PackOmittedReason::MaxEvidenceReached,
                "max_evidence_reached",
            ),
            (PackOmittedReason::DuplicateContent, "duplicate_content"),
            (
                PackOmittedReason::SameSessionLowerRank,
                "same_session_lower_rank",
            ),
            (
                PackOmittedReason::StaleUnderStrictPolicy,
                "stale_under_strict_policy",
            ),
            (PackOmittedReason::SourceUnavailable, "source_unavailable"),
            (PackOmittedReason::RedactedToEmpty, "redacted_to_empty"),
            (PackOmittedReason::FieldMaskExcluded, "field_mask_excluded"),
            (
                PackOmittedReason::ContextNotSelected,
                "context_not_selected",
            ),
        ];

        for (reason, expected) in reasons {
            assert_eq!(serde_json::to_value(reason).unwrap(), expected);
        }
    }
}

//! Bead-scoped context pack selection under a token budget.
//!
//! Given a candidate set of evidence refs for one bead or work-packet (prior
//! sessions, source snippets, closeout notes, failed commands, docs, proof
//! artifacts), select the smallest useful subset that fits a token budget,
//! ranking by relevance, freshness, authority, and privacy risk.
//!
//! This deliberately does **not** duplicate the answer-pack renderer in
//! [`crate::search::pack_planner`]; it operates on already-extracted,
//! metadata-first candidate refs from fixtures or verified archive hits and emits a
//! deterministic selection plan: selected refs with per-item inclusion
//! rationale, excluded high-privacy-risk refs, budget-omitted refs, full budget
//! accounting, and graceful-degradation notes when search assets or semantic
//! models are unavailable.
//!
//! Guarantees:
//! * Read-only and deterministic: ordering is by integer score then id, never
//!   float-comparison dependent. Freshness uses one observation time per
//!   request or the fixture's `now_ms`.
//! * Privacy-first: high privacy-risk candidates are excluded before selection
//!   and never contribute an excerpt to the output. Unknown explicit privacy
//!   labels are excluded too. The entire emitted payload, including identifiers
//!   and omitted/degraded metadata, passes through the swarm-evidence redactor.

use std::path::PathBuf;
use std::time::Instant;

use chrono::Utc;
use serde_json::{Value, json};

use crate::search::privacy::PrivacySnapshot;
use crate::search::query::{SearchFilters, SearchHit, SearchMode};
use crate::sources::provenance::SourceFilter;

/// Schema identifier for the context pack payload.
pub const SCHEMA_VERSION: &str = "cass.swarm.context_pack.v1";

/// Default token budget when the fixture does not pin one.
pub const DEFAULT_TOKEN_BUDGET: u64 = 2_000;

/// Characters per token for the shared chars/4 estimate (matches pack_planner).
const CHARS_PER_TOKEN: u64 = 4;

/// Per-ref metadata overhead added to every candidate's token cost.
const REF_METADATA_TOKENS: u64 = 8;

/// Tokens reserved for the pack envelope (summary + accounting) before
/// selecting evidence.
const RESERVED_ENVELOPE_TOKENS: u64 = 64;

/// Recognized candidate kinds. Unknown kinds are preserved verbatim but scored
/// with the lowest authority floor.
const KNOWN_KINDS: &[&str] = &[
    "prior_session",
    "source_snippet",
    "closeout_note",
    "failed_command",
    "doc",
    "proof_artifact",
];

// Scoring weights (sum to 100; integer math keeps ordering deterministic).
const WEIGHT_RELEVANCE: u64 = 50;
const WEIGHT_FRESHNESS: u64 = 30;
const WEIGHT_AUTHORITY: u64 = 20;

#[derive(Debug, Clone)]
struct Candidate {
    id: String,
    citation: Option<Value>,
    kind: String,
    path: String,
    excerpt: String,
    created_at_ms: Option<i64>,
    relevance: f64,
    authority: f64,
    privacy_risk: String,
    semantic_only: bool,
}

#[derive(Debug, Clone, Copy)]
enum Collection {
    Fixture,
    MissingFixture,
    Unavailable(&'static str),
    Searched {
        unverified: usize,
        limit_reached: bool,
    },
}

impl Collection {
    fn reason(self) -> Option<&'static str> {
        match self {
            Self::Unavailable(reason) => Some(reason),
            Self::MissingFixture => Some("missing-fixture"),
            Self::Searched { unverified, .. } if unverified > 0 => {
                Some("unverified-archive-matches")
            }
            Self::Searched {
                limit_reached: true,
                ..
            } => Some("search-limit-reached"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct PackFacts {
    collection: Collection,
    bead_id: Option<String>,
    token_budget: u64,
    now_ms: Option<i64>,
    freshness_window_days: u64,
    semantic_available: bool,
    search_assets_ready: bool,
    candidates: Vec<Candidate>,
}

#[derive(Debug, Clone)]
struct Scored {
    candidate: Candidate,
    score: u64,
    freshness_score: u64,
    token_cost: u64,
    stale: bool,
}

#[derive(Debug, Clone, Default, clap::Args)]
pub struct LiveContextArgs {
    /// Literal Bead ID to find in archived messages.
    #[arg(long, requires = "workspace", conflicts_with_all = ["fixture", "fixture_dir"])]
    bead: Option<String>,
    /// Exact indexed workspace. Live collection requires this and --bead.
    #[arg(long, requires = "bead")]
    workspace: Option<String>,
    /// Exact source ID. Defaults to local.
    #[arg(long, requires = "bead")]
    source: Option<String>,
    /// Read this archive and its existing lexical index.
    #[arg(long, requires = "bead")]
    data_dir: Option<PathBuf>,
    /// Estimated token budget, including the envelope (default 2000).
    #[arg(long, requires = "bead")]
    max_tokens: Option<u64>,
    /// End-to-end read deadline in milliseconds (default 2000, maximum 30000).
    #[arg(long, requires = "bead", value_parser = clap::value_parser!(u64).range(..=30_000))]
    timeout: Option<u64>,
}

fn unavailable(mut facts: PackFacts, reason: &'static str) -> Value {
    facts.candidates.clear();
    facts.search_assets_ready = false;
    facts.collection = Collection::Unavailable(reason);
    render_payload("live", "live", facts)
}

/// Search a single workspace and source. Failures return a reason code only:
/// storage errors may contain private paths or the original query.
pub fn render_context_pack_live(
    args: &LiveContextArgs,
    db_override: Option<&PathBuf>,
) -> crate::CliResult<Value> {
    let started = Instant::now();
    let (Some(bead), Some(workspace)) = (&args.bead, &args.workspace) else {
        return Ok(unavailable(live_facts(), "scope-required"));
    };
    let source = args.source.as_deref().unwrap_or("local");
    if workspace.trim().is_empty()
        || workspace.trim() == "*"
        || [bead.as_str(), source].iter().any(|id| {
            id.len() > 256
                || crate::swarm_work_packet_safe_arg(id).is_none()
                || !id.bytes().any(|b| b.is_ascii_alphanumeric())
                || redact(id) != *id
        })
        || matches!(source.to_ascii_lowercase().as_str(), "all" | "remote")
    {
        return Err(crate::CliError {
            code: 2,
            kind: "usage",
            message: "Supply a literal Bead ID, an exact workspace and one source ID.".into(),
            hint: None,
            retryable: false,
        });
    }
    let facts = PackFacts {
        bead_id: Some(bead.clone()),
        token_budget: args.max_tokens.unwrap_or(DEFAULT_TOKEN_BUDGET),
        now_ms: Some(Utc::now().timestamp_millis()),
        ..live_facts()
    };
    let timeout = args.timeout.unwrap_or(2_000);
    let filters = SearchFilters {
        workspaces: std::collections::HashSet::from([workspace.clone()]),
        source_filter: SourceFilter::SourceId(source.to_owned()),
        ..Default::default()
    };
    let data = crate::resolve_data_dir(&args.data_dir, db_override);
    let db = db_override
        .cloned()
        .unwrap_or_else(|| data.join("agent_search.db"));
    let bead = bead.clone();
    let source = source.to_owned();
    let worker_facts = facts.clone();
    let remaining = timeout.saturating_sub(started.elapsed().as_millis() as u64);
    let collect = move || {
        if !db.is_file() {
            return Err("archive-unavailable");
        }
        let index = crate::search::tantivy::expected_index_dir(&data);
        let archive = PrivacySnapshot::for_database(&db).map_err(|_| "privacy-unavailable")?;
        let lexical = PrivacySnapshot::for_index(&index).map_err(|_| "privacy-unavailable")?;
        let setup = crate::open_cli_search_setup(
            &data,
            &db,
            &index,
            Some(SearchMode::Lexical),
            Some(timeout),
            started,
            true,
            true,
        )
        .map_err(|err| match err.kind {
            "maintenance-required" => "maintenance-required",
            _ => "search-unavailable",
        })?;
        if started.elapsed().as_millis() >= u128::from(timeout) {
            return Err("deadline-exceeded");
        }
        let matches = setup
            .client
            .search_scoped_context(&format!("\"{bead}\""), &filters)
            .map_err(|_| "search-unavailable")?;
        let mut facts = worker_facts;
        facts.search_assets_ready = true;
        facts.collection = Collection::Searched {
            unverified: matches.unverified,
            limit_reached: matches.limit_reached,
        };
        facts.candidates = matches
            .hits
            .into_iter()
            .filter_map(|hit| live_candidate(hit, &bead, &source))
            .collect();
        let value = render_payload("live", "live", facts);
        archive.validate().map_err(|_| "privacy-invalidated")?;
        lexical.validate().map_err(|_| "privacy-invalidated")?;
        Ok(value)
    };
    let read = crate::run_read_only_search_worker(remaining, move || Ok(collect()));
    Ok(match read {
        Ok(Some(Ok(value))) => value,
        Ok(Some(Err(reason))) => unavailable(facts, reason),
        Ok(None) => unavailable(facts, "deadline-exceeded"),
        Err(_) => unavailable(facts, "search-unavailable"),
    })
}

fn live_candidate(hit: SearchHit, bead: &str, source: &str) -> Option<Candidate> {
    let conversation = hit.conversation_id.filter(|id| *id > 0)?;
    let message = hit.line_number.filter(|line| *line > 0)?;
    if hit.source_id != source {
        return None;
    }
    // The analyzer splits punctuation. A match for bd-1 must not select
    // bd-10 or bd-1.2, and a sentence-ending period is not a child suffix.
    let is_id = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_');
    let (start, _) = hit.content.match_indices(bead).find(|(pos, _)| {
        let (before, rest) = hit.content.split_at(*pos);
        let after = rest.strip_prefix(bead).unwrap_or_default();
        !before.ends_with(is_id)
            && !before.ends_with('.')
            && !after.starts_with(is_id)
            && !after
                .strip_prefix('.')
                .is_some_and(|suffix| suffix.starts_with(is_id))
    })?;
    // Classify the whole protected message before taking an excerpt. Never
    // expose the filename or a credential value separated from its key.
    let risky = hit.content.contains("[REDACTED]") || redact(&hit.content) != hit.content;
    let excerpt = if risky {
        String::new()
    } else {
        let (before, _) = hit.content.split_at(start);
        let offset = before.chars().count().saturating_sub(64);
        hit.content.chars().skip(offset).take(384).collect()
    };
    Some(Candidate {
        id: format!("c{conversation}-m{message}"),
        citation: Some(json!({
            "source_id": source, "conversation_id": conversation, "message_index": message,
        })),
        kind: "prior_session".into(),
        path: format!("archive:conversation-{conversation}#message-{message}"),
        excerpt,
        created_at_ms: hit.created_at,
        relevance: 1.0,
        authority: 1.0,
        privacy_risk: if risky { "high" } else { "low" }.into(),
        semantic_only: false,
    })
}

/// Render the plan from a checked-in swarm fixture source value.
#[must_use]
pub fn render_context_pack_fixture(fixture_id: &str, source: Option<&Value>) -> Value {
    render_payload(fixture_id, "fixture", fixture_facts(source))
}

fn redact(text: &str) -> String {
    crate::pages::redact::redact_swarm_text(text)
}

fn estimated_tokens(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(CHARS_PER_TOKEN)
}

fn render_payload(fixture_id: &str, source_kind: &str, facts: PackFacts) -> Value {
    // Privacy exclusion happens before any scoring or token spend.
    let mut excluded_high_risk = Vec::new();
    let mut degraded = Vec::new();
    let mut scorable = Vec::new();
    for candidate in &facts.candidates {
        let risk = candidate.privacy_risk.trim();
        if !risk.eq_ignore_ascii_case("low") && !risk.eq_ignore_ascii_case("medium") {
            let reason = if risk.eq_ignore_ascii_case("high") {
                "high-privacy-risk"
            } else {
                "unknown-privacy-risk"
            };
            excluded_high_risk.push(render_excluded(candidate, reason));
            continue;
        }
        if candidate.semantic_only && !facts.semantic_available {
            degraded.push(render_excluded(candidate, "semantic-model-unavailable"));
            continue;
        }
        scorable.push(score_candidate(candidate, &facts));
    }

    // Deterministic order: score desc, then freshness desc, then id asc.
    scorable.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then(b.freshness_score.cmp(&a.freshness_score))
            .then(a.candidate.id.cmp(&b.candidate.id))
    });

    let reserved = RESERVED_ENVELOPE_TOKENS.min(facts.token_budget);
    let evidence_budget = facts.token_budget.saturating_sub(reserved);
    let mut used_tokens = 0u64;
    let mut selected = Vec::new();
    let mut omitted = Vec::new();
    for scored in &scorable {
        // Best-effort fill: a too-large ref is omitted but later smaller refs
        // may still fit, maximizing useful evidence under the budget.
        if used_tokens.saturating_add(scored.token_cost) <= evidence_budget {
            used_tokens += scored.token_cost;
            selected.push(render_selected(scored, selected.len() + 1));
        } else {
            omitted.push(render_omitted(scored, "token-budget-exhausted"));
        }
    }

    let summary = summarize(
        &facts,
        selected.len(),
        excluded_high_risk.len(),
        omitted.len(),
        degraded.len(),
        used_tokens,
        evidence_budget,
    );
    let status = summary
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("partial");
    let mut degradation = json!({
        "semantic_available": facts.semantic_available,
        "search_assets_ready": facts.search_assets_ready,
        "mode": degradation_mode(&facts),
        "note": degradation_note(&facts)
    });
    if source_kind == "live"
        && let Some(reason) = facts.collection.reason()
        && let Some(fields) = degradation.as_object_mut()
    {
        fields.insert("reason".into(), json!(reason));
    }

    // Identifiers and omission metadata are untrusted evidence too. Apply the
    // shared structured redactor at the final boundary so no rendering branch
    // can accidentally bypass it by adding another string field.
    crate::pages::redact::redact_swarm_json_value(&json!({
        "schema_version": SCHEMA_VERSION,
        "status": status,
        "_meta": {
            "generated_at": Utc::now().to_rfc3339(),
            "source": source_kind,
            "fixture_id": fixture_id,
            "contract": "deterministic bead-scoped context pack under token budget"
        },
        "bead_id": facts.bead_id,
        "summary": summary,
        "budget": {
            "token_budget": facts.token_budget,
            "reserved_envelope_tokens": reserved,
            "evidence_budget_tokens": evidence_budget,
            "used_tokens": used_tokens,
            "remaining_tokens": evidence_budget.saturating_sub(used_tokens),
            "chars_per_token": CHARS_PER_TOKEN,
            "policy": "greedy best-effort fill by score; metadata-first, excerpts redacted"
        },
        "selected": selected,
        "excluded_high_risk": excluded_high_risk,
        "omitted": omitted,
        "degraded": degraded,
        "degradation": degradation,
        "ranking": {
            "weights": {
                "relevance": WEIGHT_RELEVANCE,
                "freshness": WEIGHT_FRESHNESS,
                "authority": WEIGHT_AUTHORITY
            },
            "freshness_window_days": facts.freshness_window_days,
            "tie_break": "score desc, freshness desc, id asc"
        },
        "safe_to_claim": false,
        "mutation_contract": {
            "read_only": true,
            "schedules_work": false,
            "mutates_files": false,
            "mutates_db": false,
            "touches_network": false
        },
        "privacy": {
            "redaction_applied": true,
            "high_risk_excluded": true,
            "contains_raw_secrets": false
        },
        "guided_workflow": {
            "surface": "cass swarm context-pack --json",
            "bead_id": "coding_agent_session_search-swarm-coordination-intelligence-gnrxb.7",
            "apply_mode_available": false,
            "next_step": summary.get("recommended_action").cloned().unwrap_or_else(|| json!("review-selected-refs"))
        }
    }))
}

fn score_candidate(candidate: &Candidate, facts: &PackFacts) -> Scored {
    let relevance = clamp_unit(candidate.relevance);
    let authority = clamp_unit(candidate.authority);
    let (freshness, stale) = freshness_score(candidate.created_at_ms, facts);
    // Integer score in 0..=1000 keeps ordering deterministic (no float compare).
    let score = (WEIGHT_RELEVANCE * (relevance * 1000.0) as u64
        + WEIGHT_FRESHNESS * freshness
        + WEIGHT_AUTHORITY * (authority * 1000.0) as u64)
        / 100;
    // Redaction can expand a short secret into a longer marker. Charge the
    // rendered excerpt, not the original bytes; metadata remains an estimate.
    let citation_cost = candidate
        .citation
        .as_ref()
        .map_or(0, |citation| estimated_tokens(&citation.to_string()));
    let token_cost = estimated_tokens(&redact(&candidate.excerpt))
        .saturating_add(REF_METADATA_TOKENS)
        .saturating_add(citation_cost);
    Scored {
        candidate: candidate.clone(),
        score,
        freshness_score: freshness,
        token_cost,
        stale,
    }
}

/// Returns `(freshness_in_0..=1000, is_stale)`.
fn freshness_score(created_at_ms: Option<i64>, facts: &PackFacts) -> (u64, bool) {
    let (Some(created), Some(now)) = (created_at_ms, facts.now_ms) else {
        // Unknown age: conservative mid floor, not treated as stale.
        return (400, false);
    };
    let window_ms = (facts.freshness_window_days.max(1) as i64).saturating_mul(86_400_000);
    let age_ms = now.saturating_sub(created);
    if age_ms <= 0 {
        return (1000, false);
    }
    if age_ms >= window_ms {
        // Older than the freshness window: stale, heavily penalized but not zero.
        return (100, true);
    }
    // Linear decay from 1000 (now) to 300 (window edge) inside the window.
    let remaining = window_ms - age_ms;
    let decayed = 300 + (700 * i128::from(remaining)) / i128::from(window_ms);
    (decayed.clamp(300, 1000) as u64, false)
}

fn render_selected(scored: &Scored, rank: usize) -> Value {
    let mut value = json!({
        "rank": rank,
        "id": scored.candidate.id,
        "kind": scored.candidate.kind,
        "path": scored.candidate.path,
        "excerpt": scored.candidate.excerpt,
        "token_cost": scored.token_cost,
        "score": scored.score,
        "freshness_score": scored.freshness_score,
        "stale": scored.stale,
        "privacy_risk": scored.candidate.privacy_risk,
        "included_because": inclusion_reason(scored)
    });
    if let Some(citation) = &scored.candidate.citation
        && let Some(fields) = value.as_object_mut()
    {
        fields.insert("citation".into(), citation.clone());
    }
    value
}

fn render_omitted(scored: &Scored, reason: &str) -> Value {
    json!({
        "id": scored.candidate.id,
        "kind": scored.candidate.kind,
        "path": scored.candidate.path,
        "token_cost": scored.token_cost,
        "score": scored.score,
        "reason": reason
    })
}

fn render_excluded(candidate: &Candidate, reason: &str) -> Value {
    json!({
        "id": candidate.id,
        "kind": candidate.kind,
        "path": candidate.path,
        "privacy_risk": candidate.privacy_risk,
        "reason": reason
    })
}

fn inclusion_reason(scored: &Scored) -> &'static str {
    if scored.stale {
        "stale-but-budget-available"
    } else if scored.score >= 700 {
        "high-relevance-fresh"
    } else if scored.score >= 400 {
        "moderate-relevance"
    } else {
        "low-signal-fills-budget"
    }
}

fn summarize(
    facts: &PackFacts,
    selected: usize,
    excluded_high_risk: usize,
    omitted: usize,
    degraded: usize,
    used_tokens: u64,
    evidence_budget: u64,
) -> Value {
    let candidate_count = facts.candidates.len();
    let reason = facts.collection.reason();
    let status = if reason.is_some() {
        "partial"
    } else if excluded_high_risk > 0 || omitted > 0 || degraded > 0 {
        "warning"
    } else {
        "ok"
    };
    let recommended_action = if let Some(reason) = reason {
        match reason {
            "missing-fixture" => "supply-context-pack-fixture",
            "scope-required" => "supply-bead-and-workspace",
            "deadline-exceeded" => "retry-with-longer-timeout",
            "search-limit-reached" => "review-bounded-results",
            _ => "inspect-archive-readiness",
        }
    } else if candidate_count == 0 {
        "no-candidates-available"
    } else if excluded_high_risk == candidate_count {
        "review-privacy-classification"
    } else if selected == 0 {
        "increase-token-budget"
    } else if omitted > 0 {
        "review-omitted-or-raise-budget"
    } else {
        "review-selected-refs"
    };
    let count_known = !matches!(facts.collection, Collection::Unavailable(_));
    let mut summary = json!({
        "status": status,
        "candidate_count": count_known.then_some(candidate_count),
        "selected_count": selected,
        "excluded_high_risk_count": excluded_high_risk,
        "omitted_count": omitted,
        "degraded_count": degraded,
        "used_tokens": used_tokens,
        "evidence_budget_tokens": evidence_budget,
        "budget_utilization_pct": (used_tokens * 100).checked_div(evidence_budget).unwrap_or(0),
        "citation_complete": selected > 0,
        "recommended_action": recommended_action
    });
    if let Collection::Searched {
        unverified,
        limit_reached,
    } = facts.collection
        && let Some(fields) = summary.as_object_mut()
    {
        fields.insert("unverified_count".into(), json!(unverified));
        fields.insert("search_limit_reached".into(), json!(limit_reached));
    }
    summary
}

fn degradation_mode(facts: &PackFacts) -> &'static str {
    match (facts.semantic_available, facts.search_assets_ready) {
        (true, true) => "full",
        (false, true) => "lexical-only",
        (true, false) => "metadata-only",
        (false, false) => "metadata-only-no-semantic",
    }
}

fn degradation_note(facts: &PackFacts) -> &'static str {
    match (facts.semantic_available, facts.search_assets_ready) {
        (true, true) => "all ranking signals available",
        (false, true) => {
            "semantic model unavailable; semantic-only candidates dropped, lexical ranking retained"
        }
        (true, false) => "search assets not ready; selection falls back to metadata-first ranking",
        (false, false) => {
            "neither semantic model nor search assets available; metadata-first ranking only"
        }
    }
}

fn clamp_unit(value: f64) -> f64 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(0.0, 1.0)
    }
}

fn live_facts() -> PackFacts {
    PackFacts {
        collection: Collection::Unavailable("scope-required"),
        bead_id: None,
        token_budget: DEFAULT_TOKEN_BUDGET,
        now_ms: None,
        freshness_window_days: 30,
        semantic_available: false,
        search_assets_ready: false,
        candidates: Vec::new(),
    }
}

fn fixture_facts(source: Option<&Value>) -> PackFacts {
    let Some(source) = source else {
        return PackFacts {
            collection: Collection::MissingFixture,
            ..live_facts()
        };
    };

    let candidates = source
        .get("candidates")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(parse_candidate).collect::<Vec<_>>())
        .unwrap_or_default();

    PackFacts {
        collection: Collection::Fixture,
        bead_id: source
            .get("bead_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        token_budget: source
            .get("token_budget")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TOKEN_BUDGET),
        now_ms: source.get("now_ms").and_then(Value::as_i64),
        freshness_window_days: source
            .get("freshness_window_days")
            .and_then(Value::as_u64)
            .unwrap_or(30),
        semantic_available: source
            .get("semantic_available")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        search_assets_ready: source
            .get("search_assets_ready")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        candidates,
    }
}

fn parse_candidate(value: &Value) -> Candidate {
    let kind = value
        .get("kind")
        .and_then(Value::as_str)
        .map(|kind| {
            if KNOWN_KINDS.contains(&kind) {
                kind.to_string()
            } else {
                format!("other:{kind}")
            }
        })
        .unwrap_or_else(|| "other:unknown".to_string());
    Candidate {
        citation: None,
        id: value
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        kind,
        path: value
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        excerpt: value
            .get("excerpt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        created_at_ms: value.get("created_at_ms").and_then(Value::as_i64),
        relevance: value
            .get("relevance")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        authority: value
            .get("authority")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        // Preserve the historical default only for an absent field. An
        // explicitly malformed label must not silently become low risk.
        privacy_risk: match value.get("privacy_risk") {
            None => "low".to_string(),
            Some(Value::String(risk)) => risk.clone(),
            Some(_) => "unknown".to_string(),
        },
        semantic_only: value
            .get("semantic_only")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // now = 2026-06-09; ~1 day, ~10 day, ~60 day old created_at values.
    const NOW_MS: i64 = 1_749_456_000_000;
    const DAY_MS: i64 = 86_400_000;

    fn source() -> Value {
        json!({
            "bead_id": "demo-bead",
            "token_budget": 200,
            "now_ms": NOW_MS,
            "freshness_window_days": 30,
            "semantic_available": false,
            "search_assets_ready": true,
            "candidates": [
                {
                    "id": "fresh-relevant",
                    "kind": "closeout_note",
                    "path": "/home/alice/notes/win.md",
                    "excerpt": "landed fix: use unwrap_or for non-lazy default",
                    "created_at_ms": NOW_MS - DAY_MS,
                    "relevance": 0.95, "authority": 0.9, "privacy_risk": "low"
                },
                {
                    "id": "stale-doc",
                    "kind": "doc",
                    "path": "/home/alice/docs/old.md",
                    "excerpt": "outdated advice about rusqlite",
                    "created_at_ms": NOW_MS - 60 * DAY_MS,
                    "relevance": 0.6, "authority": 0.5, "privacy_risk": "low"
                },
                {
                    "id": "secret-leak",
                    "kind": "failed_command",
                    "path": "/home/alice/.env",
                    "excerpt": "export TOKEN=sk-ant-supersecretvalue1234567890",
                    "created_at_ms": NOW_MS - DAY_MS,
                    "relevance": 0.99, "authority": 0.9, "privacy_risk": "high"
                },
                {
                    "id": "semantic-pick",
                    "kind": "prior_session",
                    "path": "/home/alice/.claude/s.jsonl",
                    "excerpt": "semantic-only match",
                    "created_at_ms": NOW_MS - 2 * DAY_MS,
                    "relevance": 0.8, "authority": 0.7, "privacy_risk": "low",
                    "semantic_only": true
                }
            ]
        })
    }

    fn assert_no_secret_leak(value: &Value) {
        let text = serde_json::to_string(value).expect("serialize");
        for needle in ["/home/", "sk-ant-", "TOKEN=sk-ant", "supersecret"] {
            assert!(!text.contains(needle), "context pack leaked: {needle}");
        }
    }

    #[test]
    fn high_risk_excluded_and_never_leaked() {
        let out = render_context_pack_fixture("ctx", Some(&source()));
        let excluded = out["excluded_high_risk"].as_array().unwrap();
        assert_eq!(excluded.len(), 1);
        assert_eq!(excluded[0]["id"], json!("secret-leak"));
        // The high-risk excerpt must never appear anywhere in the output.
        assert_no_secret_leak(&out);
        // Selected refs must not include the high-risk id.
        for sel in out["selected"].as_array().unwrap() {
            assert_ne!(sel["id"], json!("secret-leak"));
        }
    }

    #[test]
    fn semantic_unavailable_drops_semantic_only_with_note() {
        let out = render_context_pack_fixture("ctx", Some(&source()));
        let degraded = out["degraded"].as_array().unwrap();
        assert_eq!(degraded.len(), 1);
        assert_eq!(degraded[0]["id"], json!("semantic-pick"));
        assert_eq!(out["degradation"]["mode"], json!("lexical-only"));
    }

    #[test]
    fn deterministic_order_fresh_outranks_stale() {
        let out = render_context_pack_fixture("ctx", Some(&source()));
        let selected = out["selected"].as_array().unwrap();
        assert!(!selected.is_empty());
        assert_eq!(selected[0]["id"], json!("fresh-relevant"));
        // Two runs produce identical output (no clock/float nondeterminism in body).
        let out2 = render_context_pack_fixture("ctx", Some(&source()));
        assert_eq!(out["selected"], out2["selected"]);
        assert_eq!(out["omitted"], out2["omitted"]);
    }

    #[test]
    fn budget_overflow_omits_and_accounts() {
        let mut src = source();
        src["token_budget"] = json!(70); // tiny: envelope 64 reserved -> ~6 evidence tokens
        let out = render_context_pack_fixture("ctx", Some(&src));
        let used = out["budget"]["used_tokens"].as_u64().unwrap();
        let evidence_budget = out["budget"]["evidence_budget_tokens"].as_u64().unwrap();
        assert!(used <= evidence_budget);
        // At least one non-risk, non-degraded candidate should be omitted for budget.
        let omitted = out["omitted"].as_array().unwrap();
        assert!(!omitted.is_empty());
        assert_eq!(omitted[0]["reason"], json!("token-budget-exhausted"));
    }

    #[test]
    fn missing_source_is_partial_not_panic() {
        let out = render_context_pack_fixture("empty", None);
        assert_eq!(out["status"], json!("partial"));
        assert_eq!(out["mutation_contract"]["read_only"], json!(true));
        assert_eq!(
            out["summary"]["recommended_action"],
            json!("supply-context-pack-fixture")
        );
    }

    #[test]
    fn live_without_scope_does_not_claim_an_empty_search() {
        let out = render_context_pack_live(&LiveContextArgs::default(), None).expect("preview");
        assert_eq!(out["status"], "partial");
        assert_eq!(out["degradation"]["reason"], "scope-required");
        assert!(out["summary"]["candidate_count"].is_null());
        assert_eq!(
            out["degradation"]["mode"],
            json!("metadata-only-no-semantic")
        );
        assert_eq!(out["mutation_contract"]["touches_network"], json!(false));
    }

    #[test]
    fn incomplete_search_cannot_claim_no_matches() {
        for (unverified, limit_reached, reason) in [
            (1, false, "unverified-archive-matches"),
            (0, true, "search-limit-reached"),
            (2, true, "unverified-archive-matches"),
        ] {
            let facts = PackFacts {
                collection: Collection::Searched {
                    unverified,
                    limit_reached,
                },
                search_assets_ready: true,
                ..live_facts()
            };
            let out = render_payload("live", "live", facts);
            assert_eq!(out.get("status"), Some(&json!("partial")));
            assert_eq!(out.pointer("/degradation/reason"), Some(&json!(reason)));
            assert_eq!(
                out.pointer("/summary/unverified_count"),
                Some(&json!(unverified))
            );
            assert_eq!(
                out.pointer("/summary/search_limit_reached"),
                Some(&json!(limit_reached))
            );
        }
    }

    #[test]
    fn metadata_is_redacted_in_every_selection_route_and_envelope() {
        for route in ["selected", "omitted", "excluded_high_risk", "degraded"] {
            let mut src = json!({
                "bead_id": "/home/private-bead/task",
                "token_budget": 2_000,
                "semantic_available": false,
                "candidates": [{
                    "id": "/home/private-id/evidence",
                    "kind": "token=sk-ant-supersecretvalue1234567890",
                    "path": "/home/private-path/session",
                    "excerpt": "safe context",
                    "privacy_risk": "low"
                }]
            });
            match route {
                "omitted" => src["token_budget"] = json!(0),
                "excluded_high_risk" => src["candidates"][0]["privacy_risk"] = json!("high"),
                "degraded" => src["candidates"][0]["semantic_only"] = json!(true),
                _ => {}
            }
            let out = render_context_pack_fixture("/home/private-fixture/input", Some(&src));
            assert_eq!(out[route].as_array().unwrap().len(), 1, "route: {route}");
            assert_no_secret_leak(&out);
            assert_eq!(out["budget"]["token_budget"], src["token_budget"]);
            assert_eq!(out["schema_version"], json!(SCHEMA_VERSION));
            assert_eq!(out["mutation_contract"]["read_only"], json!(true));
            assert_ne!(out["bead_id"], src["bead_id"]);
            assert_ne!(
                out["_meta"]["fixture_id"],
                json!("/home/private-fixture/input")
            );
        }
        // Missing-source and live-shaped envelopes must share the same boundary.
        assert_no_secret_leak(&render_context_pack_fixture(
            "/home/private-fixture/input",
            None,
        ));
        assert_no_secret_leak(&render_payload(
            "/home/private-fixture/input",
            "live",
            live_facts(),
        ));
    }

    #[test]
    fn explicit_unknown_or_padded_high_risk_cannot_spend_budget_or_emit_excerpt() {
        for risk in [
            json!(" HIGH \t"),
            json!(""),
            json!("classified"),
            json!(null),
            json!(17),
            json!([]),
        ] {
            let src = json!({
                "candidates": [{
                    "id": "excluded",
                    "excerpt": "NEVER_EMIT_EXCLUDED_CONTEXT",
                    "privacy_risk": risk
                }]
            });
            let out = render_context_pack_fixture("risk", Some(&src));
            assert!(out["selected"].as_array().unwrap().is_empty());
            assert_eq!(out["excluded_high_risk"].as_array().unwrap().len(), 1);
            assert_eq!(out["budget"]["used_tokens"], json!(0));
            assert_eq!(
                out["summary"]["recommended_action"],
                json!("review-privacy-classification")
            );
            assert!(!out.to_string().contains("NEVER_EMIT_EXCLUDED_CONTEXT"));
        }
        for risk in [Some(json!(" LOW ")), Some(json!("Medium")), None] {
            let mut candidate = json!({"id": "safe", "excerpt": "safe context"});
            if let Some(risk) = risk {
                candidate["privacy_risk"] = risk;
            }
            let src = json!({"candidates": [candidate]});
            let out = render_context_pack_fixture("risk", Some(&src));
            assert_eq!(out["selected"].as_array().unwrap().len(), 1);
            assert!(out["excluded_high_risk"].as_array().unwrap().is_empty());
        }
    }

    #[test]
    fn excerpt_budget_is_charged_after_redaction_at_the_admission_boundary() {
        for excerpt in [
            "PASSWORD=x",
            "read /home/alice/private/context/source/session/notes.txt",
            "export TOKEN=sk-ant-supersecretvalue1234567890",
        ] {
            let rendered = redact(excerpt);
            assert_ne!(rendered, excerpt, "fixture must exercise redaction");
            let cost = estimated_tokens(&rendered) + REF_METADATA_TOKENS;
            let mut src = json!({
                "token_budget": RESERVED_ENVELOPE_TOKENS + cost,
                "candidates": [{"id": "budgeted", "excerpt": excerpt}]
            });
            let out = render_context_pack_fixture("budget", Some(&src));
            assert_eq!(out["selected"].as_array().unwrap().len(), 1);
            assert_eq!(out["selected"][0]["excerpt"], json!(rendered));
            assert_eq!(out["selected"][0]["token_cost"], json!(cost));
            assert_eq!(out["budget"]["used_tokens"], json!(cost));
            assert_eq!(out["budget"]["remaining_tokens"], json!(0));
            assert_no_secret_leak(&out);
            src["token_budget"] = json!(RESERVED_ENVELOPE_TOKENS + cost - 1);
            let out = render_context_pack_fixture("budget", Some(&src));
            assert!(out["selected"].as_array().unwrap().is_empty());
            assert_eq!(out["omitted"].as_array().unwrap().len(), 1);
            assert_eq!(out["budget"]["used_tokens"], json!(0));
        }
    }
}

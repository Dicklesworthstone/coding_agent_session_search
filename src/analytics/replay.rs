//! Bounded canonical analytics replay into an isolated generation.
//!
//! Rollup-only repair (`cass analytics validate --fix` and `cass analytics rebuild`)
//! assumes the `token_usage` ledger or cross-track prerequisites are intact.
//! When those prerequisites are damaged or missing (`TrackAllRebuildUnavailable`),
//! operators need a distinct recovery path that replays eligible canonical
//! archive records (`conversations` + `messages`) into an isolated generation
//! with:
//!
//! - **Per-source checkpoints** (`(source_id, agent_slug)`) with canonical +
//!   tombstone fingerprints so interrupted runs resume cleanly and mid-rebuild
//!   withdrawals or delayed arrivals invalidate only the affected source slice.
//! - **Stable deduplication** via BLAKE3 canonical conversation and message
//!   identities (collapsing duplicate records and handling delayed/out-of-order
//!   records identically to a clean independent replay).
//! - **Pre-activation validation** of Track A parity, Track B parity,
//!   cross-track parity, non-negative counters, exact-vs-estimate integrity,
//!   zero withdrawn content, and zero withheld content before touching any
//!   live analytics table.
//! - **Atomic activation** in a single transaction that swaps all derived
//!   tables, persists active-generation completeness/gap metadata, and drops
//!   staging tables — preserving the earlier active generation completely intact
//!   and readable on any failure, validation refusal, or interruption.
//! - **Truthful epistemic visibility**: exact API observations are reconstructed
//!   only when canonical records contain them; estimates, suppressed records,
//!   withdrawn sources, and withheld/missing required sources remain explicitly
//!   visible and never produce misleading completeness claims.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::connectors::{TokenDataSource, extract_tokens_for_agent, normalize_model};
use crate::franken_sync::compat::{
    ConnectionExt, OptionalExtension, ParamValue, RowExt, Transaction, TransactionExt,
};
use crate::franken_sync::{Connection, Row, params as fparams};
use crate::storage::sqlite::{
    AnalyticsRollupAggregator, CURRENT_SCHEMA_REPAIR_DAILY_STATS_SQL,
    CURRENT_SCHEMA_REPAIR_MESSAGE_METRICS_SQL, CURRENT_SCHEMA_REPAIR_TOKEN_ANALYTICS_SQL,
    FrankenStorage, MessageMetricsEntry, PricingTable, StatsAggregator, StatsDelta,
    TokenStatsAggregator, TokenStatsDelta, UsageRollupDelta, codebuff_tool_count,
    has_plan_for_role, historical_raw_json,
};

use super::query::{table_exists, table_has_column};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Default canonical conversations scanned per bounded batch.
pub const DEFAULT_CONVERSATION_BATCH_SIZE: usize = 128;
/// Default canonical messages scanned per bounded page.
pub const DEFAULT_MESSAGE_BATCH_SIZE: usize = 128;
/// Default estimated UTF-8 payload byte ceiling per message page (8 MiB).
pub const DEFAULT_MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;

const STAGE_SCHEMA_VERSION: u32 = 1;
const MAX_RECONCILIATION_PASSES: usize = 4;

/// `meta` key holding uncommitted staged generation metadata.
pub const ANALYTICS_REPLAY_STAGE_META_KEY: &str = "analytics_replay_stage_meta";
/// `meta` key holding the last atomically activated canonical replay generation.
pub const ANALYTICS_REPLAY_ACTIVE_GENERATION_META_KEY: &str = "analytics_replay_active_generation";

const STAGE_CHECKPOINTS: &str = "analytics_replay_stage_checkpoints";
const STAGE_CONVERSATIONS: &str = "analytics_replay_stage_conversations";
const STAGE_CONV_MEMBERS: &str = "analytics_replay_stage_conv_members";
const STAGE_MESSAGE_METRICS: &str = "analytics_replay_stage_message_metrics";
const STAGE_TOKEN_USAGE: &str = "analytics_replay_stage_token_usage";
const STAGE_USAGE_HOURLY: &str = "analytics_replay_stage_usage_hourly";
const STAGE_USAGE_DAILY: &str = "analytics_replay_stage_usage_daily";
const STAGE_USAGE_MODELS_DAILY: &str = "analytics_replay_stage_usage_models_daily";
const STAGE_TOKEN_DAILY_STATS: &str = "analytics_replay_stage_token_daily_stats";
const STAGE_DAILY_STATS: &str = "analytics_replay_stage_daily_stats";
const STAGE_CONV_SUMMARIES: &str = "analytics_replay_stage_conv_summaries";

const ALL_STAGE_TABLES: [&str; 11] = [
    STAGE_CHECKPOINTS,
    STAGE_CONVERSATIONS,
    STAGE_CONV_MEMBERS,
    STAGE_MESSAGE_METRICS,
    STAGE_TOKEN_USAGE,
    STAGE_USAGE_HOURLY,
    STAGE_USAGE_DAILY,
    STAGE_USAGE_MODELS_DAILY,
    STAGE_TOKEN_DAILY_STATS,
    STAGE_DAILY_STATS,
    STAGE_CONV_SUMMARIES,
];

// ---------------------------------------------------------------------------
// Public configuration, control hooks, and report types
// ---------------------------------------------------------------------------

/// Configuration for a bounded canonical analytics replay.
#[derive(Debug, Clone)]
pub struct CanonicalReplayConfig {
    /// Maximum canonical conversations scanned per batch.
    pub conversation_batch_size: usize,
    /// Maximum canonical messages hydrated per page.
    pub message_batch_size: usize,
    /// Maximum estimated UTF-8 bytes hydrated per message page. A single
    /// oversized message is still processed intact.
    pub max_page_bytes: usize,
    /// Optional cap on checkpoint batches executed in this invocation before
    /// pausing cleanly (remaining work stays durably checkpointed for resume).
    pub max_batches: Option<usize>,
    /// Optional cap on canonical message records scanned in this invocation.
    pub max_records: Option<usize>,
    /// Optional wall-clock budget in milliseconds before pausing cleanly.
    pub budget_ms: Option<u64>,
    /// Canonical sources required for a `Complete` claim. Each selector may
    /// match `source_id`, `agent_slug`, or `<source_id>/<agent_slug>`.
    pub required_sources: Vec<String>,
    /// Canonical sources explicitly withheld (unavailable / unauthorized) for
    /// this replay. Records from withheld sources are never read or invented,
    /// stale active-generation usage is never carried forward, and any withheld
    /// required or previously observed source is recorded as an irrecoverable gap.
    pub withheld_sources: Vec<String>,
    /// When `true`, refuse activation if any irrecoverable gap exists (leaving
    /// the earlier active generation completely intact and readable).
    pub fail_on_gaps: bool,
    /// When `true`, discard any uncommitted staging generation and start a new
    /// isolated generation instead of resuming.
    pub fresh_generation: bool,
}

impl Default for CanonicalReplayConfig {
    fn default() -> Self {
        Self {
            conversation_batch_size: DEFAULT_CONVERSATION_BATCH_SIZE,
            message_batch_size: DEFAULT_MESSAGE_BATCH_SIZE,
            max_page_bytes: DEFAULT_MAX_PAGE_BYTES,
            max_batches: None,
            max_records: None,
            budget_ms: None,
            required_sources: Vec::new(),
            withheld_sources: Vec::new(),
            fail_on_gaps: false,
            fresh_generation: false,
        }
    }
}

/// Lifecycle phase emitted to an optional control/interruption hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayPhase {
    Initialize,
    BeforeCheckpointCommit,
    AfterCheckpointCommit,
    RollupMaterialization,
    PreActivationValidation,
    BeforeActivationCommit,
}

/// Event passed to an optional control hook for cooperative cancellation or
/// deterministic interruption testing.
#[derive(Debug, Clone)]
pub struct ReplayControlEvent<'a> {
    pub phase: ReplayPhase,
    pub generation_id: &'a str,
    pub source_key: Option<&'a str>,
    pub batch_index: usize,
    pub records_staged: usize,
}

/// Terminal disposition of a single `run_canonical_replay` invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayRunStatus {
    /// Isolated generation passed validation and was atomically activated.
    Activated,
    /// Bounded run paused cleanly at a durable checkpoint; active generation
    /// was left completely untouched.
    Paused,
    /// Activation was refused (validation failure, `--fail-on-gaps`, or
    /// concurrent withdrawal/fence change); earlier active generation remains
    /// intact and readable.
    Aborted,
}

/// Completeness classification for the replayed generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayCompleteness {
    /// Every discovered and required canonical source was eligible and replayed
    /// with zero irrecoverable gaps.
    Complete,
    /// One or more required or previously observed canonical sources were
    /// withheld, unavailable, or missing canonical records. Eligible sources
    /// were replayed without inventing missing usage.
    IncompleteWithGaps,
    /// Staging has not yet finished all sources (paused / interrupted).
    InProgress,
}

/// Per-source replay outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceReplayDisposition {
    Replayed,
    ReplayedPartialEstimates,
    Withheld,
    Withdrawn,
    MissingCanonicalData,
    InProgress,
}

/// Machine-readable classification of an irrecoverable replay gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapKind {
    WithheldRequiredSource,
    MissingRequiredSource,
    MissingCanonicalRecords,
    EmptyCanonicalConversation,
}

/// A single visible irrecoverable gap recorded during canonical replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayGap {
    pub kind: GapKind,
    pub source: String,
    pub details: String,
}

/// Exact vs estimated vs suppressed vs missing observation totals.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationBreakdown {
    pub total_canonical_messages_scanned: u64,
    pub deduplicated_messages: u64,
    pub duplicate_messages_skipped: u64,
    pub duplicate_conversations_collapsed: u64,
    pub exact_api_messages: u64,
    pub estimated_only_messages: u64,
    pub suppressed_messages: u64,
    pub missing_exact_usage_messages: u64,
    pub exact_api_tokens_total: i64,
    pub estimated_content_tokens_total: i64,
    pub withdrawn_conversations_excluded: u64,
    pub withheld_conversations_excluded: u64,
}

/// Per-source checkpoint & observation summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceReplaySummary {
    pub source_id: String,
    pub agent_slug: String,
    pub source_label: String,
    pub disposition: SourceReplayDisposition,
    pub conversations_scanned: u64,
    pub conversations_staged: u64,
    pub duplicate_conversations_collapsed: u64,
    pub messages_scanned: u64,
    pub messages_staged: u64,
    pub duplicate_messages_skipped: u64,
    pub exact_api_messages: u64,
    pub estimated_only_messages: u64,
    pub suppressed_messages: u64,
    pub withdrawn_conversations: u64,
    pub withheld_conversations: u64,
    pub empty_conversations: u64,
    pub batches_committed: u64,
    pub reconciled_after_staging: bool,
}

/// A single pre-activation validation check on the isolated generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayValidationCheck {
    pub id: String,
    pub ok: bool,
    pub details: String,
}

/// Resource bounds configured and observed during a replay invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayResourceBounds {
    pub conversation_batch_size: usize,
    pub message_batch_size: usize,
    pub max_page_bytes: usize,
    pub max_batches: Option<usize>,
    pub max_records: Option<usize>,
    pub budget_ms: Option<u64>,
    pub batches_committed_this_run: usize,
    pub records_scanned_this_run: usize,
    pub max_batch_rows_observed: usize,
    pub max_batch_bytes_observed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
}

/// Persisted active-generation metadata stored in `meta` upon atomic activation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveReplayGeneration {
    pub generation_id: String,
    pub activated_at_ms: i64,
    pub completeness: ReplayCompleteness,
    pub exact_usage_complete: bool,
    pub observations: ObservationBreakdown,
    pub gaps: Vec<ReplayGap>,
    pub withheld_sources: Vec<String>,
    pub withdrawn_sources: Vec<String>,
    pub sources: Vec<SourceReplaySummary>,
}

/// Full structured report returned by `run_canonical_replay`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalReplayReport {
    pub generation_id: String,
    pub resumed: bool,
    pub status: ReplayRunStatus,
    pub activated: bool,
    pub earlier_generation_preserved: bool,
    pub completeness: ReplayCompleteness,
    pub exact_usage_complete: bool,
    pub validation_passed: bool,
    pub validation_checks: Vec<ReplayValidationCheck>,
    pub observations: ObservationBreakdown,
    pub gaps: Vec<ReplayGap>,
    pub withheld_sources: Vec<String>,
    pub withdrawn_sources: Vec<String>,
    pub sources: Vec<SourceReplaySummary>,
    pub resource_bounds: ReplayResourceBounds,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abort_reason: Option<String>,
    pub elapsed_ms: u64,
}

// ---------------------------------------------------------------------------
// Internal staging types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StagedGenerationMeta {
    stage_schema_version: u32,
    generation_id: String,
    started_at_ms: i64,
    required_sources: Vec<String>,
    withheld_sources: Vec<String>,
    initial_privacy_epoch: u64,
    prior_active_sources: Vec<(String, String)>,
    rollups_materialized: bool,
}

#[derive(Debug, Clone)]
struct DiscoveredSource {
    source_key: String,
    source_id: String,
    agent_slug: String,
    agent_ids: Vec<i64>,
    fingerprint: String,
}

#[derive(Debug, Clone)]
struct CheckpointRow {
    source_key: String,
    source_id: String,
    agent_slug: String,
    status: String,
    last_conversation_id: Option<i64>,
    last_message_id: Option<i64>,
    source_fingerprint: String,
    conversations_scanned: i64,
    conversations_staged: i64,
    duplicate_conversations_collapsed: i64,
    messages_scanned: i64,
    messages_staged: i64,
    duplicate_messages_skipped: i64,
    exact_api_messages: i64,
    estimated_only_messages: i64,
    suppressed_messages: i64,
    withdrawn_conversations: i64,
    withheld_conversations: i64,
    empty_conversations: i64,
    batches_committed: i64,
    reconciled_after_staging: bool,
}

#[derive(Debug, Clone, Default)]
struct TombstoneSnapshot {
    forgotten_source_paths: HashSet<String>,
    forgotten_conversations: HashSet<(String, String, String, String)>,
    forgotten_conv_sources: BTreeSet<(String, String)>,
    privacy_epoch: u64,
    privacy_pending: bool,
    digest: String,
}

impl TombstoneSnapshot {
    fn is_conversation_withdrawn(
        &self,
        source_id: &str,
        agent_slug: &str,
        source_path: &str,
        external_id: Option<&str>,
    ) -> bool {
        if self.forgotten_source_paths.contains(source_path) {
            return true;
        }
        if let Some(ext) = external_id.map(str::trim).filter(|s| !s.is_empty())
            && self.forgotten_conversations.contains(&(
                source_id.to_owned(),
                agent_slug.to_owned(),
                source_path.to_owned(),
                ext.to_owned(),
            ))
        {
            return true;
        }
        false
    }
}

#[derive(Debug, Clone)]
struct CanonicalConversationHeader {
    id: i64,
    agent_id: i64,
    workspace_id: Option<i64>,
    source_id: String,
    external_id: Option<String>,
    source_path: String,
    started_at: Option<i64>,
}

#[derive(Debug, Clone)]
struct CompactStagedRecord {
    dedup_key: String,
    source_key: String,
    conv_dedup_key: String,
    conversation_id: i64,
    agent_id: i64,
    workspace_id: Option<i64>,
    metrics: MessageMetricsEntry,
    total_tokens: Option<i64>,
    estimated_cost_usd: Option<f64>,
    data_source: TokenDataSource,
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Read the last atomically activated canonical replay generation metadata, if any.
pub fn read_active_replay_generation(conn: &Connection) -> Result<Option<ActiveReplayGeneration>> {
    if !table_exists(conn, "meta") {
        return Ok(None);
    }
    let raw: Option<String> = conn
        .query_row_map(
            "SELECT value FROM meta WHERE key = ?1",
            fparams![ANALYTICS_REPLAY_ACTIVE_GENERATION_META_KEY],
            |row| row.get_typed(0),
        )
        .optional()
        .context("reading active canonical replay generation metadata")?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let parsed: ActiveReplayGeneration = serde_json::from_str(&raw)
        .context("parsing active canonical replay generation metadata")?;
    Ok(Some(parsed))
}

/// Run bounded canonical analytics replay into an isolated generation.
pub fn run_canonical_replay(
    conn: &Connection,
    db_path: Option<&Path>,
    config: &CanonicalReplayConfig,
) -> Result<CanonicalReplayReport> {
    run_canonical_replay_with_control(conn, db_path, config, None)
}

/// Callback hook invoked at bounded replay checkpoints and before activation
/// commit for cooperative cancellation or deterministic interruption tests.
pub type ReplayControlHook<'a> = &'a mut dyn FnMut(&ReplayControlEvent<'_>) -> Result<()>;

/// Run bounded canonical analytics replay with an optional phase control hook
/// (for cooperative cancellation or deterministic interruption tests).
pub fn run_canonical_replay_with_control(
    conn: &Connection,
    db_path: Option<&Path>,
    config: &CanonicalReplayConfig,
    mut control: Option<ReplayControlHook<'_>>,
) -> Result<CanonicalReplayReport> {
    let run_start = Instant::now();
    validate_config(config)?;
    verify_canonical_prerequisites(conn)?;

    // Ensure `meta` exists so staging checkpoints can be persisted cleanly.
    conn.execute("CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
        .context("ensuring meta table exists for canonical replay")?;

    let pricing_table = if table_exists(conn, "model_pricing") {
        PricingTable::franken_load(conn).unwrap_or_else(|_| PricingTable::empty())
    } else {
        PricingTable::empty()
    };

    let (mut stage_meta, resumed) = initialize_or_resume_generation(conn, db_path, config)?;

    fire_control(
        &mut control,
        &ReplayControlEvent {
            phase: ReplayPhase::Initialize,
            generation_id: &stage_meta.generation_id,
            source_key: None,
            batch_index: 0,
            records_staged: 0,
        },
    )?;

    let mut bounds = ReplayResourceBounds {
        conversation_batch_size: config.conversation_batch_size,
        message_batch_size: config.message_batch_size,
        max_page_bytes: config.max_page_bytes,
        max_batches: config.max_batches,
        max_records: config.max_records,
        budget_ms: config.budget_ms,
        batches_committed_this_run: 0,
        records_scanned_this_run: 0,
        max_batch_rows_observed: 0,
        max_batch_bytes_observed: 0,
        pause_reason: None,
    };

    // Reconcile sources and execute bounded per-source checkpointed replay.
    // If a mid-rebuild withdrawal or delayed arrival changes any source after
    // its checkpoint, we purge only that source's staged slice and re-replay it
    // within a bounded number of reconciliation passes.
    let mut reconciled_pass = 0usize;
    let mut discovered_sources: Vec<DiscoveredSource>;
    let mut tombstones: TombstoneSnapshot;

    loop {
        reconciled_pass += 1;
        ensure!(
            reconciled_pass <= MAX_RECONCILIATION_PASSES,
            "canonical replay exceeded maximum reconciliation passes ({MAX_RECONCILIATION_PASSES}) due to continuous canonical mutations; earlier active generation preserved"
        );

        tombstones = load_tombstone_snapshot(conn, db_path)?;
        discovered_sources = discover_canonical_sources(conn, &tombstones, config)?;
        reconcile_staged_checkpoints(
            conn,
            &mut stage_meta,
            &discovered_sources,
            &tombstones,
            config,
        )?;

        let paused = replay_pending_sources(
            conn,
            &mut stage_meta,
            &discovered_sources,
            &tombstones,
            &pricing_table,
            config,
            run_start,
            &mut bounds,
            &mut control,
        )?;

        if paused {
            let (sources, gaps, withheld_sources, withdrawn_sources, observations) =
                build_stage_accounting(conn, &stage_meta, &tombstones, config)?;
            return Ok(CanonicalReplayReport {
                generation_id: stage_meta.generation_id,
                resumed,
                status: ReplayRunStatus::Paused,
                activated: false,
                earlier_generation_preserved: true,
                completeness: ReplayCompleteness::InProgress,
                exact_usage_complete: false,
                validation_passed: false,
                validation_checks: Vec::new(),
                observations,
                gaps,
                withheld_sources,
                withdrawn_sources,
                sources,
                resource_bounds: bounds,
                abort_reason: None,
                elapsed_ms: run_start.elapsed().as_millis() as u64,
            });
        }

        // Re-verify all sources against current canonical & withdrawal state
        // before materializing rollups so mid-rebuild withdrawals or delayed
        // arrivals during later sources are caught deterministically.
        let post_tombstones = load_tombstone_snapshot(conn, db_path)?;
        let post_sources = discover_canonical_sources(conn, &post_tombstones, config)?;
        if !any_source_drifted_since_checkpoint(conn, &post_sources, &post_tombstones, config)? {
            tombstones = post_tombstones;
            discovered_sources = post_sources;
            break;
        }
    }

    // Materialize isolated rollups from deduplicated staged per-message tables.
    fire_control(
        &mut control,
        &ReplayControlEvent {
            phase: ReplayPhase::RollupMaterialization,
            generation_id: &stage_meta.generation_id,
            source_key: None,
            batch_index: bounds.batches_committed_this_run,
            records_staged: bounds.records_scanned_this_run,
        },
    )?;
    materialize_isolated_rollups(conn, config)?;
    stage_meta.rollups_materialized = true;
    write_stage_meta(conn, &stage_meta)?;

    // Build complete gap & observation accounting.
    let (sources, gaps, withheld_sources, withdrawn_sources, observations) =
        build_stage_accounting(conn, &stage_meta, &tombstones, config)?;
    let completeness = if gaps.is_empty() {
        ReplayCompleteness::Complete
    } else {
        ReplayCompleteness::IncompleteWithGaps
    };
    let exact_usage_complete = gaps.is_empty() && observations.missing_exact_usage_messages == 0;

    // Pre-activation validation against the isolated generation.
    fire_control(
        &mut control,
        &ReplayControlEvent {
            phase: ReplayPhase::PreActivationValidation,
            generation_id: &stage_meta.generation_id,
            source_key: None,
            batch_index: bounds.batches_committed_this_run,
            records_staged: observations.deduplicated_messages as usize,
        },
    )?;
    let validation_checks = validate_isolated_generation(conn, &tombstones, config)?;
    let validation_passed = validation_checks.iter().all(|c| c.ok);

    if !validation_passed {
        let failed = validation_checks
            .iter()
            .filter(|c| !c.ok)
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(CanonicalReplayReport {
            generation_id: stage_meta.generation_id,
            resumed,
            status: ReplayRunStatus::Aborted,
            activated: false,
            earlier_generation_preserved: true,
            completeness,
            exact_usage_complete,
            validation_passed: false,
            validation_checks,
            observations,
            gaps,
            withheld_sources,
            withdrawn_sources,
            sources,
            resource_bounds: bounds,
            abort_reason: Some(format!(
                "isolated generation failed pre-activation validation: {failed}"
            )),
            elapsed_ms: run_start.elapsed().as_millis() as u64,
        });
    }

    if config.fail_on_gaps && completeness != ReplayCompleteness::Complete {
        return Ok(CanonicalReplayReport {
            generation_id: stage_meta.generation_id,
            resumed,
            status: ReplayRunStatus::Aborted,
            activated: false,
            earlier_generation_preserved: true,
            completeness,
            exact_usage_complete,
            validation_passed: true,
            validation_checks,
            observations,
            gaps,
            withheld_sources,
            withdrawn_sources,
            sources,
            resource_bounds: bounds,
            abort_reason: Some(
                "refused activation under --fail-on-gaps because irrecoverable canonical gaps exist; earlier active generation preserved"
                    .into(),
            ),
            elapsed_ms: run_start.elapsed().as_millis() as u64,
        });
    }

    // Atomic activation inside a single transaction.
    let active_generation = ActiveReplayGeneration {
        generation_id: stage_meta.generation_id.clone(),
        activated_at_ms: FrankenStorage::now_millis(),
        completeness,
        exact_usage_complete,
        observations: observations.clone(),
        gaps: gaps.clone(),
        withheld_sources: withheld_sources.clone(),
        withdrawn_sources: withdrawn_sources.clone(),
        sources: sources.clone(),
    };

    let activation = activate_isolated_generation(
        conn,
        db_path,
        &discovered_sources,
        &tombstones,
        config,
        &active_generation,
        bounds.batches_committed_this_run,
        &mut control,
    )?;

    if let Some(abort_reason) = activation {
        return Ok(CanonicalReplayReport {
            generation_id: stage_meta.generation_id,
            resumed,
            status: ReplayRunStatus::Aborted,
            activated: false,
            earlier_generation_preserved: true,
            completeness,
            exact_usage_complete,
            validation_passed: false,
            validation_checks,
            observations,
            gaps,
            withheld_sources,
            withdrawn_sources,
            sources,
            resource_bounds: bounds,
            abort_reason: Some(abort_reason),
            elapsed_ms: run_start.elapsed().as_millis() as u64,
        });
    }

    Ok(CanonicalReplayReport {
        generation_id: stage_meta.generation_id,
        resumed,
        status: ReplayRunStatus::Activated,
        activated: true,
        earlier_generation_preserved: false,
        completeness,
        exact_usage_complete,
        validation_passed: true,
        validation_checks,
        observations,
        gaps,
        withheld_sources,
        withdrawn_sources,
        sources,
        resource_bounds: bounds,
        abort_reason: None,
        elapsed_ms: run_start.elapsed().as_millis() as u64,
    })
}

// ---------------------------------------------------------------------------
// Validation & setup helpers
// ---------------------------------------------------------------------------

fn validate_config(config: &CanonicalReplayConfig) -> Result<()> {
    ensure!(
        config.conversation_batch_size > 0,
        "conversation_batch_size must be greater than zero"
    );
    ensure!(
        config.message_batch_size > 0,
        "message_batch_size must be greater than zero"
    );
    ensure!(
        config.max_page_bytes > 0,
        "max_page_bytes must be greater than zero"
    );
    if let Some(max_batches) = config.max_batches {
        ensure!(max_batches > 0, "max_batches must be greater than zero");
    }
    if let Some(max_records) = config.max_records {
        ensure!(max_records > 0, "max_records must be greater than zero");
    }
    if let Some(budget_ms) = config.budget_ms {
        ensure!(budget_ms > 0, "budget_ms must be greater than zero");
    }
    Ok(())
}

fn verify_canonical_prerequisites(conn: &Connection) -> Result<()> {
    for table in ["conversations", "messages", "agents"] {
        ensure!(
            table_exists(conn, table),
            "canonical archive table '{table}' is missing; cannot run canonical analytics replay"
        );
    }
    Ok(())
}

fn fire_control(
    control: &mut Option<ReplayControlHook<'_>>,
    event: &ReplayControlEvent<'_>,
) -> Result<()> {
    if let Some(hook) = control.as_mut() {
        hook(event)?;
    }
    Ok(())
}

fn make_source_key(source_id: &str, agent_slug: &str) -> String {
    format!(
        "{}:{source_id}:{}:{agent_slug}",
        source_id.len(),
        agent_slug.len()
    )
}

fn normalize_selectors(raw: &[String]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for item in raw {
        let trimmed = item.trim();
        if !trimmed.is_empty() {
            set.insert(trimmed.to_owned());
        }
    }
    set.into_iter().collect()
}

fn selector_matches_source(
    selector: &str,
    source_id: &str,
    agent_slug: &str,
    source_path: Option<&str>,
) -> bool {
    let s = selector.trim();
    if s.is_empty() {
        return false;
    }
    if s == source_id || s == agent_slug {
        return true;
    }
    if let Some((sid, slug)) = s.split_once('/').or_else(|| s.split_once(':'))
        && sid == source_id
        && (slug == agent_slug || slug == "*")
    {
        return true;
    }
    if let Some(path) = source_path
        && path == s
    {
        return true;
    }
    false
}

fn is_source_withheld(
    withheld: &[String],
    source_id: &str,
    agent_slug: &str,
    source_path: Option<&str>,
) -> bool {
    withheld
        .iter()
        .any(|sel| selector_matches_source(sel, source_id, agent_slug, source_path))
}

fn read_stage_meta(conn: &Connection) -> Result<Option<StagedGenerationMeta>> {
    let raw: Option<String> = conn
        .query_row_map(
            "SELECT value FROM meta WHERE key = ?1",
            fparams![ANALYTICS_REPLAY_STAGE_META_KEY],
            |row| row.get_typed(0),
        )
        .optional()
        .context("reading staged canonical replay metadata")?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    match serde_json::from_str::<StagedGenerationMeta>(&raw) {
        Ok(meta) => Ok(Some(meta)),
        Err(err) => {
            tracing::warn!(
                target: "cass::analytics::replay",
                error = %err,
                "unreadable staged canonical replay metadata; starting fresh isolated generation"
            );
            Ok(None)
        }
    }
}

fn write_stage_meta(conn: &Connection, meta: &StagedGenerationMeta) -> Result<()> {
    let json = serde_json::to_string(meta).context("serializing staged replay metadata")?;
    conn.execute_compat(
        "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
        fparams![ANALYTICS_REPLAY_STAGE_META_KEY, json.as_str()],
    )?;
    Ok(())
}

fn write_stage_meta_in_tx(tx: &Transaction<'_>, meta: &StagedGenerationMeta) -> Result<()> {
    let json = serde_json::to_string(meta).context("serializing staged replay metadata")?;
    tx.execute_compat(
        "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
        fparams![ANALYTICS_REPLAY_STAGE_META_KEY, json.as_str()],
    )?;
    Ok(())
}

fn all_stage_tables_exist(conn: &Connection) -> bool {
    ALL_STAGE_TABLES
        .iter()
        .all(|table| table_exists(conn, table))
}

fn create_stage_tables_in_tx(tx: &Transaction<'_>) -> Result<()> {
    tx.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {STAGE_CHECKPOINTS} (
            source_key TEXT PRIMARY KEY,
            source_id TEXT NOT NULL,
            agent_slug TEXT NOT NULL,
            status TEXT NOT NULL,
            last_conversation_id INTEGER,
            last_message_id INTEGER,
            source_fingerprint TEXT NOT NULL,
            conversations_scanned INTEGER NOT NULL DEFAULT 0,
            conversations_staged INTEGER NOT NULL DEFAULT 0,
            duplicate_conversations_collapsed INTEGER NOT NULL DEFAULT 0,
            messages_scanned INTEGER NOT NULL DEFAULT 0,
            messages_staged INTEGER NOT NULL DEFAULT 0,
            duplicate_messages_skipped INTEGER NOT NULL DEFAULT 0,
            exact_api_messages INTEGER NOT NULL DEFAULT 0,
            estimated_only_messages INTEGER NOT NULL DEFAULT 0,
            suppressed_messages INTEGER NOT NULL DEFAULT 0,
            withdrawn_conversations INTEGER NOT NULL DEFAULT 0,
            withheld_conversations INTEGER NOT NULL DEFAULT 0,
            empty_conversations INTEGER NOT NULL DEFAULT 0,
            batches_committed INTEGER NOT NULL DEFAULT 0,
            reconciled_after_staging INTEGER NOT NULL DEFAULT 0,
            updated_at_ms INTEGER NOT NULL
        )"
    ))?;

    tx.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {STAGE_CONVERSATIONS} (
            conv_dedup_key TEXT PRIMARY KEY,
            canonical_conversation_id INTEGER NOT NULL,
            source_key TEXT NOT NULL,
            source_id TEXT NOT NULL,
            agent_id INTEGER NOT NULL,
            agent_slug TEXT NOT NULL,
            workspace_id INTEGER,
            source_path TEXT NOT NULL,
            external_id TEXT,
            effective_started_at INTEGER,
            day_id INTEGER NOT NULL
        )"
    ))?;

    tx.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {STAGE_CONV_MEMBERS} (
            conversation_id INTEGER PRIMARY KEY,
            conv_dedup_key TEXT NOT NULL,
            source_key TEXT NOT NULL,
            source_id TEXT NOT NULL,
            agent_slug TEXT NOT NULL,
            source_path TEXT NOT NULL,
            external_id TEXT
        )"
    ))?;

    tx.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {STAGE_MESSAGE_METRICS} (
            dedup_key TEXT PRIMARY KEY,
            source_key TEXT NOT NULL,
            conversation_id INTEGER NOT NULL,
            conv_dedup_key TEXT NOT NULL,
            message_id INTEGER NOT NULL UNIQUE,
            created_at_ms INTEGER NOT NULL,
            hour_id INTEGER NOT NULL,
            day_id INTEGER NOT NULL,
            agent_slug TEXT NOT NULL,
            workspace_id INTEGER NOT NULL DEFAULT 0,
            source_id TEXT NOT NULL DEFAULT 'local',
            role TEXT NOT NULL,
            content_chars INTEGER NOT NULL,
            content_tokens_est INTEGER NOT NULL,
            model_name TEXT,
            model_family TEXT NOT NULL DEFAULT 'unknown',
            model_tier TEXT NOT NULL DEFAULT 'unknown',
            provider TEXT NOT NULL DEFAULT 'unknown',
            api_input_tokens INTEGER,
            api_output_tokens INTEGER,
            api_cache_read_tokens INTEGER,
            api_cache_creation_tokens INTEGER,
            api_thinking_tokens INTEGER,
            api_service_tier TEXT,
            api_data_source TEXT NOT NULL DEFAULT 'estimated',
            tool_call_count INTEGER NOT NULL DEFAULT 0,
            has_tool_calls INTEGER NOT NULL DEFAULT 0,
            has_plan INTEGER NOT NULL DEFAULT 0
        )"
    ))?;

    tx.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {STAGE_TOKEN_USAGE} (
            dedup_key TEXT PRIMARY KEY,
            source_key TEXT NOT NULL,
            message_id INTEGER NOT NULL UNIQUE,
            conversation_id INTEGER NOT NULL,
            conv_dedup_key TEXT NOT NULL,
            agent_id INTEGER NOT NULL,
            workspace_id INTEGER,
            source_id TEXT NOT NULL DEFAULT 'local',
            timestamp_ms INTEGER NOT NULL,
            day_id INTEGER NOT NULL,
            model_name TEXT,
            model_family TEXT,
            model_tier TEXT,
            service_tier TEXT,
            provider TEXT,
            input_tokens INTEGER,
            output_tokens INTEGER,
            cache_read_tokens INTEGER,
            cache_creation_tokens INTEGER,
            thinking_tokens INTEGER,
            total_tokens INTEGER,
            estimated_cost_usd REAL,
            role TEXT NOT NULL,
            content_chars INTEGER NOT NULL,
            has_tool_calls INTEGER NOT NULL DEFAULT 0,
            tool_call_count INTEGER NOT NULL DEFAULT 0,
            data_source TEXT NOT NULL DEFAULT 'estimated'
        )"
    ))?;

    tx.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {STAGE_USAGE_HOURLY} (
            hour_id INTEGER NOT NULL,
            agent_slug TEXT NOT NULL,
            workspace_id INTEGER NOT NULL DEFAULT 0,
            source_id TEXT NOT NULL DEFAULT 'local',
            message_count INTEGER NOT NULL DEFAULT 0,
            user_message_count INTEGER NOT NULL DEFAULT 0,
            assistant_message_count INTEGER NOT NULL DEFAULT 0,
            tool_call_count INTEGER NOT NULL DEFAULT 0,
            plan_message_count INTEGER NOT NULL DEFAULT 0,
            api_coverage_message_count INTEGER NOT NULL DEFAULT 0,
            content_tokens_est_total INTEGER NOT NULL DEFAULT 0,
            content_tokens_est_user INTEGER NOT NULL DEFAULT 0,
            content_tokens_est_assistant INTEGER NOT NULL DEFAULT 0,
            api_tokens_total INTEGER NOT NULL DEFAULT 0,
            api_input_tokens_total INTEGER NOT NULL DEFAULT 0,
            api_output_tokens_total INTEGER NOT NULL DEFAULT 0,
            api_cache_read_tokens_total INTEGER NOT NULL DEFAULT 0,
            api_cache_creation_tokens_total INTEGER NOT NULL DEFAULT 0,
            api_thinking_tokens_total INTEGER NOT NULL DEFAULT 0,
            last_updated INTEGER NOT NULL DEFAULT 0,
            plan_content_tokens_est_total INTEGER NOT NULL DEFAULT 0,
            plan_api_tokens_total INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (hour_id, agent_slug, workspace_id, source_id)
        )"
    ))?;

    tx.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {STAGE_USAGE_DAILY} (
            day_id INTEGER NOT NULL,
            agent_slug TEXT NOT NULL,
            workspace_id INTEGER NOT NULL DEFAULT 0,
            source_id TEXT NOT NULL DEFAULT 'local',
            message_count INTEGER NOT NULL DEFAULT 0,
            user_message_count INTEGER NOT NULL DEFAULT 0,
            assistant_message_count INTEGER NOT NULL DEFAULT 0,
            tool_call_count INTEGER NOT NULL DEFAULT 0,
            plan_message_count INTEGER NOT NULL DEFAULT 0,
            api_coverage_message_count INTEGER NOT NULL DEFAULT 0,
            content_tokens_est_total INTEGER NOT NULL DEFAULT 0,
            content_tokens_est_user INTEGER NOT NULL DEFAULT 0,
            content_tokens_est_assistant INTEGER NOT NULL DEFAULT 0,
            api_tokens_total INTEGER NOT NULL DEFAULT 0,
            api_input_tokens_total INTEGER NOT NULL DEFAULT 0,
            api_output_tokens_total INTEGER NOT NULL DEFAULT 0,
            api_cache_read_tokens_total INTEGER NOT NULL DEFAULT 0,
            api_cache_creation_tokens_total INTEGER NOT NULL DEFAULT 0,
            api_thinking_tokens_total INTEGER NOT NULL DEFAULT 0,
            last_updated INTEGER NOT NULL DEFAULT 0,
            plan_content_tokens_est_total INTEGER NOT NULL DEFAULT 0,
            plan_api_tokens_total INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (day_id, agent_slug, workspace_id, source_id)
        )"
    ))?;

    tx.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {STAGE_USAGE_MODELS_DAILY} (
            day_id INTEGER NOT NULL,
            agent_slug TEXT NOT NULL,
            workspace_id INTEGER NOT NULL DEFAULT 0,
            source_id TEXT NOT NULL DEFAULT 'local',
            model_family TEXT NOT NULL DEFAULT 'unknown',
            model_tier TEXT NOT NULL DEFAULT 'unknown',
            message_count INTEGER NOT NULL DEFAULT 0,
            user_message_count INTEGER NOT NULL DEFAULT 0,
            assistant_message_count INTEGER NOT NULL DEFAULT 0,
            tool_call_count INTEGER NOT NULL DEFAULT 0,
            plan_message_count INTEGER NOT NULL DEFAULT 0,
            api_coverage_message_count INTEGER NOT NULL DEFAULT 0,
            content_tokens_est_total INTEGER NOT NULL DEFAULT 0,
            content_tokens_est_user INTEGER NOT NULL DEFAULT 0,
            content_tokens_est_assistant INTEGER NOT NULL DEFAULT 0,
            api_tokens_total INTEGER NOT NULL DEFAULT 0,
            api_input_tokens_total INTEGER NOT NULL DEFAULT 0,
            api_output_tokens_total INTEGER NOT NULL DEFAULT 0,
            api_cache_read_tokens_total INTEGER NOT NULL DEFAULT 0,
            api_cache_creation_tokens_total INTEGER NOT NULL DEFAULT 0,
            api_thinking_tokens_total INTEGER NOT NULL DEFAULT 0,
            last_updated INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (day_id, agent_slug, workspace_id, source_id, model_family, model_tier)
        )"
    ))?;

    tx.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {STAGE_TOKEN_DAILY_STATS} (
            day_id INTEGER NOT NULL,
            agent_slug TEXT NOT NULL,
            source_id TEXT NOT NULL DEFAULT 'all',
            model_family TEXT NOT NULL DEFAULT 'all',
            api_call_count INTEGER NOT NULL DEFAULT 0,
            user_message_count INTEGER NOT NULL DEFAULT 0,
            assistant_message_count INTEGER NOT NULL DEFAULT 0,
            tool_message_count INTEGER NOT NULL DEFAULT 0,
            total_input_tokens INTEGER NOT NULL DEFAULT 0,
            total_output_tokens INTEGER NOT NULL DEFAULT 0,
            total_cache_read_tokens INTEGER NOT NULL DEFAULT 0,
            total_cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
            total_thinking_tokens INTEGER NOT NULL DEFAULT 0,
            grand_total_tokens INTEGER NOT NULL DEFAULT 0,
            total_content_chars INTEGER NOT NULL DEFAULT 0,
            total_tool_calls INTEGER NOT NULL DEFAULT 0,
            estimated_cost_usd REAL NOT NULL DEFAULT 0.0,
            session_count INTEGER NOT NULL DEFAULT 0,
            last_updated INTEGER NOT NULL,
            PRIMARY KEY (day_id, agent_slug, source_id, model_family)
        )"
    ))?;

    tx.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {STAGE_DAILY_STATS} (
            day_id INTEGER NOT NULL,
            agent_slug TEXT NOT NULL,
            source_id TEXT NOT NULL DEFAULT 'all',
            session_count INTEGER NOT NULL DEFAULT 0,
            message_count INTEGER NOT NULL DEFAULT 0,
            total_chars INTEGER NOT NULL DEFAULT 0,
            last_updated INTEGER NOT NULL,
            PRIMARY KEY (day_id, agent_slug, source_id)
        )"
    ))?;

    tx.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {STAGE_CONV_SUMMARIES} (
            conversation_id INTEGER PRIMARY KEY,
            total_input_tokens INTEGER,
            total_output_tokens INTEGER,
            total_cache_read_tokens INTEGER,
            total_cache_creation_tokens INTEGER,
            grand_total_tokens INTEGER,
            estimated_cost_usd REAL,
            primary_model TEXT,
            api_call_count INTEGER NOT NULL DEFAULT 0,
            tool_call_count INTEGER NOT NULL DEFAULT 0,
            user_message_count INTEGER NOT NULL DEFAULT 0,
            assistant_message_count INTEGER NOT NULL DEFAULT 0
        )"
    ))?;

    Ok(())
}

fn snapshot_prior_active_sources(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut pairs = BTreeSet::<(String, String)>::new();
    let agents = load_agents_map(conn)?;

    if table_exists(conn, "usage_daily")
        && table_has_column(conn, "usage_daily", "source_id")
        && table_has_column(conn, "usage_daily", "agent_slug")
        && let Ok(rows) = conn.query_map_collect(
            "SELECT DISTINCT source_id, agent_slug FROM usage_daily",
            &[],
            |row: &Row| Ok((row.get_typed::<String>(0)?, row.get_typed::<String>(1)?)),
        )
    {
        for (source_id, agent_slug) in rows {
            if source_id != "all" && agent_slug != "all" {
                pairs.insert((source_id, agent_slug));
            }
        }
    }

    if table_exists(conn, "token_daily_stats")
        && table_has_column(conn, "token_daily_stats", "source_id")
        && table_has_column(conn, "token_daily_stats", "agent_slug")
        && let Ok(rows) = conn.query_map_collect(
            "SELECT DISTINCT source_id, agent_slug FROM token_daily_stats
             WHERE source_id != 'all' AND agent_slug != 'all'",
            &[],
            |row: &Row| Ok((row.get_typed::<String>(0)?, row.get_typed::<String>(1)?)),
        )
    {
        for (source_id, agent_slug) in rows {
            pairs.insert((source_id, agent_slug));
        }
    }

    if table_exists(conn, "message_metrics")
        && table_has_column(conn, "message_metrics", "source_id")
        && table_has_column(conn, "message_metrics", "agent_slug")
        && let Ok(rows) = conn.query_map_collect(
            "SELECT DISTINCT source_id, agent_slug FROM message_metrics",
            &[],
            |row: &Row| Ok((row.get_typed::<String>(0)?, row.get_typed::<String>(1)?)),
        )
    {
        for (source_id, agent_slug) in rows {
            if source_id != "all" && agent_slug != "all" {
                pairs.insert((source_id, agent_slug));
            }
        }
    }

    if table_exists(conn, "token_usage")
        && table_has_column(conn, "token_usage", "source_id")
        && table_has_column(conn, "token_usage", "agent_id")
        && let Ok(rows) = conn.query_map_collect(
            "SELECT DISTINCT source_id, agent_id FROM token_usage",
            &[],
            |row: &Row| Ok((row.get_typed::<String>(0)?, row.get_typed::<i64>(1)?)),
        )
    {
        for (source_id, agent_id) in rows {
            let agent_slug = agents
                .get(&agent_id)
                .cloned()
                .unwrap_or_else(|| "unknown".into());
            if source_id != "all" && agent_slug != "all" {
                pairs.insert((source_id, agent_slug));
            }
        }
    }

    Ok(pairs.into_iter().collect())
}

fn initialize_or_resume_generation(
    conn: &Connection,
    db_path: Option<&Path>,
    config: &CanonicalReplayConfig,
) -> Result<(StagedGenerationMeta, bool)> {
    let required_norm = normalize_selectors(&config.required_sources);
    let withheld_norm = normalize_selectors(&config.withheld_sources);

    if !config.fresh_generation
        && all_stage_tables_exist(conn)
        && let Some(mut existing) = read_stage_meta(conn)?
        && existing.stage_schema_version == STAGE_SCHEMA_VERSION
    {
        // Update required/withheld selectors if the operator adjusted policy
        // across resumes; checkpoint reconciliation will evict newly withheld
        // slices cleanly.
        if existing.required_sources != required_norm || existing.withheld_sources != withheld_norm
        {
            existing.required_sources = required_norm;
            existing.withheld_sources = withheld_norm;
            existing.rollups_materialized = false;
            write_stage_meta(conn, &existing)?;
        }
        return Ok((existing, true));
    }

    let prior_active_sources = snapshot_prior_active_sources(conn)?;
    let (privacy_epoch, _) = db_path
        .map(crate::search::privacy::current_epoch_and_pending)
        .transpose()?
        .unwrap_or((0, false));
    let started_at_ms = FrankenStorage::now_millis();
    let generation_id = format!("replay-{started_at_ms}-{:016x}", rand::random::<u64>());
    let meta = StagedGenerationMeta {
        stage_schema_version: STAGE_SCHEMA_VERSION,
        generation_id,
        started_at_ms,
        required_sources: required_norm,
        withheld_sources: withheld_norm,
        initial_privacy_epoch: privacy_epoch,
        prior_active_sources,
        rollups_materialized: false,
    };

    let mut tx = conn.transaction()?;
    for table in ALL_STAGE_TABLES {
        tx.execute(&format!("DROP TABLE IF EXISTS {table}"))?;
    }
    create_stage_tables_in_tx(&tx)?;
    write_stage_meta_in_tx(&tx, &meta)?;
    tx.commit()?;

    Ok((meta, false))
}

// ---------------------------------------------------------------------------
// Canonical source discovery, tombstones, and fingerprinting
// ---------------------------------------------------------------------------

fn load_agents_map(conn: &Connection) -> Result<HashMap<i64, String>> {
    let rows = conn.query_map_collect("SELECT id, slug FROM agents", &[], |row: &Row| {
        Ok((row.get_typed::<i64>(0)?, row.get_typed::<String>(1)?))
    })?;
    Ok(rows.into_iter().collect())
}

fn load_tombstone_snapshot(conn: &Connection, db_path: Option<&Path>) -> Result<TombstoneSnapshot> {
    let mut snap = TombstoneSnapshot::default();
    let mut hasher = blake3::Hasher::new();

    if let Some(path) = db_path {
        let (epoch, pending) = crate::search::privacy::current_epoch_and_pending(path)?;
        snap.privacy_epoch = epoch;
        snap.privacy_pending = pending;
        hasher.update(b"privacy:");
        hasher.update(&epoch.to_le_bytes());
        hasher.update(&[u8::from(pending)]);
    }

    if table_exists(conn, "forgotten_sources") {
        let mut paths = conn.query_map_collect(
            "SELECT source_path, COALESCE(size_bytes, -1), COALESCE(mtime_ms, -1), COALESCE(forgotten_at_ms, 0)
             FROM forgotten_sources ORDER BY source_path",
            &[],
            |row: &Row| {
                Ok((
                    row.get_typed::<String>(0)?,
                    row.get_typed::<i64>(1)?,
                    row.get_typed::<i64>(2)?,
                    row.get_typed::<i64>(3)?,
                ))
            },
        )?;
        paths.sort();
        hasher.update(b"fs:");
        for (path, size, mtime, at) in paths {
            hasher.update(&(path.len() as u64).to_le_bytes());
            hasher.update(path.as_bytes());
            hasher.update(&size.to_le_bytes());
            hasher.update(&mtime.to_le_bytes());
            hasher.update(&at.to_le_bytes());
            snap.forgotten_source_paths.insert(path);
        }
    }

    if table_exists(conn, "forgotten_conversations") {
        let mut rows = conn.query_map_collect(
            "SELECT source_id, agent_slug, source_path, external_id, COALESCE(forgotten_at_ms, 0)
             FROM forgotten_conversations
             ORDER BY source_id, agent_slug, source_path, external_id",
            &[],
            |row: &Row| {
                Ok((
                    row.get_typed::<String>(0)?,
                    row.get_typed::<String>(1)?,
                    row.get_typed::<String>(2)?,
                    row.get_typed::<String>(3)?,
                    row.get_typed::<i64>(4)?,
                ))
            },
        )?;
        rows.sort();
        hasher.update(b"fc:");
        for (source_id, agent_slug, source_path, external_id, at) in rows {
            for field in [&source_id, &agent_slug, &source_path, &external_id] {
                hasher.update(&(field.len() as u64).to_le_bytes());
                hasher.update(field.as_bytes());
            }
            hasher.update(&at.to_le_bytes());
            snap.forgotten_conv_sources
                .insert((source_id.clone(), agent_slug.clone()));
            snap.forgotten_conversations
                .insert((source_id, agent_slug, source_path, external_id));
        }
    }

    snap.digest = hasher.finalize().to_hex().to_string();
    Ok(snap)
}

fn compute_source_fingerprint(
    conn: &Connection,
    source_id: &str,
    agent_ids: &[i64],
    tombstones: &TombstoneSnapshot,
    conversation_batch_size: usize,
) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"src:");
    hasher.update(&(source_id.len() as u64).to_le_bytes());
    hasher.update(source_id.as_bytes());
    hasher.update(b"tomb:");
    hasher.update(tombstones.digest.as_bytes());

    let has_extra_bin_col = table_has_column(conn, "messages", "extra_bin");
    let has_source_id_col = table_has_column(conn, "conversations", "source_id");
    let extra_bin_expr = if has_extra_bin_col {
        "COALESCE(SUM(COALESCE(LENGTH(extra_bin), 0)), 0)"
    } else {
        "0"
    };
    let msg_stats_stmt = conn.prepare(&format!(
        "SELECT COUNT(*),
                COALESCE(MIN(id), 0),
                COALESCE(MAX(id), 0),
                COALESCE(MAX(idx), 0),
                COALESCE(SUM(COALESCE(created_at, 0)), 0),
                COALESCE(SUM(COALESCE(LENGTH(CAST(content AS BLOB)), 0)), 0),
                COALESCE(SUM(COALESCE(LENGTH(CAST(extra_json AS BLOB)), 0)), 0),
                {extra_bin_expr}
         FROM messages
         WHERE conversation_id = ?1"
    ))?;

    let mut sorted_agent_ids = agent_ids.to_vec();
    sorted_agent_ids.sort_unstable();
    sorted_agent_ids.dedup();

    for agent_id in sorted_agent_ids {
        let mut first_page = true;
        let mut last_conv_id = i64::MIN;
        loop {
            let convs = if has_source_id_col {
                if first_page {
                    conn.query_map_collect(
                        "SELECT id, COALESCE(started_at, 0), COALESCE(ended_at, 0),
                                COALESCE(workspace_id, -1), source_path, COALESCE(external_id, '')
                         FROM conversations
                         WHERE source_id = ?1 AND agent_id = ?2
                         ORDER BY id
                         LIMIT ?3",
                        fparams![source_id, agent_id, conversation_batch_size as i64],
                        |row: &Row| {
                            Ok((
                                row.get_typed::<i64>(0)?,
                                row.get_typed::<i64>(1)?,
                                row.get_typed::<i64>(2)?,
                                row.get_typed::<i64>(3)?,
                                row.get_typed::<String>(4)?,
                                row.get_typed::<String>(5)?,
                            ))
                        },
                    )?
                } else {
                    conn.query_map_collect(
                        "SELECT id, COALESCE(started_at, 0), COALESCE(ended_at, 0),
                                COALESCE(workspace_id, -1), source_path, COALESCE(external_id, '')
                         FROM conversations
                         WHERE source_id = ?1 AND agent_id = ?2 AND id > ?3
                         ORDER BY id
                         LIMIT ?4",
                        fparams![
                            source_id,
                            agent_id,
                            last_conv_id,
                            conversation_batch_size as i64
                        ],
                        |row: &Row| {
                            Ok((
                                row.get_typed::<i64>(0)?,
                                row.get_typed::<i64>(1)?,
                                row.get_typed::<i64>(2)?,
                                row.get_typed::<i64>(3)?,
                                row.get_typed::<String>(4)?,
                                row.get_typed::<String>(5)?,
                            ))
                        },
                    )?
                }
            } else if first_page {
                conn.query_map_collect(
                    "SELECT id, COALESCE(started_at, 0), COALESCE(ended_at, 0),
                            COALESCE(workspace_id, -1), source_path, COALESCE(external_id, '')
                     FROM conversations
                     WHERE agent_id = ?1
                     ORDER BY id
                     LIMIT ?2",
                    fparams![agent_id, conversation_batch_size as i64],
                    |row: &Row| {
                        Ok((
                            row.get_typed::<i64>(0)?,
                            row.get_typed::<i64>(1)?,
                            row.get_typed::<i64>(2)?,
                            row.get_typed::<i64>(3)?,
                            row.get_typed::<String>(4)?,
                            row.get_typed::<String>(5)?,
                        ))
                    },
                )?
            } else {
                conn.query_map_collect(
                    "SELECT id, COALESCE(started_at, 0), COALESCE(ended_at, 0),
                            COALESCE(workspace_id, -1), source_path, COALESCE(external_id, '')
                     FROM conversations
                     WHERE agent_id = ?1 AND id > ?2
                     ORDER BY id
                     LIMIT ?3",
                    fparams![agent_id, last_conv_id, conversation_batch_size as i64],
                    |row: &Row| {
                        Ok((
                            row.get_typed::<i64>(0)?,
                            row.get_typed::<i64>(1)?,
                            row.get_typed::<i64>(2)?,
                            row.get_typed::<i64>(3)?,
                            row.get_typed::<String>(4)?,
                            row.get_typed::<String>(5)?,
                        ))
                    },
                )?
            };
            let Some(last) = convs.last() else {
                break;
            };
            let fetched = convs.len();
            last_conv_id = last.0;
            first_page = false;

            for (conv_id, started_at, ended_at, workspace_id, source_path, external_id) in convs {
                hasher.update(&conv_id.to_le_bytes());
                hasher.update(&started_at.to_le_bytes());
                hasher.update(&ended_at.to_le_bytes());
                hasher.update(&workspace_id.to_le_bytes());
                hasher.update(&(source_path.len() as u64).to_le_bytes());
                hasher.update(source_path.as_bytes());
                hasher.update(&(external_id.len() as u64).to_le_bytes());
                hasher.update(external_id.as_bytes());

                let stats_row = msg_stats_stmt
                    .query_row_with_params(&[frankensqlite::SqliteValue::Integer(conv_id)])?;
                for col in 0..8 {
                    let v: i64 = stats_row.get_typed(col)?;
                    hasher.update(&v.to_le_bytes());
                }
            }

            if fetched < conversation_batch_size {
                break;
            }
        }
    }

    Ok(hasher.finalize().to_hex().to_string())
}

fn discover_canonical_sources(
    conn: &Connection,
    tombstones: &TombstoneSnapshot,
    config: &CanonicalReplayConfig,
) -> Result<Vec<DiscoveredSource>> {
    let agents = load_agents_map(conn)?;
    let has_source_id = table_has_column(conn, "conversations", "source_id");
    let raw_pairs = if has_source_id {
        conn.query_map_collect(
            "SELECT DISTINCT source_id, agent_id FROM conversations ORDER BY source_id, agent_id",
            &[],
            |row: &Row| Ok((row.get_typed::<String>(0)?, row.get_typed::<i64>(1)?)),
        )?
    } else {
        conn.query_map_collect(
            "SELECT DISTINCT 'local', agent_id FROM conversations ORDER BY agent_id",
            &[],
            |row: &Row| Ok((row.get_typed::<String>(0)?, row.get_typed::<i64>(1)?)),
        )?
    };

    let mut grouped: BTreeMap<(String, String), Vec<i64>> = BTreeMap::new();
    for (source_id, agent_id) in raw_pairs {
        let slug = agents
            .get(&agent_id)
            .cloned()
            .unwrap_or_else(|| "unknown".into());
        grouped.entry((source_id, slug)).or_default().push(agent_id);
    }

    let mut out = Vec::with_capacity(grouped.len());
    for ((source_id, agent_slug), agent_ids) in grouped {
        let fingerprint = compute_source_fingerprint(
            conn,
            &source_id,
            &agent_ids,
            tombstones,
            config.conversation_batch_size,
        )?;
        let source_key = make_source_key(&source_id, &agent_slug);
        out.push(DiscoveredSource {
            source_key,
            source_id,
            agent_slug,
            agent_ids,
            fingerprint,
        });
    }
    Ok(out)
}

fn load_checkpoints(conn: &Connection) -> Result<BTreeMap<String, CheckpointRow>> {
    let rows = conn.query_map_collect(
        &format!(
            "SELECT source_key, source_id, agent_slug, status,
                    last_conversation_id, last_message_id, source_fingerprint,
                    conversations_scanned, conversations_staged, duplicate_conversations_collapsed,
                    messages_scanned, messages_staged, duplicate_messages_skipped,
                    exact_api_messages, estimated_only_messages, suppressed_messages,
                    withdrawn_conversations, withheld_conversations, empty_conversations,
                    batches_committed, reconciled_after_staging
             FROM {STAGE_CHECKPOINTS}
             ORDER BY source_id, agent_slug"
        ),
        &[],
        |row: &Row| {
            Ok(CheckpointRow {
                source_key: row.get_typed(0)?,
                source_id: row.get_typed(1)?,
                agent_slug: row.get_typed(2)?,
                status: row.get_typed(3)?,
                last_conversation_id: row.get_typed(4)?,
                last_message_id: row.get_typed(5)?,
                source_fingerprint: row.get_typed(6)?,
                conversations_scanned: row.get_typed(7)?,
                conversations_staged: row.get_typed(8)?,
                duplicate_conversations_collapsed: row.get_typed(9)?,
                messages_scanned: row.get_typed(10)?,
                messages_staged: row.get_typed(11)?,
                duplicate_messages_skipped: row.get_typed(12)?,
                exact_api_messages: row.get_typed(13)?,
                estimated_only_messages: row.get_typed(14)?,
                suppressed_messages: row.get_typed(15)?,
                withdrawn_conversations: row.get_typed(16)?,
                withheld_conversations: row.get_typed(17)?,
                empty_conversations: row.get_typed(18)?,
                batches_committed: row.get_typed(19)?,
                reconciled_after_staging: row.get_typed::<i64>(20)? != 0,
            })
        },
    )?;
    Ok(rows
        .into_iter()
        .map(|row| (row.source_key.clone(), row))
        .collect())
}

fn count_source_conversations_in_tx(
    tx: &Transaction<'_>,
    src: &DiscoveredSource,
    has_source_id_col: bool,
) -> Result<i64> {
    let mut total = 0_i64;
    for agent_id in &src.agent_ids {
        let count: i64 = if has_source_id_col {
            tx.query_row_map(
                "SELECT COUNT(*) FROM conversations WHERE source_id = ?1 AND agent_id = ?2",
                fparams![src.source_id.as_str(), *agent_id],
                |row: &Row| row.get_typed(0),
            )?
        } else {
            tx.query_row_map(
                "SELECT COUNT(*) FROM conversations WHERE agent_id = ?1",
                fparams![*agent_id],
                |row: &Row| row.get_typed(0),
            )?
        };
        total += count;
    }
    Ok(total)
}

fn purge_source_stage_in_tx(tx: &Transaction<'_>, source_key: &str) -> Result<()> {
    for table in [
        STAGE_MESSAGE_METRICS,
        STAGE_TOKEN_USAGE,
        STAGE_CONVERSATIONS,
        STAGE_CONV_MEMBERS,
    ] {
        tx.execute_compat(
            &format!("DELETE FROM {table} WHERE source_key = ?1"),
            fparams![source_key],
        )?;
    }
    Ok(())
}

fn staged_source_has_withdrawn_member(
    conn: &Connection,
    source_key: &str,
    tombstones: &TombstoneSnapshot,
) -> Result<bool> {
    let members = conn.query_map_collect(
        &format!(
            "SELECT conversation_id, source_id, agent_slug, source_path, external_id
             FROM {STAGE_CONV_MEMBERS}
             WHERE source_key = ?1"
        ),
        fparams![source_key],
        |row: &Row| {
            Ok((
                row.get_typed::<i64>(0)?,
                row.get_typed::<String>(1)?,
                row.get_typed::<String>(2)?,
                row.get_typed::<String>(3)?,
                row.get_typed::<Option<String>>(4)?,
            ))
        },
    )?;

    for (conv_id, source_id, agent_slug, source_path, external_id) in members {
        if tombstones.is_conversation_withdrawn(
            &source_id,
            &agent_slug,
            &source_path,
            external_id.as_deref(),
        ) {
            return Ok(true);
        }
        let exists: Option<i64> = conn
            .query_row_map(
                "SELECT 1 FROM conversations WHERE id = ?1 LIMIT 1",
                fparams![conv_id],
                |row| row.get_typed(0),
            )
            .optional()?;
        if exists.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn reconcile_staged_checkpoints(
    conn: &Connection,
    stage_meta: &mut StagedGenerationMeta,
    discovered: &[DiscoveredSource],
    tombstones: &TombstoneSnapshot,
    config: &CanonicalReplayConfig,
) -> Result<()> {
    let existing = load_checkpoints(conn)?;
    let discovered_by_key: HashMap<&str, &DiscoveredSource> = discovered
        .iter()
        .map(|src| (src.source_key.as_str(), src))
        .collect();
    let now_ms = FrankenStorage::now_millis();

    let mut tx = conn.transaction()?;
    let mut changed_any = false;

    // 1. Handle sources that were previously checkpointed but are now absent
    //    from canonical `conversations` (e.g. withdrawn via `forget` mid-rebuild).
    for (source_key, cp) in &existing {
        if discovered_by_key.contains_key(source_key.as_str()) {
            continue;
        }
        let staged_members: Vec<(String, Option<String>)> = tx.query_map_collect(
            &format!(
                "SELECT source_path, external_id FROM {STAGE_CONV_MEMBERS} WHERE source_key = ?1"
            ),
            fparams![source_key.as_str()],
            |row: &Row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        )?;
        let was_staged = !staged_members.is_empty() || cp.conversations_staged > 0;
        let has_tombstone = tombstones
            .forgotten_conv_sources
            .contains(&(cp.source_id.clone(), cp.agent_slug.clone()))
            || staged_members.iter().any(|(path, ext)| {
                tombstones.is_conversation_withdrawn(
                    &cp.source_id,
                    &cp.agent_slug,
                    path,
                    ext.as_deref(),
                )
            })
            || tombstones.privacy_epoch > stage_meta.initial_privacy_epoch;

        let new_status = if is_source_withheld(
            &config.withheld_sources,
            &cp.source_id,
            &cp.agent_slug,
            None,
        ) {
            "withheld"
        } else if has_tombstone {
            "withdrawn"
        } else {
            "missing"
        };

        if was_staged || cp.status != new_status {
            purge_source_stage_in_tx(&tx, source_key)?;
            let withdrawn_count = if new_status == "withdrawn" {
                cp.withdrawn_conversations
                    .max(cp.conversations_staged)
                    .max(1)
            } else {
                cp.withdrawn_conversations
            };
            tx.execute_compat(
                &format!(
                    "UPDATE {STAGE_CHECKPOINTS}
                     SET status = ?2,
                         last_conversation_id = NULL,
                         last_message_id = NULL,
                         conversations_scanned = 0,
                         conversations_staged = 0,
                         messages_staged = 0,
                         exact_api_messages = 0,
                         estimated_only_messages = 0,
                         suppressed_messages = 0,
                         withdrawn_conversations = ?3,
                         reconciled_after_staging = CASE WHEN ?4 != 0 THEN 1 ELSE reconciled_after_staging END,
                         updated_at_ms = ?5
                     WHERE source_key = ?1"
                ),
                fparams![
                    source_key.as_str(),
                    new_status,
                    withdrawn_count,
                    i64::from(was_staged),
                    now_ms
                ],
            )?;
            changed_any = true;
        }
    }

    // 2. Reconcile every currently discovered canonical source.
    let has_source_id_col = table_has_column(conn, "conversations", "source_id");
    for src in discovered {
        let withheld = is_source_withheld(
            &config.withheld_sources,
            &src.source_id,
            &src.agent_slug,
            None,
        );
        let withheld_conv_count: i64 = if withheld {
            count_source_conversations_in_tx(&tx, src, has_source_id_col)?
        } else {
            0
        };
        match existing.get(&src.source_key) {
            Some(cp) => {
                if withheld {
                    if cp.status != "withheld"
                        || cp.messages_staged > 0
                        || cp.withheld_conversations != withheld_conv_count
                    {
                        purge_source_stage_in_tx(&tx, &src.source_key)?;
                        tx.execute_compat(
                            &format!(
                                "UPDATE {STAGE_CHECKPOINTS}
                                 SET status = 'withheld',
                                     last_conversation_id = NULL,
                                     last_message_id = NULL,
                                     source_fingerprint = ?2,
                                     conversations_scanned = 0,
                                     conversations_staged = 0,
                                     messages_staged = 0,
                                     exact_api_messages = 0,
                                     estimated_only_messages = 0,
                                     suppressed_messages = 0,
                                     withheld_conversations = ?3,
                                     reconciled_after_staging = CASE WHEN ?4 != 0 THEN 1 ELSE reconciled_after_staging END,
                                     updated_at_ms = ?5
                                 WHERE source_key = ?1"
                            ),
                            fparams![
                                src.source_key.as_str(),
                                src.fingerprint.as_str(),
                                withheld_conv_count,
                                i64::from(cp.messages_staged > 0),
                                now_ms
                            ],
                        )?;
                        changed_any = true;
                    }
                    continue;
                }

                let fingerprint_changed = cp.source_fingerprint != src.fingerprint;
                let member_withdrawn = if !fingerprint_changed {
                    staged_source_has_withdrawn_member(conn, &src.source_key, tombstones)?
                } else {
                    false
                };

                if fingerprint_changed || member_withdrawn || cp.status == "withheld" {
                    let was_staged = cp.messages_staged > 0 || cp.conversations_staged > 0;
                    purge_source_stage_in_tx(&tx, &src.source_key)?;
                    tx.execute_compat(
                        &format!(
                            "UPDATE {STAGE_CHECKPOINTS}
                             SET status = 'pending',
                                 last_conversation_id = NULL,
                                 last_message_id = NULL,
                                 source_fingerprint = ?2,
                                 conversations_scanned = 0,
                                 conversations_staged = 0,
                                 duplicate_conversations_collapsed = 0,
                                 messages_scanned = 0,
                                 messages_staged = 0,
                                 duplicate_messages_skipped = 0,
                                 exact_api_messages = 0,
                                 estimated_only_messages = 0,
                                 suppressed_messages = 0,
                                 withdrawn_conversations = 0,
                                 withheld_conversations = 0,
                                 empty_conversations = 0,
                                 reconciled_after_staging = CASE WHEN ?3 != 0 THEN 1 ELSE reconciled_after_staging END,
                                 updated_at_ms = ?4
                             WHERE source_key = ?1"
                        ),
                        fparams![
                            src.source_key.as_str(),
                            src.fingerprint.as_str(),
                            i64::from(was_staged),
                            now_ms
                        ],
                    )?;
                    changed_any = true;
                }
            }
            None => {
                let status = if withheld { "withheld" } else { "pending" };
                tx.execute_compat(
                    &format!(
                        "INSERT INTO {STAGE_CHECKPOINTS} (
                            source_key, source_id, agent_slug, status,
                            source_fingerprint, withheld_conversations, updated_at_ms
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
                    ),
                    fparams![
                        src.source_key.as_str(),
                        src.source_id.as_str(),
                        src.agent_slug.as_str(),
                        status,
                        src.fingerprint.as_str(),
                        withheld_conv_count,
                        now_ms
                    ],
                )?;
                changed_any = true;
            }
        }
    }

    if changed_any {
        stage_meta.rollups_materialized = false;
        write_stage_meta_in_tx(&tx, stage_meta)?;
    }
    tx.commit()?;
    Ok(())
}

fn any_source_drifted_since_checkpoint(
    conn: &Connection,
    discovered: &[DiscoveredSource],
    tombstones: &TombstoneSnapshot,
    config: &CanonicalReplayConfig,
) -> Result<bool> {
    let checkpoints = load_checkpoints(conn)?;
    let discovered_by_key: HashMap<&str, &DiscoveredSource> = discovered
        .iter()
        .map(|src| (src.source_key.as_str(), src))
        .collect();

    for (key, cp) in &checkpoints {
        if !discovered_by_key.contains_key(key.as_str())
            && !matches!(cp.status.as_str(), "withheld" | "withdrawn" | "missing")
        {
            return Ok(true);
        }
        if matches!(cp.status.as_str(), "completed" | "in_progress")
            && staged_source_has_withdrawn_member(conn, key, tombstones)?
        {
            return Ok(true);
        }
    }

    for src in discovered {
        if is_source_withheld(
            &config.withheld_sources,
            &src.source_id,
            &src.agent_slug,
            None,
        ) {
            if let Some(cp) = checkpoints.get(&src.source_key)
                && cp.status != "withheld"
            {
                return Ok(true);
            }
            continue;
        }
        match checkpoints.get(&src.source_key) {
            Some(cp) if cp.status == "completed" && cp.source_fingerprint == src.fingerprint => {}
            _ => return Ok(true),
        }
    }

    Ok(false)
}

// ---------------------------------------------------------------------------
// Bounded per-source replay and stable deduplication
// ---------------------------------------------------------------------------

fn check_budget_pause(
    config: &CanonicalReplayConfig,
    run_start: Instant,
    bounds: &mut ReplayResourceBounds,
) -> bool {
    if let Some(max_batches) = config.max_batches
        && bounds.batches_committed_this_run >= max_batches
    {
        bounds.pause_reason = Some(format!("max_batches_reached ({max_batches})"));
        return true;
    }
    if let Some(max_records) = config.max_records
        && bounds.records_scanned_this_run >= max_records
    {
        bounds.pause_reason = Some(format!("max_records_reached ({max_records})"));
        return true;
    }
    if let Some(budget_ms) = config.budget_ms
        && run_start.elapsed().as_millis() as u64 >= budget_ms
    {
        bounds.pause_reason = Some(format!("budget_ms_reached ({budget_ms}ms)"));
        return true;
    }
    false
}

/// Normalize `projects/`-prefixed duplicate conversation external IDs ONLY when
/// a matching bare counterpart exists on the same `(source_id, agent_id, source_path)`.
fn canonical_external_id_for_conversation(
    conn: &Connection,
    conv: &CanonicalConversationHeader,
) -> Result<Option<String>> {
    let Some(raw_ext) = conv
        .external_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    if let Some(bare) = raw_ext.strip_prefix("projects/")
        && !bare.is_empty()
    {
        let has_source_id_col = table_has_column(conn, "conversations", "source_id");
        let has_bare_twin: Option<i64> = if has_source_id_col {
            conn.query_row_map(
                "SELECT 1 FROM conversations
                 WHERE source_id = ?1 AND agent_id = ?2 AND source_path = ?3 AND external_id = ?4
                 LIMIT 1",
                fparams![
                    conv.source_id.as_str(),
                    conv.agent_id,
                    conv.source_path.as_str(),
                    bare
                ],
                |row| row.get_typed(0),
            )
            .optional()?
        } else {
            conn.query_row_map(
                "SELECT 1 FROM conversations
                 WHERE agent_id = ?1 AND source_path = ?2 AND external_id = ?3
                 LIMIT 1",
                fparams![conv.agent_id, conv.source_path.as_str(), bare],
                |row| row.get_typed(0),
            )
            .optional()?
        };
        if has_bare_twin.is_some() {
            return Ok(Some(bare.to_owned()));
        }
    }
    Ok(Some(raw_ext.to_owned()))
}

fn compute_conv_dedup_key(
    source_id: &str,
    agent_slug: &str,
    source_path: &str,
    canonical_external_id: Option<&str>,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"cass-replay-conv-v1:");
    hasher.update(&(source_id.len() as u64).to_le_bytes());
    hasher.update(source_id.as_bytes());
    hasher.update(&(agent_slug.len() as u64).to_le_bytes());
    hasher.update(agent_slug.as_bytes());
    match canonical_external_id {
        Some(ext) => {
            hasher.update(b"ext:");
            hasher.update(&(ext.len() as u64).to_le_bytes());
            hasher.update(ext.as_bytes());
        }
        None => {
            hasher.update(b"path:");
            hasher.update(&(source_path.len() as u64).to_le_bytes());
            hasher.update(source_path.as_bytes());
        }
    }
    hasher.finalize().to_hex().to_string()
}

fn compute_message_dedup_key(
    conv_dedup_key: &str,
    created_at: Option<i64>,
    idx: i64,
    role: &str,
    author: Option<&str>,
    content: &str,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"cass-replay-msg-v1:");
    hasher.update(conv_dedup_key.as_bytes());
    match created_at {
        Some(ts) => {
            hasher.update(b"ts:");
            hasher.update(&ts.to_le_bytes());
        }
        None => {
            hasher.update(b"idx:");
            hasher.update(&idx.to_le_bytes());
        }
    }
    hasher.update(&(role.len() as u64).to_le_bytes());
    hasher.update(role.as_bytes());
    match author {
        Some(a) => {
            hasher.update(b"a1:");
            hasher.update(&(a.len() as u64).to_le_bytes());
            hasher.update(a.as_bytes());
        }
        None => {
            hasher.update(b"a0:");
        }
    }
    let content_hash = blake3::hash(content.as_bytes());
    hasher.update(content_hash.as_bytes());
    hasher.finalize().to_hex().to_string()
}

#[allow(clippy::too_many_arguments)]
fn replay_pending_sources(
    conn: &Connection,
    stage_meta: &mut StagedGenerationMeta,
    discovered: &[DiscoveredSource],
    tombstones: &TombstoneSnapshot,
    pricing_table: &PricingTable,
    config: &CanonicalReplayConfig,
    run_start: Instant,
    bounds: &mut ReplayResourceBounds,
    control: &mut Option<ReplayControlHook<'_>>,
) -> Result<bool> {
    let checkpoints = load_checkpoints(conn)?;
    let has_source_id_col = table_has_column(conn, "conversations", "source_id");
    let has_extra_bin_col = table_has_column(conn, "messages", "extra_bin");
    let has_author_col = table_has_column(conn, "messages", "author");

    for src in discovered {
        let Some(cp) = checkpoints.get(&src.source_key) else {
            continue;
        };
        if !matches!(cp.status.as_str(), "pending" | "in_progress") {
            continue;
        }

        let mut cur_conv_id = cp.last_conversation_id;
        let mut cur_msg_id = cp.last_message_id;

        loop {
            if check_budget_pause(config, run_start, bounds) {
                return Ok(true);
            }

            let conv_page = fetch_source_conversation_page(
                conn,
                src,
                has_source_id_col,
                cur_conv_id,
                cur_msg_id.is_some(),
                config.conversation_batch_size,
            )?;

            if conv_page.is_empty() {
                // Mark this source checkpoint complete.
                let now_ms = FrankenStorage::now_millis();
                let mut tx = conn.transaction()?;
                tx.execute_compat(
                    &format!(
                        "UPDATE {STAGE_CHECKPOINTS}
                         SET status = CASE
                                 WHEN conversations_staged = 0 AND withdrawn_conversations > 0 AND withheld_conversations = 0 THEN 'withdrawn'
                                 WHEN conversations_staged = 0 AND withheld_conversations > 0 THEN 'withheld'
                                 ELSE 'completed'
                             END,
                             last_message_id = NULL,
                             updated_at_ms = ?2
                         WHERE source_key = ?1"
                    ),
                    fparams![src.source_key.as_str(), now_ms],
                )?;
                tx.commit()?;
                break;
            }

            for conv in conv_page {
                if check_budget_pause(config, run_start, bounds) {
                    return Ok(true);
                }

                let resuming_this_conv = cur_conv_id == Some(conv.id) && cur_msg_id.is_some();
                let mut msg_cursor = if resuming_this_conv { cur_msg_id } else { None };

                // Check withdrawal and withholding before hydrating any message rows.
                let is_withdrawn = tombstones.is_conversation_withdrawn(
                    &conv.source_id,
                    &src.agent_slug,
                    &conv.source_path,
                    conv.external_id.as_deref(),
                );
                let is_withheld = is_source_withheld(
                    &config.withheld_sources,
                    &conv.source_id,
                    &src.agent_slug,
                    Some(&conv.source_path),
                );

                if is_withdrawn || is_withheld {
                    let now_ms = FrankenStorage::now_millis();
                    let mut tx = conn.transaction()?;
                    tx.execute_compat(
                        &format!(
                            "UPDATE {STAGE_CHECKPOINTS}
                             SET status = 'in_progress',
                                 last_conversation_id = ?2,
                                 last_message_id = NULL,
                                 conversations_scanned = conversations_scanned + 1,
                                 withdrawn_conversations = withdrawn_conversations + ?3,
                                 withheld_conversations = withheld_conversations + ?4,
                                 updated_at_ms = ?5
                             WHERE source_key = ?1"
                        ),
                        fparams![
                            src.source_key.as_str(),
                            conv.id,
                            i64::from(is_withdrawn),
                            i64::from(!is_withdrawn && is_withheld),
                            now_ms
                        ],
                    )?;
                    tx.commit()?;
                    cur_conv_id = Some(conv.id);
                    cur_msg_id = None;
                    continue;
                }

                let canonical_ext = canonical_external_id_for_conversation(conn, &conv)?;
                let conv_dedup_key = compute_conv_dedup_key(
                    &conv.source_id,
                    &src.agent_slug,
                    &conv.source_path,
                    canonical_ext.as_deref(),
                );
                let is_bare_preferred = conv
                    .external_id
                    .as_deref()
                    .is_some_and(|ext| !ext.trim().starts_with("projects/"));

                let conv_effective_started_at: Option<i64> = if let Some(ts) = conv.started_at {
                    Some(ts)
                } else {
                    conn.query_row_map(
                        "SELECT MIN(created_at) FROM messages WHERE conversation_id = ?1 AND created_at IS NOT NULL",
                        fparams![conv.id],
                        |row| row.get_typed::<Option<i64>>(0),
                    )?
                };
                let conv_day_id = conv_effective_started_at
                    .map(FrankenStorage::day_id_from_millis)
                    .unwrap_or(0);

                let mut saw_any_message_for_conv = resuming_this_conv;
                let mut conv_header_counted = resuming_this_conv;

                loop {
                    if check_budget_pause(config, run_start, bounds) {
                        return Ok(true);
                    }

                    let (page_limit, _estimated_page_bytes) = plan_bounded_message_page(
                        conn,
                        conv.id,
                        msg_cursor,
                        has_extra_bin_col,
                        config.message_batch_size,
                        config.max_page_bytes,
                    )?;

                    if page_limit == 0 {
                        if !saw_any_message_for_conv {
                            // Empty canonical conversation: no messages exist in `messages`.
                            let now_ms = FrankenStorage::now_millis();
                            let mut tx = conn.transaction()?;
                            tx.execute_compat(
                                &format!(
                                    "UPDATE {STAGE_CHECKPOINTS}
                                     SET status = 'in_progress',
                                         last_conversation_id = ?2,
                                         last_message_id = NULL,
                                         conversations_scanned = conversations_scanned + 1,
                                         empty_conversations = empty_conversations + 1,
                                         updated_at_ms = ?3
                                     WHERE source_key = ?1"
                                ),
                                fparams![src.source_key.as_str(), conv.id, now_ms],
                            )?;
                            tx.commit()?;
                        } else {
                            // Finished all messages in this conversation; clear intra-conv cursor.
                            let now_ms = FrankenStorage::now_millis();
                            let mut tx = conn.transaction()?;
                            tx.execute_compat(
                                &format!(
                                    "UPDATE {STAGE_CHECKPOINTS}
                                     SET last_conversation_id = ?2,
                                         last_message_id = NULL,
                                         updated_at_ms = ?3
                                     WHERE source_key = ?1"
                                ),
                                fparams![src.source_key.as_str(), conv.id, now_ms],
                            )?;
                            tx.commit()?;
                        }
                        cur_conv_id = Some(conv.id);
                        cur_msg_id = None;
                        break;
                    }

                    // Respect remaining `max_records` cap if set so a single page
                    // stays strictly within the requested record budget.
                    let effective_limit = if let Some(max_records) = config.max_records {
                        let remaining = max_records.saturating_sub(bounds.records_scanned_this_run);
                        if remaining == 0 {
                            bounds.pause_reason =
                                Some(format!("max_records_reached ({max_records})"));
                            return Ok(true);
                        }
                        page_limit.min(remaining)
                    } else {
                        page_limit
                    };

                    let raw_messages = fetch_message_page(
                        conn,
                        conv.id,
                        msg_cursor,
                        effective_limit,
                        has_extra_bin_col,
                        has_author_col,
                    )?;

                    let Some(last_raw) = raw_messages.last() else {
                        cur_conv_id = Some(conv.id);
                        cur_msg_id = None;
                        break;
                    };
                    let fetched_count = raw_messages.len();
                    let next_msg_id = last_raw.id;
                    let actual_page_bytes = raw_messages
                        .iter()
                        .map(|m| m.estimated_bytes)
                        .sum::<usize>();
                    bounds.max_batch_rows_observed =
                        bounds.max_batch_rows_observed.max(fetched_count);
                    bounds.max_batch_bytes_observed =
                        bounds.max_batch_bytes_observed.max(actual_page_bytes);

                    let mut compact_records = Vec::with_capacity(fetched_count);
                    for raw in &raw_messages {
                        compact_records.push(extract_compact_record(
                            raw,
                            &conv,
                            &src.source_key,
                            &src.agent_slug,
                            &conv_dedup_key,
                            conv_effective_started_at,
                            pricing_table,
                        ));
                    }
                    // Release raw content/JSON before opening the write transaction.
                    drop(raw_messages);

                    fire_control(
                        control,
                        &ReplayControlEvent {
                            phase: ReplayPhase::BeforeCheckpointCommit,
                            generation_id: &stage_meta.generation_id,
                            source_key: Some(&src.source_key),
                            batch_index: bounds.batches_committed_this_run + 1,
                            records_staged: bounds.records_scanned_this_run + fetched_count,
                        },
                    )?;

                    let now_ms = FrankenStorage::now_millis();
                    let mut tx = conn.transaction()?;

                    let (conv_staged_inc, dup_conv_inc, canonical_conv_id) =
                        upsert_staged_conversation_in_tx(
                            &tx,
                            &conv,
                            &src.source_key,
                            &src.agent_slug,
                            &conv_dedup_key,
                            conv_effective_started_at,
                            conv_day_id,
                            is_bare_preferred,
                            !conv_header_counted,
                        )?;

                    let mut batch_staged = 0_i64;
                    let mut batch_dup_msgs = 0_i64;
                    let mut batch_exact = 0_i64;
                    let mut batch_est = 0_i64;
                    let mut batch_suppressed = 0_i64;

                    for mut rec in compact_records {
                        rec.conversation_id = canonical_conv_id;
                        let outcome = upsert_staged_record_in_tx(&tx, &rec)?;
                        match outcome {
                            StageRecordOutcome::Inserted(TokenDataSource::Api) => {
                                batch_staged += 1;
                                batch_exact += 1;
                            }
                            StageRecordOutcome::Inserted(TokenDataSource::Estimated) => {
                                batch_staged += 1;
                                batch_est += 1;
                            }
                            StageRecordOutcome::Inserted(TokenDataSource::Suppressed) => {
                                batch_staged += 1;
                                batch_suppressed += 1;
                            }
                            StageRecordOutcome::UpgradedEstimatedToApi => {
                                batch_dup_msgs += 1;
                                batch_est -= 1;
                                batch_exact += 1;
                            }
                            StageRecordOutcome::DuplicateSkipped => {
                                batch_dup_msgs += 1;
                            }
                            StageRecordOutcome::SameMessageIdNoop => {}
                        }
                    }

                    let conv_scanned_inc = i64::from(!conv_header_counted);
                    tx.execute_compat(
                        &format!(
                            "UPDATE {STAGE_CHECKPOINTS}
                             SET status = 'in_progress',
                                 last_conversation_id = ?2,
                                 last_message_id = ?3,
                                 conversations_scanned = conversations_scanned + ?4,
                                 conversations_staged = conversations_staged + ?5,
                                 duplicate_conversations_collapsed = duplicate_conversations_collapsed + ?6,
                                 messages_scanned = messages_scanned + ?7,
                                 messages_staged = messages_staged + ?8,
                                 duplicate_messages_skipped = duplicate_messages_skipped + ?9,
                                 exact_api_messages = exact_api_messages + ?10,
                                 estimated_only_messages = estimated_only_messages + ?11,
                                 suppressed_messages = suppressed_messages + ?12,
                                 batches_committed = batches_committed + 1,
                                 updated_at_ms = ?13
                             WHERE source_key = ?1"
                        ),
                        fparams![
                            src.source_key.as_str(),
                            conv.id,
                            next_msg_id,
                            conv_scanned_inc,
                            conv_staged_inc,
                            dup_conv_inc,
                            fetched_count as i64,
                            batch_staged,
                            batch_dup_msgs,
                            batch_exact,
                            batch_est,
                            batch_suppressed,
                            now_ms
                        ],
                    )?;

                    stage_meta.rollups_materialized = false;
                    write_stage_meta_in_tx(&tx, stage_meta)?;
                    tx.commit()?;

                    saw_any_message_for_conv = true;
                    conv_header_counted = true;
                    msg_cursor = Some(next_msg_id);
                    bounds.batches_committed_this_run += 1;
                    bounds.records_scanned_this_run += fetched_count;

                    fire_control(
                        control,
                        &ReplayControlEvent {
                            phase: ReplayPhase::AfterCheckpointCommit,
                            generation_id: &stage_meta.generation_id,
                            source_key: Some(&src.source_key),
                            batch_index: bounds.batches_committed_this_run,
                            records_staged: bounds.records_scanned_this_run,
                        },
                    )?;
                }
            }
        }
    }

    Ok(false)
}

fn fetch_source_conversation_page(
    conn: &Connection,
    src: &DiscoveredSource,
    has_source_id_col: bool,
    last_conversation_id: Option<i64>,
    include_last: bool,
    limit: usize,
) -> Result<Vec<CanonicalConversationHeader>> {
    if src.agent_ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = (0..src.agent_ids.len())
        .map(|i| format!("?{}", i + 1))
        .collect::<Vec<_>>()
        .join(", ");

    let mut params: Vec<ParamValue> = src
        .agent_ids
        .iter()
        .copied()
        .map(ParamValue::from)
        .collect();
    let mut where_clauses = vec![format!("agent_id IN ({placeholders})")];

    if has_source_id_col {
        params.push(ParamValue::from(src.source_id.as_str()));
        where_clauses.push(format!("source_id = ?{}", params.len()));
    }

    if let Some(last_id) = last_conversation_id {
        params.push(ParamValue::from(last_id));
        if include_last {
            where_clauses.push(format!("id >= ?{}", params.len()));
        } else {
            where_clauses.push(format!("id > ?{}", params.len()));
        }
    }

    params.push(ParamValue::from(limit as i64));
    let limit_param = params.len();

    let source_col = if has_source_id_col {
        "source_id"
    } else {
        "'local'"
    };
    let sql = format!(
        "SELECT id, agent_id, workspace_id, {source_col}, external_id, source_path, started_at
         FROM conversations
         WHERE {}
         ORDER BY id
         LIMIT ?{limit_param}",
        where_clauses.join(" AND ")
    );

    let rows = conn.query_map_collect(&sql, &params, |row: &Row| {
        Ok(CanonicalConversationHeader {
            id: row.get_typed(0)?,
            agent_id: row.get_typed(1)?,
            workspace_id: row.get_typed(2)?,
            source_id: row.get_typed(3)?,
            external_id: row.get_typed(4)?,
            source_path: row.get_typed(5)?,
            started_at: row.get_typed(6)?,
        })
    })?;
    Ok(rows)
}

fn plan_bounded_message_page(
    conn: &Connection,
    conversation_id: i64,
    last_message_id: Option<i64>,
    has_extra_bin_col: bool,
    max_rows: usize,
    max_bytes: usize,
) -> Result<(usize, usize)> {
    let extra_bin_expr = if has_extra_bin_col {
        "+ COALESCE(LENGTH(extra_bin), 0)"
    } else {
        ""
    };
    let lengths: Vec<i64> = match last_message_id {
        None => conn.query_map_collect(
            &format!(
                "SELECT COALESCE(LENGTH(CAST(content AS BLOB)), 0)
                        + COALESCE(LENGTH(CAST(extra_json AS BLOB)), 0)
                        {extra_bin_expr}
                 FROM messages
                 WHERE conversation_id = ?1
                 ORDER BY id
                 LIMIT ?2"
            ),
            fparams![conversation_id, max_rows as i64],
            |row: &Row| row.get_typed(0),
        )?,
        Some(last_id) => conn.query_map_collect(
            &format!(
                "SELECT COALESCE(LENGTH(CAST(content AS BLOB)), 0)
                        + COALESCE(LENGTH(CAST(extra_json AS BLOB)), 0)
                        {extra_bin_expr}
                 FROM messages
                 WHERE conversation_id = ?1 AND id > ?2
                 ORDER BY id
                 LIMIT ?3"
            ),
            fparams![conversation_id, last_id, max_rows as i64],
            |row: &Row| row.get_typed(0),
        )?,
    };

    let mut count = 0usize;
    let mut bytes = 0usize;
    for len in lengths {
        let len_usize = usize::try_from(len.max(0)).unwrap_or(usize::MAX);
        let next = bytes.saturating_add(len_usize);
        if count > 0 && next > max_bytes {
            break;
        }
        bytes = next;
        count += 1;
    }
    Ok((count, bytes))
}

struct RawCanonicalMessage {
    id: i64,
    idx: i64,
    role: String,
    author: Option<String>,
    created_at: Option<i64>,
    content: String,
    extra_json: Option<serde_json::Value>,
    estimated_bytes: usize,
}

fn fetch_message_page(
    conn: &Connection,
    conversation_id: i64,
    last_message_id: Option<i64>,
    limit: usize,
    has_extra_bin_col: bool,
    has_author_col: bool,
) -> Result<Vec<RawCanonicalMessage>> {
    let extra_bin_select = if has_extra_bin_col {
        "extra_bin"
    } else {
        "NULL"
    };
    let author_select = if has_author_col { "author" } else { "NULL" };

    let decode = |row: &Row| -> std::result::Result<
        RawCanonicalMessage,
        crate::franken_sync::FrankenError,
    > {
        let content: String = row.get_typed(5)?;
        let extra_text: Option<String> = row.get_typed(6)?;
        let extra_bin: Option<Vec<u8>> = row.get_typed(7)?;
        let estimated_bytes = content.len()
            + extra_text.as_ref().map_or(0, String::len)
            + extra_bin.as_ref().map_or(0, Vec::len);
        let extra_json = extra_text
            .and_then(|s| serde_json::from_str(&s).ok())
            .or_else(|| extra_bin.and_then(|b| rmp_serde::from_slice(&b).ok()));
        Ok(RawCanonicalMessage {
            id: row.get_typed(0)?,
            idx: row.get_typed(1)?,
            role: row.get_typed(2)?,
            author: row.get_typed(3)?,
            created_at: row.get_typed(4)?,
            content,
            extra_json,
            estimated_bytes,
        })
    };

    let rows = match last_message_id {
        None => conn.query_map_collect(
            &format!(
                "SELECT id, idx, role, {author_select}, created_at, content, extra_json, {extra_bin_select}
                 FROM messages
                 WHERE conversation_id = ?1
                 ORDER BY id
                 LIMIT ?2"
            ),
            fparams![conversation_id, limit as i64],
            decode,
        )?,
        Some(last_id) => conn.query_map_collect(
            &format!(
                "SELECT id, idx, role, {author_select}, created_at, content, extra_json, {extra_bin_select}
                 FROM messages
                 WHERE conversation_id = ?1 AND id > ?2
                 ORDER BY id
                 LIMIT ?3"
            ),
            fparams![conversation_id, last_id, limit as i64],
            decode,
        )?,
    };
    Ok(rows)
}

fn extract_compact_record(
    raw: &RawCanonicalMessage,
    conv: &CanonicalConversationHeader,
    source_key: &str,
    agent_slug: &str,
    conv_dedup_key: &str,
    conv_effective_started_at: Option<i64>,
    pricing_table: &PricingTable,
) -> CompactStagedRecord {
    let extra = raw
        .extra_json
        .as_ref()
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let mut usage = if historical_raw_json(&extra).is_some() {
        extract_tokens_for_agent(
            agent_slug,
            &serde_json::Value::Null,
            &raw.content,
            &raw.role,
        )
    } else {
        extract_tokens_for_agent(agent_slug, &extra, &raw.content, &raw.role)
    };
    if agent_slug == "codebuff" {
        usage.tool_call_count = codebuff_tool_count(&extra);
        usage.has_tool_calls = usage.tool_call_count > 0;
    }

    // Strict epistemic guard: never mark a row as exact `api` usage when the
    // canonical record carries no actual token count observations, and never
    // carry API token counts or USD cost on non-`api` rows.
    if usage.data_source == TokenDataSource::Api
        && !usage.has_token_data()
        && usage.thinking_tokens.is_none()
    {
        usage.data_source = TokenDataSource::Estimated;
    }
    if usage.data_source != TokenDataSource::Api {
        usage.input_tokens = None;
        usage.output_tokens = None;
        usage.cache_read_tokens = None;
        usage.cache_creation_tokens = None;
        usage.thinking_tokens = None;
    }

    let ts = raw.created_at.or(conv_effective_started_at).unwrap_or(0);
    let day_id = FrankenStorage::day_id_from_millis(ts);
    let hour_id = FrankenStorage::hour_id_from_millis(ts);
    let content_chars = raw.content.len() as i64;
    let content_tokens_est = if usage.data_source == TokenDataSource::Suppressed {
        0
    } else {
        content_chars / 4
    };

    let model_info = usage.model_name.as_deref().map(normalize_model);
    let model_family = model_info
        .as_ref()
        .map(|i| i.family.clone())
        .unwrap_or_else(|| "unknown".into());
    let model_tier = model_info
        .as_ref()
        .map(|i| i.tier.clone())
        .unwrap_or_else(|| "unknown".into());
    let provider = usage
        .provider
        .clone()
        .or_else(|| model_info.as_ref().map(|i| i.provider.clone()))
        .unwrap_or_else(|| "unknown".into());

    let total_tokens = if usage.data_source == TokenDataSource::Api {
        usage.total_tokens()
    } else {
        None
    };
    let estimated_cost_usd = if usage.data_source == TokenDataSource::Api {
        pricing_table.compute_cost(
            usage.model_name.as_deref(),
            day_id,
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_creation_tokens,
        )
    } else {
        None
    };

    let dedup_key = compute_message_dedup_key(
        conv_dedup_key,
        raw.created_at,
        raw.idx,
        &raw.role,
        raw.author.as_deref(),
        &raw.content,
    );

    let data_source = usage.data_source.clone();
    let metrics = MessageMetricsEntry {
        message_id: raw.id,
        created_at_ms: ts,
        hour_id,
        day_id,
        agent_slug: agent_slug.to_owned(),
        workspace_id: conv.workspace_id.unwrap_or(0),
        source_id: conv.source_id.clone(),
        role: raw.role.clone(),
        content_chars,
        content_tokens_est,
        model_name: usage.model_name,
        model_family,
        model_tier,
        provider,
        api_input_tokens: usage.input_tokens,
        api_output_tokens: usage.output_tokens,
        api_cache_read_tokens: usage.cache_read_tokens,
        api_cache_creation_tokens: usage.cache_creation_tokens,
        api_thinking_tokens: usage.thinking_tokens,
        api_service_tier: usage.service_tier,
        api_data_source: data_source.as_str().to_owned(),
        tool_call_count: i64::from(usage.tool_call_count),
        has_tool_calls: usage.has_tool_calls,
        has_plan: has_plan_for_role(&raw.role, &raw.content),
    };

    CompactStagedRecord {
        dedup_key,
        source_key: source_key.to_owned(),
        conv_dedup_key: conv_dedup_key.to_owned(),
        conversation_id: conv.id,
        agent_id: conv.agent_id,
        workspace_id: conv.workspace_id,
        metrics,
        total_tokens,
        estimated_cost_usd,
        data_source,
    }
}

#[allow(clippy::too_many_arguments)]
fn upsert_staged_conversation_in_tx(
    tx: &Transaction<'_>,
    conv: &CanonicalConversationHeader,
    source_key: &str,
    agent_slug: &str,
    conv_dedup_key: &str,
    effective_started_at: Option<i64>,
    day_id: i64,
    is_bare_preferred: bool,
    count_this_conv: bool,
) -> Result<(i64, i64, i64)> {
    // Track membership for mid-rebuild withdrawal detection.
    tx.execute_compat(
        &format!(
            "INSERT OR IGNORE INTO {STAGE_CONV_MEMBERS} (
                conversation_id, conv_dedup_key, source_key, source_id, agent_slug, source_path, external_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
        ),
        fparams![
            conv.id,
            conv_dedup_key,
            source_key,
            conv.source_id.as_str(),
            agent_slug,
            conv.source_path.as_str(),
            conv.external_id.as_deref()
        ],
    )?;

    let existing: Option<(i64, Option<i64>, Option<String>)> = tx
        .query_row_map(
            &format!(
                "SELECT canonical_conversation_id, effective_started_at, external_id
                 FROM {STAGE_CONVERSATIONS}
                 WHERE conv_dedup_key = ?1"
            ),
            fparams![conv_dedup_key],
            |row: &Row| Ok((row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?)),
        )
        .optional()?;

    match existing {
        None => {
            tx.execute_compat(
                &format!(
                    "INSERT INTO {STAGE_CONVERSATIONS} (
                        conv_dedup_key, canonical_conversation_id, source_key, source_id,
                        agent_id, agent_slug, workspace_id, source_path, external_id,
                        effective_started_at, day_id
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"
                ),
                fparams![
                    conv_dedup_key,
                    conv.id,
                    source_key,
                    conv.source_id.as_str(),
                    conv.agent_id,
                    agent_slug,
                    conv.workspace_id,
                    conv.source_path.as_str(),
                    conv.external_id.as_deref(),
                    effective_started_at,
                    day_id
                ],
            )?;
            Ok((i64::from(count_this_conv), 0, conv.id))
        }
        Some((existing_id, existing_started_at, existing_ext)) => {
            let existing_is_bare = existing_ext
                .as_deref()
                .is_some_and(|ext| !ext.trim().starts_with("projects/"));
            let promote_id = if (is_bare_preferred && !existing_is_bare)
                || (is_bare_preferred == existing_is_bare && conv.id < existing_id)
            {
                conv.id
            } else {
                existing_id
            };
            let min_started = match (existing_started_at, effective_started_at) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            let min_day = min_started
                .map(FrankenStorage::day_id_from_millis)
                .unwrap_or(0);
            if promote_id != existing_id || min_started != existing_started_at {
                let promoted_ext = if promote_id != existing_id {
                    conv.external_id.as_deref()
                } else {
                    existing_ext.as_deref()
                };
                tx.execute_compat(
                    &format!(
                        "UPDATE {STAGE_CONVERSATIONS}
                         SET canonical_conversation_id = ?2,
                             effective_started_at = ?3,
                             day_id = ?4,
                             external_id = ?5
                         WHERE conv_dedup_key = ?1"
                    ),
                    fparams![
                        conv_dedup_key,
                        promote_id,
                        min_started,
                        min_day,
                        promoted_ext
                    ],
                )?;
                if promote_id != existing_id {
                    tx.execute_compat(
                        &format!(
                            "UPDATE {STAGE_MESSAGE_METRICS}
                             SET conversation_id = ?2
                             WHERE conv_dedup_key = ?1"
                        ),
                        fparams![conv_dedup_key, promote_id],
                    )?;
                    tx.execute_compat(
                        &format!(
                            "UPDATE {STAGE_TOKEN_USAGE}
                             SET conversation_id = ?2
                             WHERE conv_dedup_key = ?1"
                        ),
                        fparams![conv_dedup_key, promote_id],
                    )?;
                }
            }
            let dup_inc = if count_this_conv && conv.id != existing_id {
                1
            } else {
                0
            };
            Ok((0, dup_inc, promote_id))
        }
    }
}

enum StageRecordOutcome {
    Inserted(TokenDataSource),
    UpgradedEstimatedToApi,
    DuplicateSkipped,
    SameMessageIdNoop,
}

fn upsert_staged_record_in_tx(
    tx: &Transaction<'_>,
    rec: &CompactStagedRecord,
) -> Result<StageRecordOutcome> {
    let existing: Option<(i64, String)> = tx
        .query_row_map(
            &format!(
                "SELECT message_id, api_data_source
                 FROM {STAGE_MESSAGE_METRICS}
                 WHERE dedup_key = ?1"
            ),
            fparams![rec.dedup_key.as_str()],
            |row: &Row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        )
        .optional()?;

    let m = &rec.metrics;

    match existing {
        None => {
            tx.execute_compat(
                &format!(
                    "INSERT INTO {STAGE_MESSAGE_METRICS} (
                        dedup_key, source_key, conversation_id, conv_dedup_key,
                        message_id, created_at_ms, hour_id, day_id,
                        agent_slug, workspace_id, source_id, role,
                        content_chars, content_tokens_est,
                        model_name, model_family, model_tier, provider,
                        api_input_tokens, api_output_tokens, api_cache_read_tokens,
                        api_cache_creation_tokens, api_thinking_tokens,
                        api_service_tier, api_data_source,
                        tool_call_count, has_tool_calls, has_plan
                     ) VALUES (
                        ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,
                        ?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28
                     )"
                ),
                fparams![
                    rec.dedup_key.as_str(),
                    rec.source_key.as_str(),
                    rec.conversation_id,
                    rec.conv_dedup_key.as_str(),
                    m.message_id,
                    m.created_at_ms,
                    m.hour_id,
                    m.day_id,
                    m.agent_slug.as_str(),
                    m.workspace_id,
                    m.source_id.as_str(),
                    m.role.as_str(),
                    m.content_chars,
                    m.content_tokens_est,
                    m.model_name.as_deref(),
                    m.model_family.as_str(),
                    m.model_tier.as_str(),
                    m.provider.as_str(),
                    m.api_input_tokens,
                    m.api_output_tokens,
                    m.api_cache_read_tokens,
                    m.api_cache_creation_tokens,
                    m.api_thinking_tokens,
                    m.api_service_tier.as_deref(),
                    m.api_data_source.as_str(),
                    m.tool_call_count,
                    i64::from(m.has_tool_calls),
                    i64::from(m.has_plan)
                ],
            )?;

            tx.execute_compat(
                &format!(
                    "INSERT INTO {STAGE_TOKEN_USAGE} (
                        dedup_key, source_key, message_id, conversation_id, conv_dedup_key,
                        agent_id, workspace_id, source_id, timestamp_ms, day_id,
                        model_name, model_family, model_tier, service_tier, provider,
                        input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                        thinking_tokens, total_tokens, estimated_cost_usd,
                        role, content_chars, has_tool_calls, tool_call_count, data_source
                     ) VALUES (
                        ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,
                        ?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27
                     )"
                ),
                fparams![
                    rec.dedup_key.as_str(),
                    rec.source_key.as_str(),
                    m.message_id,
                    rec.conversation_id,
                    rec.conv_dedup_key.as_str(),
                    rec.agent_id,
                    rec.workspace_id,
                    m.source_id.as_str(),
                    m.created_at_ms,
                    m.day_id,
                    m.model_name.as_deref(),
                    m.model_family.as_str(),
                    m.model_tier.as_str(),
                    m.api_service_tier.as_deref(),
                    m.provider.as_str(),
                    m.api_input_tokens,
                    m.api_output_tokens,
                    m.api_cache_read_tokens,
                    m.api_cache_creation_tokens,
                    m.api_thinking_tokens,
                    rec.total_tokens,
                    rec.estimated_cost_usd,
                    m.role.as_str(),
                    m.content_chars,
                    i64::from(m.has_tool_calls),
                    m.tool_call_count,
                    m.api_data_source.as_str()
                ],
            )?;

            Ok(StageRecordOutcome::Inserted(rec.data_source.clone()))
        }
        Some((existing_msg_id, _)) if existing_msg_id == m.message_id => {
            Ok(StageRecordOutcome::SameMessageIdNoop)
        }
        Some((_, existing_source))
            if existing_source == "estimated" && rec.data_source == TokenDataSource::Api =>
        {
            // Deterministically prefer a duplicate carrying exact API usage
            // over an estimate-only duplicate for the same canonical message,
            // replacing in place with zero double counting.
            tx.execute_compat(
                &format!(
                    "UPDATE {STAGE_MESSAGE_METRICS}
                     SET model_name = ?2, model_family = ?3, model_tier = ?4, provider = ?5,
                         api_input_tokens = ?6, api_output_tokens = ?7,
                         api_cache_read_tokens = ?8, api_cache_creation_tokens = ?9,
                         api_thinking_tokens = ?10, api_service_tier = ?11,
                         api_data_source = ?12, tool_call_count = ?13, has_tool_calls = ?14
                     WHERE dedup_key = ?1"
                ),
                fparams![
                    rec.dedup_key.as_str(),
                    m.model_name.as_deref(),
                    m.model_family.as_str(),
                    m.model_tier.as_str(),
                    m.provider.as_str(),
                    m.api_input_tokens,
                    m.api_output_tokens,
                    m.api_cache_read_tokens,
                    m.api_cache_creation_tokens,
                    m.api_thinking_tokens,
                    m.api_service_tier.as_deref(),
                    m.api_data_source.as_str(),
                    m.tool_call_count,
                    i64::from(m.has_tool_calls)
                ],
            )?;
            tx.execute_compat(
                &format!(
                    "UPDATE {STAGE_TOKEN_USAGE}
                     SET model_name = ?2, model_family = ?3, model_tier = ?4,
                         service_tier = ?5, provider = ?6,
                         input_tokens = ?7, output_tokens = ?8,
                         cache_read_tokens = ?9, cache_creation_tokens = ?10,
                         thinking_tokens = ?11, total_tokens = ?12,
                         estimated_cost_usd = ?13, has_tool_calls = ?14,
                         tool_call_count = ?15, data_source = ?16
                     WHERE dedup_key = ?1"
                ),
                fparams![
                    rec.dedup_key.as_str(),
                    m.model_name.as_deref(),
                    m.model_family.as_str(),
                    m.model_tier.as_str(),
                    m.api_service_tier.as_deref(),
                    m.provider.as_str(),
                    m.api_input_tokens,
                    m.api_output_tokens,
                    m.api_cache_read_tokens,
                    m.api_cache_creation_tokens,
                    m.api_thinking_tokens,
                    rec.total_tokens,
                    rec.estimated_cost_usd,
                    i64::from(m.has_tool_calls),
                    m.tool_call_count,
                    m.api_data_source.as_str()
                ],
            )?;
            Ok(StageRecordOutcome::UpgradedEstimatedToApi)
        }
        Some(_) => Ok(StageRecordOutcome::DuplicateSkipped),
    }
}

// ---------------------------------------------------------------------------
// Bounded rollup materialization inside the isolated generation
// ---------------------------------------------------------------------------

fn materialize_isolated_rollups(conn: &Connection, config: &CanonicalReplayConfig) -> Result<()> {
    // Clear only the isolated stage rollup tables.
    {
        let mut tx = conn.transaction()?;
        for table in [
            STAGE_USAGE_HOURLY,
            STAGE_USAGE_DAILY,
            STAGE_USAGE_MODELS_DAILY,
            STAGE_TOKEN_DAILY_STATS,
            STAGE_DAILY_STATS,
            STAGE_CONV_SUMMARIES,
        ] {
            tx.execute(&format!("DELETE FROM {table}"))?;
        }
        tx.commit()?;
    }

    let now_ms = FrankenStorage::now_millis();

    // 1. Track A rollups from deduplicated staged message_metrics in bounded keyset pages.
    let mut first_page = true;
    let mut last_msg_id = i64::MIN;
    loop {
        let rows: Vec<MessageMetricsEntry> = if first_page {
            conn.query_map_collect(
                &format!(
                    "SELECT message_id, created_at_ms, hour_id, day_id,
                            agent_slug, workspace_id, source_id, role,
                            content_chars, content_tokens_est,
                            model_name, model_family, model_tier, provider,
                            api_input_tokens, api_output_tokens, api_cache_read_tokens,
                            api_cache_creation_tokens, api_thinking_tokens,
                            api_service_tier, api_data_source,
                            tool_call_count, has_tool_calls, has_plan
                     FROM {STAGE_MESSAGE_METRICS}
                     ORDER BY message_id
                     LIMIT ?1"
                ),
                fparams![config.message_batch_size as i64],
                decode_stage_message_metrics_row,
            )?
        } else {
            conn.query_map_collect(
                &format!(
                    "SELECT message_id, created_at_ms, hour_id, day_id,
                            agent_slug, workspace_id, source_id, role,
                            content_chars, content_tokens_est,
                            model_name, model_family, model_tier, provider,
                            api_input_tokens, api_output_tokens, api_cache_read_tokens,
                            api_cache_creation_tokens, api_thinking_tokens,
                            api_service_tier, api_data_source,
                            tool_call_count, has_tool_calls, has_plan
                     FROM {STAGE_MESSAGE_METRICS}
                     WHERE message_id > ?1
                     ORDER BY message_id
                     LIMIT ?2"
                ),
                fparams![last_msg_id, config.message_batch_size as i64],
                decode_stage_message_metrics_row,
            )?
        };
        let Some(last) = rows.last() else {
            break;
        };
        let fetched = rows.len();
        last_msg_id = last.message_id;
        first_page = false;

        let mut agg = AnalyticsRollupAggregator::new();
        for entry in &rows {
            agg.record(entry);
        }
        drop(rows);

        let mut tx = conn.transaction()?;
        flush_stage_usage_rollup_in_tx(
            &tx,
            STAGE_USAGE_HOURLY,
            "hour_id",
            agg.hourly_deltas(),
            now_ms,
        )?;
        flush_stage_usage_rollup_in_tx(
            &tx,
            STAGE_USAGE_DAILY,
            "day_id",
            agg.daily_deltas(),
            now_ms,
        )?;
        flush_stage_models_daily_in_tx(&tx, agg.models_daily_deltas(), now_ms)?;
        tx.commit()?;

        if fetched < config.message_batch_size {
            break;
        }
    }

    // 2. Track B (`token_daily_stats`), `daily_stats`, and conversation summaries
    //    from deduplicated staged conversations + token_usage in bounded pages.
    let mut first_conv_page = true;
    let mut last_conv_id = i64::MIN;
    loop {
        let convs: Vec<(String, i64, String, String, i64)> = if first_conv_page {
            conn.query_map_collect(
                &format!(
                    "SELECT conv_dedup_key, canonical_conversation_id, agent_slug, source_id, day_id
                     FROM {STAGE_CONVERSATIONS}
                     ORDER BY canonical_conversation_id
                     LIMIT ?1"
                ),
                fparams![config.conversation_batch_size as i64],
                |row: &Row| {
                    Ok((
                        row.get_typed(0)?,
                        row.get_typed(1)?,
                        row.get_typed(2)?,
                        row.get_typed(3)?,
                        row.get_typed(4)?,
                    ))
                },
            )?
        } else {
            conn.query_map_collect(
                &format!(
                    "SELECT conv_dedup_key, canonical_conversation_id, agent_slug, source_id, day_id
                     FROM {STAGE_CONVERSATIONS}
                     WHERE canonical_conversation_id > ?1
                     ORDER BY canonical_conversation_id
                     LIMIT ?2"
                ),
                fparams![last_conv_id, config.conversation_batch_size as i64],
                |row: &Row| {
                    Ok((
                        row.get_typed(0)?,
                        row.get_typed(1)?,
                        row.get_typed(2)?,
                        row.get_typed(3)?,
                        row.get_typed(4)?,
                    ))
                },
            )?
        };
        let Some(last) = convs.last() else {
            break;
        };
        let fetched = convs.len();
        last_conv_id = last.1;
        first_conv_page = false;

        let mut token_agg = TokenStatsAggregator::new();
        let mut daily_agg = StatsAggregator::new();
        let mut summaries = Vec::with_capacity(fetched);

        for (conv_dedup_key, canonical_conv_id, agent_slug, source_id, conv_day_id) in convs {
            let mut conv_msg_count = 0_i64;
            let mut conv_chars = 0_i64;
            let mut best_model_order: Option<(i64, i64)> = None;
            let mut session_model_family = String::from("unknown");

            let mut sum_input: Option<i64> = None;
            let mut sum_output: Option<i64> = None;
            let mut sum_cache_read: Option<i64> = None;
            let mut sum_cache_creation: Option<i64> = None;
            let mut sum_total: Option<i64> = None;
            let mut sum_cost: Option<f64> = None;
            let mut model_counts: BTreeMap<String, usize> = BTreeMap::new();
            let mut api_call_count = 0_i64;
            let mut tool_call_count = 0_i64;
            let mut user_msg_count = 0_i64;
            let mut assistant_msg_count = 0_i64;

            let mut first_tu_page = true;
            let mut last_tu_msg_id = i64::MIN;
            loop {
                let tu_rows = if first_tu_page {
                    conn.query_map_collect(
                        &format!(
                            "SELECT message_id, timestamp_ms, day_id, role,
                                    model_name, COALESCE(model_family, 'unknown'),
                                    input_tokens, output_tokens, cache_read_tokens,
                                    cache_creation_tokens, thinking_tokens, total_tokens,
                                    estimated_cost_usd, has_tool_calls, tool_call_count,
                                    content_chars, data_source
                             FROM {STAGE_TOKEN_USAGE}
                             WHERE conv_dedup_key = ?1
                             ORDER BY message_id
                             LIMIT ?2"
                        ),
                        fparams![conv_dedup_key.as_str(), config.message_batch_size as i64],
                        decode_stage_token_usage_row,
                    )?
                } else {
                    conn.query_map_collect(
                        &format!(
                            "SELECT message_id, timestamp_ms, day_id, role,
                                    model_name, COALESCE(model_family, 'unknown'),
                                    input_tokens, output_tokens, cache_read_tokens,
                                    cache_creation_tokens, thinking_tokens, total_tokens,
                                    estimated_cost_usd, has_tool_calls, tool_call_count,
                                    content_chars, data_source
                             FROM {STAGE_TOKEN_USAGE}
                             WHERE conv_dedup_key = ?1 AND message_id > ?2
                             ORDER BY message_id
                             LIMIT ?3"
                        ),
                        fparams![
                            conv_dedup_key.as_str(),
                            last_tu_msg_id,
                            config.message_batch_size as i64
                        ],
                        decode_stage_token_usage_row,
                    )?
                };
                let Some(last_tu) = tu_rows.last() else {
                    break;
                };
                let tu_fetched = tu_rows.len();
                last_tu_msg_id = last_tu.message_id;
                first_tu_page = false;

                for row in tu_rows {
                    conv_msg_count += 1;
                    conv_chars = conv_chars.saturating_add(row.content_chars);

                    if row.model_family != "unknown" {
                        let order_key = (row.timestamp_ms, row.message_id);
                        if best_model_order.is_none_or(|prev| order_key >= prev) {
                            best_model_order = Some(order_key);
                            session_model_family = row.model_family.clone();
                        }
                    }

                    if let Some(v) = row.input_tokens {
                        sum_input = Some(sum_input.unwrap_or(0).saturating_add(v));
                    }
                    if let Some(v) = row.output_tokens {
                        sum_output = Some(sum_output.unwrap_or(0).saturating_add(v));
                    }
                    if let Some(v) = row.cache_read_tokens {
                        sum_cache_read = Some(sum_cache_read.unwrap_or(0).saturating_add(v));
                    }
                    if let Some(v) = row.cache_creation_tokens {
                        sum_cache_creation =
                            Some(sum_cache_creation.unwrap_or(0).saturating_add(v));
                    }
                    if let Some(v) = row.total_tokens {
                        sum_total = Some(sum_total.unwrap_or(0).saturating_add(v));
                    }
                    if let Some(v) = row.estimated_cost_usd {
                        sum_cost = Some(sum_cost.unwrap_or(0.0) + v);
                    }
                    if let Some(name) = row.model_name.as_deref().filter(|s| !s.is_empty()) {
                        *model_counts.entry(name.to_owned()).or_insert(0) += 1;
                    }
                    if row.data_source == "api" {
                        api_call_count += 1;
                    }
                    tool_call_count = tool_call_count.saturating_add(row.tool_call_count);
                    match row.role.as_str() {
                        "user" => user_msg_count += 1,
                        "assistant" | "agent" => assistant_msg_count += 1,
                        _ => {}
                    }

                    let extracted = crate::connectors::ExtractedTokenUsage {
                        model_name: row.model_name,
                        provider: None,
                        input_tokens: row.input_tokens,
                        output_tokens: row.output_tokens,
                        cache_read_tokens: row.cache_read_tokens,
                        cache_creation_tokens: row.cache_creation_tokens,
                        thinking_tokens: row.thinking_tokens,
                        service_tier: None,
                        has_tool_calls: row.has_tool_calls,
                        tool_call_count: u32::try_from(row.tool_call_count.max(0)).unwrap_or(0),
                        data_source: match row.data_source.as_str() {
                            "api" => TokenDataSource::Api,
                            "suppressed" => TokenDataSource::Suppressed,
                            _ => TokenDataSource::Estimated,
                        },
                    };
                    token_agg.record(
                        &agent_slug,
                        &source_id,
                        row.day_id,
                        &row.model_family,
                        &row.role,
                        &extracted,
                        row.content_chars,
                        row.estimated_cost_usd.unwrap_or(0.0),
                    );
                }

                if tu_fetched < config.message_batch_size {
                    break;
                }
            }

            token_agg.record_session(&agent_slug, &source_id, conv_day_id, &session_model_family);
            daily_agg.record(
                &agent_slug,
                &source_id,
                conv_day_id,
                conv_msg_count,
                conv_chars,
            );

            let primary_model = model_counts
                .into_iter()
                .max_by(|(name_a, cnt_a), (name_b, cnt_b)| {
                    cnt_a.cmp(cnt_b).then_with(|| name_b.cmp(name_a))
                })
                .map(|(name, _)| name);

            summaries.push(ConvSummaryRow {
                conversation_id: canonical_conv_id,
                total_input_tokens: sum_input,
                total_output_tokens: sum_output,
                total_cache_read_tokens: sum_cache_read,
                total_cache_creation_tokens: sum_cache_creation,
                grand_total_tokens: sum_total,
                estimated_cost_usd: sum_cost,
                primary_model,
                api_call_count,
                tool_call_count,
                user_message_count: user_msg_count,
                assistant_message_count: assistant_msg_count,
            });
        }

        let token_entries = token_agg.expand();
        let daily_entries = daily_agg.expand();
        let mut tx = conn.transaction()?;
        flush_stage_token_daily_stats_in_tx(&tx, &token_entries, now_ms)?;
        flush_stage_daily_stats_in_tx(&tx, &daily_entries, now_ms)?;
        for s in &summaries {
            tx.execute_compat(
                &format!(
                    "INSERT OR REPLACE INTO {STAGE_CONV_SUMMARIES} (
                        conversation_id, total_input_tokens, total_output_tokens,
                        total_cache_read_tokens, total_cache_creation_tokens,
                        grand_total_tokens, estimated_cost_usd, primary_model,
                        api_call_count, tool_call_count, user_message_count, assistant_message_count
                     ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)"
                ),
                fparams![
                    s.conversation_id,
                    s.total_input_tokens,
                    s.total_output_tokens,
                    s.total_cache_read_tokens,
                    s.total_cache_creation_tokens,
                    s.grand_total_tokens,
                    s.estimated_cost_usd,
                    s.primary_model.as_deref(),
                    s.api_call_count,
                    s.tool_call_count,
                    s.user_message_count,
                    s.assistant_message_count
                ],
            )?;
        }
        tx.commit()?;

        if fetched < config.conversation_batch_size {
            break;
        }
    }

    Ok(())
}

struct StageTokenUsageRow {
    message_id: i64,
    timestamp_ms: i64,
    day_id: i64,
    role: String,
    model_name: Option<String>,
    model_family: String,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_creation_tokens: Option<i64>,
    thinking_tokens: Option<i64>,
    total_tokens: Option<i64>,
    estimated_cost_usd: Option<f64>,
    has_tool_calls: bool,
    tool_call_count: i64,
    content_chars: i64,
    data_source: String,
}

struct ConvSummaryRow {
    conversation_id: i64,
    total_input_tokens: Option<i64>,
    total_output_tokens: Option<i64>,
    total_cache_read_tokens: Option<i64>,
    total_cache_creation_tokens: Option<i64>,
    grand_total_tokens: Option<i64>,
    estimated_cost_usd: Option<f64>,
    primary_model: Option<String>,
    api_call_count: i64,
    tool_call_count: i64,
    user_message_count: i64,
    assistant_message_count: i64,
}

fn decode_stage_message_metrics_row(
    row: &Row,
) -> std::result::Result<MessageMetricsEntry, crate::franken_sync::FrankenError> {
    Ok(MessageMetricsEntry {
        message_id: row.get_typed(0)?,
        created_at_ms: row.get_typed(1)?,
        hour_id: row.get_typed(2)?,
        day_id: row.get_typed(3)?,
        agent_slug: row.get_typed(4)?,
        workspace_id: row.get_typed(5)?,
        source_id: row.get_typed(6)?,
        role: row.get_typed(7)?,
        content_chars: row.get_typed(8)?,
        content_tokens_est: row.get_typed(9)?,
        model_name: row.get_typed(10)?,
        model_family: row.get_typed(11)?,
        model_tier: row.get_typed(12)?,
        provider: row.get_typed(13)?,
        api_input_tokens: row.get_typed(14)?,
        api_output_tokens: row.get_typed(15)?,
        api_cache_read_tokens: row.get_typed(16)?,
        api_cache_creation_tokens: row.get_typed(17)?,
        api_thinking_tokens: row.get_typed(18)?,
        api_service_tier: row.get_typed(19)?,
        api_data_source: row.get_typed(20)?,
        tool_call_count: row.get_typed(21)?,
        has_tool_calls: row.get_typed::<i64>(22)? != 0,
        has_plan: row.get_typed::<i64>(23)? != 0,
    })
}

fn decode_stage_token_usage_row(
    row: &Row,
) -> std::result::Result<StageTokenUsageRow, crate::franken_sync::FrankenError> {
    Ok(StageTokenUsageRow {
        message_id: row.get_typed(0)?,
        timestamp_ms: row.get_typed(1)?,
        day_id: row.get_typed(2)?,
        role: row.get_typed(3)?,
        model_name: row.get_typed(4)?,
        model_family: row.get_typed(5)?,
        input_tokens: row.get_typed(6)?,
        output_tokens: row.get_typed(7)?,
        cache_read_tokens: row.get_typed(8)?,
        cache_creation_tokens: row.get_typed(9)?,
        thinking_tokens: row.get_typed(10)?,
        total_tokens: row.get_typed(11)?,
        estimated_cost_usd: row.get_typed(12)?,
        has_tool_calls: row.get_typed::<i64>(13)? != 0,
        tool_call_count: row.get_typed(14)?,
        content_chars: row.get_typed(15)?,
        data_source: row.get_typed(16)?,
    })
}

fn flush_stage_usage_rollup_in_tx(
    tx: &Transaction<'_>,
    table: &'static str,
    bucket_col: &'static str,
    deltas: &HashMap<(i64, String, i64, String), UsageRollupDelta>,
    now_ms: i64,
) -> Result<()> {
    if deltas.is_empty() {
        return Ok(());
    }
    let sql = format!(
        "INSERT INTO {table} (
            {bucket_col}, agent_slug, workspace_id, source_id,
            message_count, user_message_count, assistant_message_count,
            tool_call_count, plan_message_count, plan_content_tokens_est_total,
            plan_api_tokens_total, api_coverage_message_count,
            content_tokens_est_total, content_tokens_est_user, content_tokens_est_assistant,
            api_tokens_total, api_input_tokens_total, api_output_tokens_total,
            api_cache_read_tokens_total, api_cache_creation_tokens_total,
            api_thinking_tokens_total, last_updated
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22)
         ON CONFLICT({bucket_col}, agent_slug, workspace_id, source_id) DO UPDATE SET
            message_count = message_count + excluded.message_count,
            user_message_count = user_message_count + excluded.user_message_count,
            assistant_message_count = assistant_message_count + excluded.assistant_message_count,
            tool_call_count = tool_call_count + excluded.tool_call_count,
            plan_message_count = plan_message_count + excluded.plan_message_count,
            plan_content_tokens_est_total = plan_content_tokens_est_total + excluded.plan_content_tokens_est_total,
            plan_api_tokens_total = plan_api_tokens_total + excluded.plan_api_tokens_total,
            api_coverage_message_count = api_coverage_message_count + excluded.api_coverage_message_count,
            content_tokens_est_total = content_tokens_est_total + excluded.content_tokens_est_total,
            content_tokens_est_user = content_tokens_est_user + excluded.content_tokens_est_user,
            content_tokens_est_assistant = content_tokens_est_assistant + excluded.content_tokens_est_assistant,
            api_tokens_total = api_tokens_total + excluded.api_tokens_total,
            api_input_tokens_total = api_input_tokens_total + excluded.api_input_tokens_total,
            api_output_tokens_total = api_output_tokens_total + excluded.api_output_tokens_total,
            api_cache_read_tokens_total = api_cache_read_tokens_total + excluded.api_cache_read_tokens_total,
            api_cache_creation_tokens_total = api_cache_creation_tokens_total + excluded.api_cache_creation_tokens_total,
            api_thinking_tokens_total = api_thinking_tokens_total + excluded.api_thinking_tokens_total,
            last_updated = excluded.last_updated"
    );
    let mut keys: Vec<_> = deltas.keys().collect();
    keys.sort();
    for key in keys {
        let (bucket_id, agent, workspace_id, source) = key;
        let d = &deltas[key];
        tx.execute_compat(
            &sql,
            fparams![
                *bucket_id,
                agent.as_str(),
                *workspace_id,
                source.as_str(),
                d.message_count,
                d.user_message_count,
                d.assistant_message_count,
                d.tool_call_count,
                d.plan_message_count,
                d.plan_content_tokens_est_total,
                d.plan_api_tokens_total,
                d.api_coverage_message_count,
                d.content_tokens_est_total,
                d.content_tokens_est_user,
                d.content_tokens_est_assistant,
                d.api_tokens_total,
                d.api_input_tokens_total,
                d.api_output_tokens_total,
                d.api_cache_read_tokens_total,
                d.api_cache_creation_tokens_total,
                d.api_thinking_tokens_total,
                now_ms
            ],
        )?;
    }
    Ok(())
}

fn flush_stage_models_daily_in_tx(
    tx: &Transaction<'_>,
    deltas: &HashMap<(i64, String, i64, String, String, String), UsageRollupDelta>,
    now_ms: i64,
) -> Result<()> {
    if deltas.is_empty() {
        return Ok(());
    }
    let sql = format!(
        "INSERT INTO {STAGE_USAGE_MODELS_DAILY} (
            day_id, agent_slug, workspace_id, source_id, model_family, model_tier,
            message_count, user_message_count, assistant_message_count,
            tool_call_count, plan_message_count, api_coverage_message_count,
            content_tokens_est_total, content_tokens_est_user, content_tokens_est_assistant,
            api_tokens_total, api_input_tokens_total, api_output_tokens_total,
            api_cache_read_tokens_total, api_cache_creation_tokens_total,
            api_thinking_tokens_total, last_updated
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22)
         ON CONFLICT(day_id, agent_slug, workspace_id, source_id, model_family, model_tier) DO UPDATE SET
            message_count = message_count + excluded.message_count,
            user_message_count = user_message_count + excluded.user_message_count,
            assistant_message_count = assistant_message_count + excluded.assistant_message_count,
            tool_call_count = tool_call_count + excluded.tool_call_count,
            plan_message_count = plan_message_count + excluded.plan_message_count,
            api_coverage_message_count = api_coverage_message_count + excluded.api_coverage_message_count,
            content_tokens_est_total = content_tokens_est_total + excluded.content_tokens_est_total,
            content_tokens_est_user = content_tokens_est_user + excluded.content_tokens_est_user,
            content_tokens_est_assistant = content_tokens_est_assistant + excluded.content_tokens_est_assistant,
            api_tokens_total = api_tokens_total + excluded.api_tokens_total,
            api_input_tokens_total = api_input_tokens_total + excluded.api_input_tokens_total,
            api_output_tokens_total = api_output_tokens_total + excluded.api_output_tokens_total,
            api_cache_read_tokens_total = api_cache_read_tokens_total + excluded.api_cache_read_tokens_total,
            api_cache_creation_tokens_total = api_cache_creation_tokens_total + excluded.api_cache_creation_tokens_total,
            api_thinking_tokens_total = api_thinking_tokens_total + excluded.api_thinking_tokens_total,
            last_updated = excluded.last_updated"
    );
    let mut keys: Vec<_> = deltas.keys().collect();
    keys.sort();
    for key in keys {
        let (day_id, agent, workspace_id, source, model_family, model_tier) = key;
        let d = &deltas[key];
        tx.execute_compat(
            &sql,
            fparams![
                *day_id,
                agent.as_str(),
                *workspace_id,
                source.as_str(),
                model_family.as_str(),
                model_tier.as_str(),
                d.message_count,
                d.user_message_count,
                d.assistant_message_count,
                d.tool_call_count,
                d.plan_message_count,
                d.api_coverage_message_count,
                d.content_tokens_est_total,
                d.content_tokens_est_user,
                d.content_tokens_est_assistant,
                d.api_tokens_total,
                d.api_input_tokens_total,
                d.api_output_tokens_total,
                d.api_cache_read_tokens_total,
                d.api_cache_creation_tokens_total,
                d.api_thinking_tokens_total,
                now_ms
            ],
        )?;
    }
    Ok(())
}

fn flush_stage_token_daily_stats_in_tx(
    tx: &Transaction<'_>,
    entries: &[(i64, String, String, String, TokenStatsDelta)],
    now_ms: i64,
) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let sql = format!(
        "INSERT INTO {STAGE_TOKEN_DAILY_STATS} (
            day_id, agent_slug, source_id, model_family,
            api_call_count, user_message_count, assistant_message_count, tool_message_count,
            total_input_tokens, total_output_tokens, total_cache_read_tokens,
            total_cache_creation_tokens, total_thinking_tokens, grand_total_tokens,
            total_content_chars, total_tool_calls, estimated_cost_usd, session_count,
            last_updated
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)
         ON CONFLICT(day_id, agent_slug, source_id, model_family) DO UPDATE SET
            api_call_count = api_call_count + excluded.api_call_count,
            user_message_count = user_message_count + excluded.user_message_count,
            assistant_message_count = assistant_message_count + excluded.assistant_message_count,
            tool_message_count = tool_message_count + excluded.tool_message_count,
            total_input_tokens = total_input_tokens + excluded.total_input_tokens,
            total_output_tokens = total_output_tokens + excluded.total_output_tokens,
            total_cache_read_tokens = total_cache_read_tokens + excluded.total_cache_read_tokens,
            total_cache_creation_tokens = total_cache_creation_tokens + excluded.total_cache_creation_tokens,
            total_thinking_tokens = total_thinking_tokens + excluded.total_thinking_tokens,
            grand_total_tokens = grand_total_tokens + excluded.grand_total_tokens,
            total_content_chars = total_content_chars + excluded.total_content_chars,
            total_tool_calls = total_tool_calls + excluded.total_tool_calls,
            estimated_cost_usd = estimated_cost_usd + excluded.estimated_cost_usd,
            session_count = session_count + excluded.session_count,
            last_updated = excluded.last_updated"
    );
    for (day_id, agent, source, model, d) in entries {
        tx.execute_compat(
            &sql,
            fparams![
                *day_id,
                agent.as_str(),
                source.as_str(),
                model.as_str(),
                d.api_call_count,
                d.user_message_count,
                d.assistant_message_count,
                d.tool_message_count,
                d.total_input_tokens,
                d.total_output_tokens,
                d.total_cache_read_tokens,
                d.total_cache_creation_tokens,
                d.total_thinking_tokens,
                d.grand_total_tokens,
                d.total_content_chars,
                d.total_tool_calls,
                d.estimated_cost_usd,
                d.session_count,
                now_ms
            ],
        )?;
    }
    Ok(())
}

fn flush_stage_daily_stats_in_tx(
    tx: &Transaction<'_>,
    entries: &[(i64, String, String, StatsDelta)],
    now_ms: i64,
) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let sql = format!(
        "INSERT INTO {STAGE_DAILY_STATS} (
            day_id, agent_slug, source_id, session_count, message_count, total_chars, last_updated
         ) VALUES (?1,?2,?3,?4,?5,?6,?7)
         ON CONFLICT(day_id, agent_slug, source_id) DO UPDATE SET
            session_count = session_count + excluded.session_count,
            message_count = message_count + excluded.message_count,
            total_chars = total_chars + excluded.total_chars,
            last_updated = excluded.last_updated"
    );
    for (day_id, agent, source, d) in entries {
        tx.execute_compat(
            &sql,
            fparams![
                *day_id,
                agent.as_str(),
                source.as_str(),
                d.session_count_delta,
                d.message_count_delta,
                d.total_chars_delta,
                now_ms
            ],
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Gap, source, and observation accounting
// ---------------------------------------------------------------------------

#[allow(clippy::type_complexity)]
fn build_stage_accounting(
    conn: &Connection,
    stage_meta: &StagedGenerationMeta,
    tombstones: &TombstoneSnapshot,
    config: &CanonicalReplayConfig,
) -> Result<(
    Vec<SourceReplaySummary>,
    Vec<ReplayGap>,
    Vec<String>,
    Vec<String>,
    ObservationBreakdown,
)> {
    let checkpoints = load_checkpoints(conn)?;
    let mut sources = Vec::new();
    let mut gaps = Vec::new();
    let mut withheld_set = BTreeSet::new();
    let mut withdrawn_set = BTreeSet::new();
    let mut obs = ObservationBreakdown::default();

    for cp in checkpoints.values() {
        let label = format!("{}/{}", cp.source_id, cp.agent_slug);
        let disposition = match cp.status.as_str() {
            "completed" => {
                if cp.estimated_only_messages > 0 || cp.suppressed_messages > 0 {
                    SourceReplayDisposition::ReplayedPartialEstimates
                } else {
                    SourceReplayDisposition::Replayed
                }
            }
            "withheld" => SourceReplayDisposition::Withheld,
            "withdrawn" => SourceReplayDisposition::Withdrawn,
            "missing" => SourceReplayDisposition::MissingCanonicalData,
            _ => SourceReplayDisposition::InProgress,
        };

        if disposition == SourceReplayDisposition::Withheld || cp.withheld_conversations > 0 {
            withheld_set.insert(label.clone());
            gaps.push(ReplayGap {
                kind: GapKind::WithheldRequiredSource,
                source: label.clone(),
                details: format!(
                    "canonical source '{label}' was withheld during replay; no usage was invented or carried forward"
                ),
            });
        }
        if disposition == SourceReplayDisposition::Withdrawn || cp.withdrawn_conversations > 0 {
            withdrawn_set.insert(label.clone());
        }
        if disposition == SourceReplayDisposition::MissingCanonicalData {
            gaps.push(ReplayGap {
                kind: GapKind::MissingCanonicalRecords,
                source: label.clone(),
                details: format!(
                    "canonical source '{label}' disappeared without a withdrawal tombstone; missing data preserved as an irrecoverable gap"
                ),
            });
        }
        if cp.empty_conversations > 0 {
            gaps.push(ReplayGap {
                kind: GapKind::EmptyCanonicalConversation,
                source: label.clone(),
                details: format!(
                    "canonical source '{label}' has {} conversation(s) with no canonical messages",
                    cp.empty_conversations
                ),
            });
        }

        obs.total_canonical_messages_scanned += cp.messages_scanned.max(0) as u64;
        obs.deduplicated_messages += cp.messages_staged.max(0) as u64;
        obs.duplicate_messages_skipped += cp.duplicate_messages_skipped.max(0) as u64;
        obs.duplicate_conversations_collapsed += cp.duplicate_conversations_collapsed.max(0) as u64;
        obs.exact_api_messages += cp.exact_api_messages.max(0) as u64;
        obs.estimated_only_messages += cp.estimated_only_messages.max(0) as u64;
        obs.suppressed_messages += cp.suppressed_messages.max(0) as u64;
        obs.withdrawn_conversations_excluded += cp.withdrawn_conversations.max(0) as u64;
        obs.withheld_conversations_excluded += cp.withheld_conversations.max(0) as u64;

        sources.push(SourceReplaySummary {
            source_id: cp.source_id.clone(),
            agent_slug: cp.agent_slug.clone(),
            source_label: label,
            disposition,
            conversations_scanned: cp.conversations_scanned.max(0) as u64,
            conversations_staged: cp.conversations_staged.max(0) as u64,
            duplicate_conversations_collapsed: cp.duplicate_conversations_collapsed.max(0) as u64,
            messages_scanned: cp.messages_scanned.max(0) as u64,
            messages_staged: cp.messages_staged.max(0) as u64,
            duplicate_messages_skipped: cp.duplicate_messages_skipped.max(0) as u64,
            exact_api_messages: cp.exact_api_messages.max(0) as u64,
            estimated_only_messages: cp.estimated_only_messages.max(0) as u64,
            suppressed_messages: cp.suppressed_messages.max(0) as u64,
            withdrawn_conversations: cp.withdrawn_conversations.max(0) as u64,
            withheld_conversations: cp.withheld_conversations.max(0) as u64,
            empty_conversations: cp.empty_conversations.max(0) as u64,
            batches_committed: cp.batches_committed.max(0) as u64,
            reconciled_after_staging: cp.reconciled_after_staging,
        });
    }

    // Aggregate exact API token total and estimated content token total from the
    // isolated stage table so counts are bound directly to staged rows.
    let (exact_tokens, est_tokens): (i64, i64) = conn.query_row_map(
        &format!(
            "SELECT
                COALESCE(SUM(CASE WHEN api_data_source = 'api'
                    THEN COALESCE(api_input_tokens, 0)
                       + COALESCE(api_output_tokens, 0)
                       + COALESCE(api_cache_read_tokens, 0)
                       + COALESCE(api_cache_creation_tokens, 0)
                       + COALESCE(api_thinking_tokens, 0)
                    ELSE 0 END), 0),
                COALESCE(SUM(content_tokens_est), 0)
             FROM {STAGE_MESSAGE_METRICS}"
        ),
        &[],
        |row: &Row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
    )?;
    obs.exact_api_tokens_total = exact_tokens;
    obs.estimated_content_tokens_total = est_tokens;
    obs.missing_exact_usage_messages = obs.estimated_only_messages + obs.suppressed_messages;

    // Check every explicitly required source selector.
    for req in &stage_meta.required_sources {
        let req_withheld = config
            .withheld_sources
            .iter()
            .any(|w| w.trim() == req.trim())
            || sources.iter().any(|s| {
                selector_matches_source(req, &s.source_id, &s.agent_slug, None)
                    && s.disposition == SourceReplayDisposition::Withheld
            });

        let satisfied_by_replayed = sources.iter().any(|s| {
            selector_matches_source(req, &s.source_id, &s.agent_slug, None)
                && matches!(
                    s.disposition,
                    SourceReplayDisposition::Replayed
                        | SourceReplayDisposition::ReplayedPartialEstimates
                )
                && s.messages_staged > 0
        });

        if req_withheld {
            withheld_set.insert(req.clone());
            if !gaps
                .iter()
                .any(|g| g.kind == GapKind::WithheldRequiredSource && g.source == *req)
                && !sources.iter().any(|s| {
                    selector_matches_source(req, &s.source_id, &s.agent_slug, None)
                        && gaps.iter().any(|g| {
                            g.kind == GapKind::WithheldRequiredSource && g.source == s.source_label
                        })
                })
            {
                gaps.push(ReplayGap {
                    kind: GapKind::WithheldRequiredSource,
                    source: req.clone(),
                    details: format!(
                        "required canonical source '{req}' was withheld; replay is incomplete and no usage was invented"
                    ),
                });
            }
        } else if !satisfied_by_replayed {
            let was_withdrawn = sources.iter().any(|s| {
                selector_matches_source(req, &s.source_id, &s.agent_slug, None)
                    && s.disposition == SourceReplayDisposition::Withdrawn
            }) || tombstones
                .forgotten_conv_sources
                .iter()
                .any(|(sid, slug)| selector_matches_source(req, sid, slug, None));
            let detail = if was_withdrawn {
                format!(
                    "required canonical source '{req}' was withdrawn and not restored; replay cannot claim completeness"
                )
            } else {
                format!(
                    "required canonical source '{req}' has no eligible canonical records in the archive"
                )
            };
            gaps.push(ReplayGap {
                kind: GapKind::MissingRequiredSource,
                source: req.clone(),
                details: detail,
            });
        }
    }

    // Check explicitly withheld selectors that were not even present in `conversations`.
    for w in &stage_meta.withheld_sources {
        let already_recorded = sources
            .iter()
            .any(|s| selector_matches_source(w, &s.source_id, &s.agent_slug, None))
            || gaps
                .iter()
                .any(|g| g.kind == GapKind::WithheldRequiredSource && g.source == *w);
        if !already_recorded {
            withheld_set.insert(w.clone());
            gaps.push(ReplayGap {
                kind: GapKind::WithheldRequiredSource,
                source: w.clone(),
                details: format!(
                    "canonical source '{w}' was explicitly withheld; no usage was invented"
                ),
            });
        }
    }

    // Check sources present in the prior active generation that are absent from
    // the new generation without a withdrawal tombstone.
    for (prior_sid, prior_slug) in &stage_meta.prior_active_sources {
        let prior_label = format!("{prior_sid}/{prior_slug}");
        let covered = sources
            .iter()
            .any(|s| s.source_id == *prior_sid && s.agent_slug == *prior_slug);
        if covered {
            continue;
        }
        let is_withdrawn = tombstones
            .forgotten_conv_sources
            .contains(&(prior_sid.clone(), prior_slug.clone()))
            || !tombstones.forgotten_source_paths.is_empty()
                && tombstones.privacy_epoch > stage_meta.initial_privacy_epoch;
        if is_withdrawn {
            withdrawn_set.insert(prior_label);
            continue;
        }
        let is_withheld = is_source_withheld(&config.withheld_sources, prior_sid, prior_slug, None);
        if is_withheld {
            withheld_set.insert(prior_label.clone());
            if !gaps.iter().any(|g| g.source == prior_label) {
                gaps.push(ReplayGap {
                    kind: GapKind::WithheldRequiredSource,
                    source: prior_label.clone(),
                    details: format!(
                        "previously active source '{prior_label}' was withheld during replay; prior usage was not carried forward"
                    ),
                });
            }
        } else if !gaps.iter().any(|g| g.source == prior_label) {
            gaps.push(ReplayGap {
                kind: GapKind::MissingCanonicalRecords,
                source: prior_label.clone(),
                details: format!(
                    "previously active source '{prior_label}' has no canonical records and no withdrawal tombstone; prior usage was not invented"
                ),
            });
        }
    }

    // Check non-default registered remote sources in `sources` with no canonical records.
    if table_exists(conn, "sources")
        && let Ok(registered) = conn.query_map_collect(
            "SELECT id FROM sources WHERE id != 'local' ORDER BY id",
            &[],
            |row: &Row| row.get_typed::<String>(0),
        )
    {
        for sid in registered {
            let present = sources.iter().any(|s| s.source_id == sid)
                || tombstones
                    .forgotten_conv_sources
                    .iter()
                    .any(|(fsid, _)| *fsid == sid);
            if !present && !gaps.iter().any(|g| g.source == sid) {
                gaps.push(ReplayGap {
                    kind: GapKind::MissingCanonicalRecords,
                    source: sid.clone(),
                    details: format!(
                        "registered remote source '{sid}' has no eligible canonical conversations in this archive"
                    ),
                });
            }
        }
    }

    // Include any tombstoned sources from forgotten_conversations not yet listed.
    for (sid, slug) in &tombstones.forgotten_conv_sources {
        let label = format!("{sid}/{slug}");
        if !sources
            .iter()
            .any(|s| s.source_id == *sid && s.agent_slug == *slug && s.messages_staged > 0)
        {
            withdrawn_set.insert(label);
        }
    }

    Ok((
        sources,
        gaps,
        withheld_set.into_iter().collect(),
        withdrawn_set.into_iter().collect(),
        obs,
    ))
}

// ---------------------------------------------------------------------------
// Pre-activation validation of the isolated generation
// ---------------------------------------------------------------------------

fn validate_isolated_generation(
    conn: &Connection,
    tombstones: &TombstoneSnapshot,
    config: &CanonicalReplayConfig,
) -> Result<Vec<ReplayValidationCheck>> {
    let mut checks = Vec::new();

    // 1. 1:1 dedup parity between staged message_metrics and staged token_usage.
    let mm_count: i64 = conn.query_row_map(
        &format!("SELECT COUNT(*) FROM {STAGE_MESSAGE_METRICS}"),
        &[],
        |r: &Row| r.get_typed(0),
    )?;
    let tu_count: i64 = conn.query_row_map(
        &format!("SELECT COUNT(*) FROM {STAGE_TOKEN_USAGE}"),
        &[],
        |r: &Row| r.get_typed(0),
    )?;
    checks.push(ReplayValidationCheck {
        id: "stage.dedup_parity".into(),
        ok: mm_count == tu_count,
        details: format!("staged message_metrics={mm_count}, token_usage={tu_count}"),
    });

    // 2. Track A parity: staged usage_daily == SUM(staged message_metrics) in both directions.
    type TrackAParityRow = (i64, String, i64, String, i64, i64, i64, i64);
    let stage_ud_rows: Vec<TrackAParityRow> = conn.query_map_collect(
        &format!(
            "SELECT day_id, agent_slug, workspace_id, source_id,
                    message_count, content_tokens_est_total,
                    api_tokens_total, api_coverage_message_count
             FROM {STAGE_USAGE_DAILY}
             ORDER BY day_id, agent_slug, workspace_id, source_id"
        ),
        &[],
        |r: &Row| {
            Ok((
                r.get_typed(0)?,
                r.get_typed(1)?,
                r.get_typed(2)?,
                r.get_typed(3)?,
                r.get_typed(4)?,
                r.get_typed(5)?,
                r.get_typed(6)?,
                r.get_typed(7)?,
            ))
        },
    )?;
    let stage_mm_agg: Vec<TrackAParityRow> = conn.query_map_collect(
        &format!(
            "SELECT day_id, agent_slug, workspace_id, source_id,
                    COUNT(*),
                    SUM(content_tokens_est),
                    SUM(CASE WHEN api_data_source = 'api'
                        THEN COALESCE(api_input_tokens, 0)
                           + COALESCE(api_output_tokens, 0)
                           + COALESCE(api_cache_read_tokens, 0)
                           + COALESCE(api_cache_creation_tokens, 0)
                           + COALESCE(api_thinking_tokens, 0)
                        ELSE 0 END),
                    SUM(CASE WHEN api_data_source = 'api' THEN 1 ELSE 0 END)
             FROM {STAGE_MESSAGE_METRICS}
             GROUP BY day_id, agent_slug, workspace_id, source_id
             ORDER BY day_id, agent_slug, workspace_id, source_id"
        ),
        &[],
        |r: &Row| {
            Ok((
                r.get_typed(0)?,
                r.get_typed(1)?,
                r.get_typed(2)?,
                r.get_typed(3)?,
                r.get_typed(4)?,
                r.get_typed::<Option<i64>>(5)?.unwrap_or(0),
                r.get_typed::<Option<i64>>(6)?.unwrap_or(0),
                r.get_typed::<Option<i64>>(7)?.unwrap_or(0),
            ))
        },
    )?;
    let track_a_ok = stage_ud_rows == stage_mm_agg;
    checks.push(ReplayValidationCheck {
        id: "stage.track_a.parity".into(),
        ok: track_a_ok,
        details: format!(
            "staged usage_daily buckets={}, message_metrics grouped buckets={}, match={track_a_ok}",
            stage_ud_rows.len(),
            stage_mm_agg.len()
        ),
    });

    // 3. Track B parity: staged token_daily_stats (leaf rows) == SUM(staged token_usage).
    type TrackBParityRow = (i64, String, String, String, i64, i64, i64);
    type TrackBStageRawRow = (i64, i64, String, Option<String>, i64, i64, i64);
    type TrackBKey = (i64, String, String, String);
    type TrackBTotals = (i64, i64, i64);
    let stage_tds_rows: Vec<TrackBParityRow> = conn.query_map_collect(
        &format!(
            "SELECT day_id, agent_slug, source_id, model_family,
                    api_call_count, grand_total_tokens, total_tool_calls
             FROM {STAGE_TOKEN_DAILY_STATS}
             WHERE agent_slug != 'all' AND source_id != 'all' AND model_family != 'all'
               AND api_call_count > 0
             ORDER BY day_id, agent_slug, source_id, model_family"
        ),
        &[],
        |r: &Row| {
            Ok((
                r.get_typed(0)?,
                r.get_typed(1)?,
                r.get_typed(2)?,
                r.get_typed(3)?,
                r.get_typed(4)?,
                r.get_typed(5)?,
                r.get_typed(6)?,
            ))
        },
    )?;
    let agents_map = load_agents_map(conn)?;
    let stage_tu_raw: Vec<TrackBStageRawRow> = conn.query_map_collect(
        &format!(
            "SELECT day_id,
                    agent_id,
                    source_id,
                    model_family,
                    COUNT(*),
                    SUM(COALESCE(total_tokens, 0)),
                    SUM(tool_call_count)
             FROM {STAGE_TOKEN_USAGE}
             GROUP BY day_id, agent_id, source_id, model_family"
        ),
        &[],
        |r: &Row| {
            Ok((
                r.get_typed(0)?,
                r.get_typed(1)?,
                r.get_typed(2)?,
                r.get_typed(3)?,
                r.get_typed(4)?,
                r.get_typed::<Option<i64>>(5)?.unwrap_or(0),
                r.get_typed::<Option<i64>>(6)?.unwrap_or(0),
            ))
        },
    )?;
    let mut stage_tu_grouped: BTreeMap<TrackBKey, TrackBTotals> = BTreeMap::new();
    for (day_id, agent_id, source_id, model_family, calls, tokens, tools) in stage_tu_raw {
        let agent_slug = agents_map
            .get(&agent_id)
            .cloned()
            .unwrap_or_else(|| "unknown".to_string());
        let model_family = model_family.unwrap_or_else(|| "unknown".to_string());
        let entry = stage_tu_grouped
            .entry((day_id, agent_slug, source_id, model_family))
            .or_insert((0, 0, 0));
        entry.0 += calls;
        entry.1 += tokens;
        entry.2 += tools;
    }
    let stage_tu_agg: Vec<TrackBParityRow> = stage_tu_grouped
        .into_iter()
        .map(
            |((day_id, agent_slug, source_id, model_family), (calls, tokens, tools))| {
                (
                    day_id,
                    agent_slug,
                    source_id,
                    model_family,
                    calls,
                    tokens,
                    tools,
                )
            },
        )
        .collect();
    let stage_tds_zero_call_non_zero: i64 = conn.query_row_map(
        &format!(
            "SELECT COUNT(*) FROM {STAGE_TOKEN_DAILY_STATS}
             WHERE agent_slug != 'all' AND source_id != 'all' AND model_family != 'all'
               AND api_call_count = 0
               AND (grand_total_tokens != 0 OR total_tool_calls != 0)"
        ),
        &[],
        |r: &Row| r.get_typed(0),
    )?;
    let track_b_ok = stage_tds_rows == stage_tu_agg && stage_tds_zero_call_non_zero == 0;
    checks.push(ReplayValidationCheck {
        id: "stage.track_b.parity".into(),
        ok: track_b_ok,
        details: format!(
            "staged token_daily_stats leaf buckets={}, token_usage grouped buckets={}, invalid_zero_call_rows={stage_tds_zero_call_non_zero}, match={track_b_ok}",
            stage_tds_rows.len(),
            stage_tu_agg.len()
        ),
    });

    // 4. Cross-track parity: Track A (api_tokens_total - api_thinking_tokens_total)
    //    matches Track B (grand_total_tokens) for every (day_id, agent_slug, source_id).
    let track_a_cross: Vec<(i64, String, String, i64)> = conn.query_map_collect(
        &format!(
            "SELECT day_id, agent_slug, source_id,
                    SUM(api_tokens_total - api_thinking_tokens_total)
             FROM {STAGE_USAGE_DAILY}
             GROUP BY day_id, agent_slug, source_id
             ORDER BY day_id, agent_slug, source_id"
        ),
        &[],
        |r: &Row| {
            Ok((
                r.get_typed(0)?,
                r.get_typed(1)?,
                r.get_typed(2)?,
                r.get_typed::<Option<i64>>(3)?.unwrap_or(0),
            ))
        },
    )?;
    let track_b_cross: Vec<(i64, String, String, i64)> = conn.query_map_collect(
        &format!(
            "SELECT day_id, agent_slug, source_id,
                    SUM(grand_total_tokens)
             FROM {STAGE_TOKEN_DAILY_STATS}
             WHERE agent_slug != 'all' AND source_id != 'all' AND model_family != 'all'
               AND api_call_count > 0
             GROUP BY day_id, agent_slug, source_id
             ORDER BY day_id, agent_slug, source_id"
        ),
        &[],
        |r: &Row| {
            Ok((
                r.get_typed(0)?,
                r.get_typed(1)?,
                r.get_typed(2)?,
                r.get_typed::<Option<i64>>(3)?.unwrap_or(0),
            ))
        },
    )?;
    let cross_ok = track_a_cross == track_b_cross;
    checks.push(ReplayValidationCheck {
        id: "stage.cross_track.parity".into(),
        ok: cross_ok,
        details: format!(
            "track_a slices={}, track_b slices={}, exact_match={cross_ok}",
            track_a_cross.len(),
            track_b_cross.len()
        ),
    });

    // 5. Non-negative counters and coverage <= message_count.
    let neg_ud: i64 = conn.query_row_map(
        &format!(
            "SELECT COUNT(*) FROM {STAGE_USAGE_DAILY}
             WHERE message_count < 0 OR user_message_count < 0 OR assistant_message_count < 0
                OR tool_call_count < 0 OR plan_message_count < 0
                OR api_coverage_message_count < 0 OR content_tokens_est_total < 0
                OR api_tokens_total < 0 OR api_coverage_message_count > message_count"
        ),
        &[],
        |r: &Row| r.get_typed(0),
    )?;
    let neg_tds: i64 = conn.query_row_map(
        &format!(
            "SELECT COUNT(*) FROM {STAGE_TOKEN_DAILY_STATS}
             WHERE api_call_count < 0 OR total_input_tokens < 0 OR total_output_tokens < 0
                OR grand_total_tokens < 0 OR total_tool_calls < 0 OR session_count < 0"
        ),
        &[],
        |r: &Row| r.get_typed(0),
    )?;
    checks.push(ReplayValidationCheck {
        id: "stage.non_negative_counters".into(),
        ok: neg_ud == 0 && neg_tds == 0,
        details: format!(
            "usage_daily invalid rows={neg_ud}, token_daily_stats invalid rows={neg_tds}"
        ),
    });

    // 6. Exact vs estimate vs suppressed integrity (zero invented API usage).
    let leaked_mm: i64 = conn.query_row_map(
        &format!(
            "SELECT COUNT(*) FROM {STAGE_MESSAGE_METRICS}
             WHERE (api_data_source != 'api' AND (
                       api_input_tokens IS NOT NULL OR api_output_tokens IS NOT NULL
                    OR api_cache_read_tokens IS NOT NULL OR api_cache_creation_tokens IS NOT NULL
                    OR api_thinking_tokens IS NOT NULL
                   ))
                OR (api_data_source = 'suppressed' AND content_tokens_est != 0)"
        ),
        &[],
        |r: &Row| r.get_typed(0),
    )?;
    let leaked_tu: i64 = conn.query_row_map(
        &format!(
            "SELECT COUNT(*) FROM {STAGE_TOKEN_USAGE}
             WHERE data_source != 'api' AND (
                   input_tokens IS NOT NULL OR output_tokens IS NOT NULL
                OR cache_read_tokens IS NOT NULL OR cache_creation_tokens IS NOT NULL
                OR thinking_tokens IS NOT NULL OR total_tokens IS NOT NULL
                OR estimated_cost_usd IS NOT NULL
             )"
        ),
        &[],
        |r: &Row| r.get_typed(0),
    )?;
    checks.push(ReplayValidationCheck {
        id: "stage.exact_vs_estimate_integrity".into(),
        ok: leaked_mm == 0 && leaked_tu == 0,
        details: format!(
            "non-api leaked rows: message_metrics={leaked_mm}, token_usage={leaked_tu}"
        ),
    });

    // 7 & 8. Zero withdrawn, missing-canonical, or withheld content in staged tables.
    // Scan in bounded keyset pages and use direct primary-key probes (avoiding
    // correlated subqueries / EXISTS for FrankenSQLite compatibility and bounded memory).
    let mut withdrawn_or_missing = 0_usize;
    let mut withheld_leaks = 0_usize;
    let conv_page_limit = config.conversation_batch_size.max(64) as i64;
    let mut conv_cursor: Option<i64> = None;
    loop {
        let members: Vec<(i64, String, String, String, Option<String>)> = match conv_cursor {
            None => conn.query_map_collect(
                &format!(
                    "SELECT conversation_id, source_id, agent_slug, source_path, external_id
                     FROM {STAGE_CONV_MEMBERS}
                     ORDER BY conversation_id
                     LIMIT ?1"
                ),
                fparams![conv_page_limit],
                |r: &Row| {
                    Ok((
                        r.get_typed(0)?,
                        r.get_typed(1)?,
                        r.get_typed(2)?,
                        r.get_typed(3)?,
                        r.get_typed(4)?,
                    ))
                },
            )?,
            Some(prev_id) => conn.query_map_collect(
                &format!(
                    "SELECT conversation_id, source_id, agent_slug, source_path, external_id
                     FROM {STAGE_CONV_MEMBERS}
                     WHERE conversation_id > ?1
                     ORDER BY conversation_id
                     LIMIT ?2"
                ),
                fparams![prev_id, conv_page_limit],
                |r: &Row| {
                    Ok((
                        r.get_typed(0)?,
                        r.get_typed(1)?,
                        r.get_typed(2)?,
                        r.get_typed(3)?,
                        r.get_typed(4)?,
                    ))
                },
            )?,
        };
        if members.is_empty() {
            break;
        }
        let fetched = members.len();
        for (conv_id, sid, slug, path, ext) in members {
            conv_cursor = Some(conv_id);
            let exists: Option<i64> = conn
                .query_row_map(
                    "SELECT 1 FROM conversations WHERE id = ?1 LIMIT 1",
                    fparams![conv_id],
                    |r: &Row| r.get_typed(0),
                )
                .optional()?;
            if exists.is_none()
                || tombstones.is_conversation_withdrawn(&sid, &slug, &path, ext.as_deref())
            {
                withdrawn_or_missing += 1;
            }
            if is_source_withheld(&config.withheld_sources, &sid, &slug, Some(&path)) {
                withheld_leaks += 1;
            }
        }
        if (fetched as i64) < conv_page_limit {
            break;
        }
    }

    let mut missing_msgs = 0_i64;
    let msg_page_limit = config.message_batch_size.max(64) as i64;
    let mut msg_cursor: Option<i64> = None;
    loop {
        let msg_ids: Vec<i64> = match msg_cursor {
            None => conn.query_map_collect(
                &format!(
                    "SELECT message_id FROM {STAGE_MESSAGE_METRICS}
                     ORDER BY message_id
                     LIMIT ?1"
                ),
                fparams![msg_page_limit],
                |r: &Row| r.get_typed(0),
            )?,
            Some(prev_id) => conn.query_map_collect(
                &format!(
                    "SELECT message_id FROM {STAGE_MESSAGE_METRICS}
                     WHERE message_id > ?1
                     ORDER BY message_id
                     LIMIT ?2"
                ),
                fparams![prev_id, msg_page_limit],
                |r: &Row| r.get_typed(0),
            )?,
        };
        if msg_ids.is_empty() {
            break;
        }
        let fetched = msg_ids.len();
        for msg_id in msg_ids {
            msg_cursor = Some(msg_id);
            let exists: Option<i64> = conn
                .query_row_map(
                    "SELECT 1 FROM messages WHERE id = ?1 LIMIT 1",
                    fparams![msg_id],
                    |r: &Row| r.get_typed(0),
                )
                .optional()?;
            if exists.is_none() {
                missing_msgs += 1;
            }
        }
        if (fetched as i64) < msg_page_limit {
            break;
        }
    }

    checks.push(ReplayValidationCheck {
        id: "stage.no_withdrawn_content".into(),
        ok: withdrawn_or_missing == 0 && missing_msgs == 0,
        details: format!(
            "withdrawn_or_missing_conversations={withdrawn_or_missing}, missing_messages={missing_msgs}"
        ),
    });
    checks.push(ReplayValidationCheck {
        id: "stage.no_withheld_content".into(),
        ok: withheld_leaks == 0,
        details: format!("staged withheld conversations={withheld_leaks}"),
    });

    Ok(checks)
}

// ---------------------------------------------------------------------------
// Atomic activation transaction
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn activate_isolated_generation(
    conn: &Connection,
    db_path: Option<&Path>,
    discovered: &[DiscoveredSource],
    expected_tombstones: &TombstoneSnapshot,
    config: &CanonicalReplayConfig,
    active_generation: &ActiveReplayGeneration,
    batch_index: usize,
    control: &mut Option<ReplayControlHook<'_>>,
) -> Result<Option<String>> {
    // Re-check privacy fence epoch before opening the activation transaction.
    if let Some(path) = db_path {
        let (epoch_now, _) = crate::search::privacy::current_epoch_and_pending(path)?;
        if epoch_now != expected_tombstones.privacy_epoch {
            return Ok(Some(format!(
                "privacy fence epoch changed before activation ({} -> {}); earlier active generation preserved",
                expected_tombstones.privacy_epoch, epoch_now
            )));
        }
    }

    let has_conv_summaries = table_has_column(conn, "conversations", "total_input_tokens")
        && table_has_column(conn, "conversations", "api_call_count");
    let has_source_id_col = table_has_column(conn, "conversations", "source_id");
    let has_forgotten_sources = table_exists(conn, "forgotten_sources");
    let has_forgotten_convs = table_exists(conn, "forgotten_conversations");
    let need_daily_stats_repair = !table_exists(conn, "daily_stats");
    let need_token_analytics_repair = !table_exists(conn, "token_usage")
        || !table_exists(conn, "token_daily_stats")
        || !table_exists(conn, "model_pricing");
    let need_message_metrics_repair = !table_exists(conn, "message_metrics")
        || !table_exists(conn, "usage_hourly")
        || !table_exists(conn, "usage_daily")
        || !table_exists(conn, "usage_models_daily");

    let mut tx = conn.transaction()?;

    // In-transaction fence: ensure no staged conversation or message disappeared
    // or gained a withdrawal tombstone between validation and activation.
    // Bounded keyset scan with direct primary-key / indexed probes (no correlated
    // EXISTS subqueries, keeping FrankenSQLite compatibility and bounded memory).
    let mut missing_conv_in_tx = 0_i64;
    let mut newly_forgotten_paths = 0_i64;
    let mut newly_forgotten_convs = 0_i64;
    let conv_page_limit = config.conversation_batch_size.max(64) as i64;
    let mut conv_cursor: Option<i64> = None;
    loop {
        let members: Vec<(i64, String, String, String, Option<String>)> = match conv_cursor {
            None => tx.query_map_collect(
                &format!(
                    "SELECT conversation_id, source_id, agent_slug, source_path, external_id
                     FROM {STAGE_CONV_MEMBERS}
                     ORDER BY conversation_id
                     LIMIT ?1"
                ),
                fparams![conv_page_limit],
                |r: &Row| {
                    Ok((
                        r.get_typed(0)?,
                        r.get_typed(1)?,
                        r.get_typed(2)?,
                        r.get_typed(3)?,
                        r.get_typed(4)?,
                    ))
                },
            )?,
            Some(prev_id) => tx.query_map_collect(
                &format!(
                    "SELECT conversation_id, source_id, agent_slug, source_path, external_id
                     FROM {STAGE_CONV_MEMBERS}
                     WHERE conversation_id > ?1
                     ORDER BY conversation_id
                     LIMIT ?2"
                ),
                fparams![prev_id, conv_page_limit],
                |r: &Row| {
                    Ok((
                        r.get_typed(0)?,
                        r.get_typed(1)?,
                        r.get_typed(2)?,
                        r.get_typed(3)?,
                        r.get_typed(4)?,
                    ))
                },
            )?,
        };
        if members.is_empty() {
            break;
        }
        let fetched = members.len();
        for (conv_id, sid, slug, path, ext) in members {
            conv_cursor = Some(conv_id);
            let exists: Option<i64> = tx
                .query_row_map(
                    "SELECT 1 FROM conversations WHERE id = ?1 LIMIT 1",
                    fparams![conv_id],
                    |r: &Row| r.get_typed(0),
                )
                .optional()?;
            if exists.is_none() {
                missing_conv_in_tx += 1;
            }
            if has_forgotten_sources {
                let forgotten_path: Option<i64> = tx
                    .query_row_map(
                        "SELECT 1 FROM forgotten_sources WHERE source_path = ?1 LIMIT 1",
                        fparams![path.as_str()],
                        |r: &Row| r.get_typed(0),
                    )
                    .optional()?;
                if forgotten_path.is_some() {
                    newly_forgotten_paths += 1;
                }
            }
            if has_forgotten_convs
                && let Some(ext_trimmed) = ext.as_deref().map(str::trim).filter(|s| !s.is_empty())
            {
                let forgotten_conv: Option<i64> = tx
                    .query_row_map(
                        "SELECT 1 FROM forgotten_conversations
                         WHERE source_id = ?1
                           AND agent_slug = ?2
                           AND source_path = ?3
                           AND external_id = ?4
                         LIMIT 1",
                        fparams![sid.as_str(), slug.as_str(), path.as_str(), ext_trimmed],
                        |r: &Row| r.get_typed(0),
                    )
                    .optional()?;
                if forgotten_conv.is_some() {
                    newly_forgotten_convs += 1;
                }
            }
        }
        if (fetched as i64) < conv_page_limit {
            break;
        }
    }
    if missing_conv_in_tx > 0 {
        tx.rollback()?;
        return Ok(Some(format!(
            "{missing_conv_in_tx} staged conversation(s) were removed before activation; earlier active generation preserved"
        )));
    }
    if newly_forgotten_paths > 0 {
        tx.rollback()?;
        return Ok(Some(format!(
            "{newly_forgotten_paths} staged conversation(s) matched forgotten_sources at activation; earlier active generation preserved"
        )));
    }
    if newly_forgotten_convs > 0 {
        tx.rollback()?;
        return Ok(Some(format!(
            "{newly_forgotten_convs} staged conversation(s) matched forgotten_conversations at activation; earlier active generation preserved"
        )));
    }

    let mut missing_msg_in_tx = 0_i64;
    let msg_page_limit = config.message_batch_size.max(64) as i64;
    let mut msg_cursor: Option<i64> = None;
    loop {
        let msg_ids: Vec<i64> = match msg_cursor {
            None => tx.query_map_collect(
                &format!(
                    "SELECT message_id FROM {STAGE_MESSAGE_METRICS}
                     ORDER BY message_id
                     LIMIT ?1"
                ),
                fparams![msg_page_limit],
                |r: &Row| r.get_typed(0),
            )?,
            Some(prev_id) => tx.query_map_collect(
                &format!(
                    "SELECT message_id FROM {STAGE_MESSAGE_METRICS}
                     WHERE message_id > ?1
                     ORDER BY message_id
                     LIMIT ?2"
                ),
                fparams![prev_id, msg_page_limit],
                |r: &Row| r.get_typed(0),
            )?,
        };
        if msg_ids.is_empty() {
            break;
        }
        let fetched = msg_ids.len();
        for msg_id in msg_ids {
            msg_cursor = Some(msg_id);
            let exists: Option<i64> = tx
                .query_row_map(
                    "SELECT 1 FROM messages WHERE id = ?1 LIMIT 1",
                    fparams![msg_id],
                    |r: &Row| r.get_typed(0),
                )
                .optional()?;
            if exists.is_none() {
                missing_msg_in_tx += 1;
            }
        }
        if (fetched as i64) < msg_page_limit {
            break;
        }
    }
    if missing_msg_in_tx > 0 {
        tx.rollback()?;
        return Ok(Some(format!(
            "{missing_msg_in_tx} staged message(s) were removed before activation; earlier active generation preserved"
        )));
    }

    // Re-check exact staged source count matches discovered non-withheld sources.
    let expected_conv_total: i64 = {
        let mut total = 0_i64;
        for src in discovered {
            if is_source_withheld(
                &config.withheld_sources,
                &src.source_id,
                &src.agent_slug,
                None,
            ) {
                continue;
            }
            total += count_source_conversations_in_tx(&tx, src, has_source_id_col)?;
        }
        total
    };
    let cp_scanned_total: i64 = tx
        .query_row_map(
            &format!(
                "SELECT SUM(conversations_scanned)
                 FROM {STAGE_CHECKPOINTS}
                 WHERE status NOT IN ('withheld', 'missing')"
            ),
            &[],
            |r: &Row| r.get_typed::<Option<i64>>(0),
        )?
        .unwrap_or(0);
    if expected_conv_total != cp_scanned_total {
        tx.rollback()?;
        return Ok(Some(format!(
            "canonical conversation count changed before activation (staged={cp_scanned_total}, live={expected_conv_total}); earlier active generation preserved"
        )));
    }

    // Ensure missing target derived tables exist inside the atomic activation tx
    // (recovering cleanly from dropped/missing Track A or Track B tables without
    // running unnecessary DDL when the derived tables already exist).
    if need_daily_stats_repair {
        tx.execute_batch(CURRENT_SCHEMA_REPAIR_DAILY_STATS_SQL)?;
    }
    if need_token_analytics_repair {
        tx.execute_batch(CURRENT_SCHEMA_REPAIR_TOKEN_ANALYTICS_SQL)?;
    }
    if need_message_metrics_repair {
        tx.execute_batch(CURRENT_SCHEMA_REPAIR_MESSAGE_METRICS_SQL)?;
    }

    // Atomic swap of all derived analytics tables from the validated isolated generation.
    tx.execute("DELETE FROM message_metrics")?;
    tx.execute(&format!(
        "INSERT INTO message_metrics (
            message_id, created_at_ms, hour_id, day_id,
            agent_slug, workspace_id, source_id, role,
            content_chars, content_tokens_est,
            model_name, model_family, model_tier, provider,
            api_input_tokens, api_output_tokens, api_cache_read_tokens,
            api_cache_creation_tokens, api_thinking_tokens,
            api_service_tier, api_data_source,
            tool_call_count, has_tool_calls, has_plan
         )
         SELECT
            message_id, created_at_ms, hour_id, day_id,
            agent_slug, workspace_id, source_id, role,
            content_chars, content_tokens_est,
            model_name, model_family, model_tier, provider,
            api_input_tokens, api_output_tokens, api_cache_read_tokens,
            api_cache_creation_tokens, api_thinking_tokens,
            api_service_tier, api_data_source,
            tool_call_count, has_tool_calls, has_plan
         FROM {STAGE_MESSAGE_METRICS}"
    ))?;

    tx.execute("DELETE FROM usage_hourly")?;
    tx.execute(&format!(
        "INSERT INTO usage_hourly (
            hour_id, agent_slug, workspace_id, source_id,
            message_count, user_message_count, assistant_message_count,
            tool_call_count, plan_message_count, api_coverage_message_count,
            content_tokens_est_total, content_tokens_est_user, content_tokens_est_assistant,
            api_tokens_total, api_input_tokens_total, api_output_tokens_total,
            api_cache_read_tokens_total, api_cache_creation_tokens_total,
            api_thinking_tokens_total, last_updated,
            plan_content_tokens_est_total, plan_api_tokens_total
         )
         SELECT
            hour_id, agent_slug, workspace_id, source_id,
            message_count, user_message_count, assistant_message_count,
            tool_call_count, plan_message_count, api_coverage_message_count,
            content_tokens_est_total, content_tokens_est_user, content_tokens_est_assistant,
            api_tokens_total, api_input_tokens_total, api_output_tokens_total,
            api_cache_read_tokens_total, api_cache_creation_tokens_total,
            api_thinking_tokens_total, last_updated,
            plan_content_tokens_est_total, plan_api_tokens_total
         FROM {STAGE_USAGE_HOURLY}"
    ))?;

    tx.execute("DELETE FROM usage_daily")?;
    tx.execute(&format!(
        "INSERT INTO usage_daily (
            day_id, agent_slug, workspace_id, source_id,
            message_count, user_message_count, assistant_message_count,
            tool_call_count, plan_message_count, api_coverage_message_count,
            content_tokens_est_total, content_tokens_est_user, content_tokens_est_assistant,
            api_tokens_total, api_input_tokens_total, api_output_tokens_total,
            api_cache_read_tokens_total, api_cache_creation_tokens_total,
            api_thinking_tokens_total, last_updated,
            plan_content_tokens_est_total, plan_api_tokens_total
         )
         SELECT
            day_id, agent_slug, workspace_id, source_id,
            message_count, user_message_count, assistant_message_count,
            tool_call_count, plan_message_count, api_coverage_message_count,
            content_tokens_est_total, content_tokens_est_user, content_tokens_est_assistant,
            api_tokens_total, api_input_tokens_total, api_output_tokens_total,
            api_cache_read_tokens_total, api_cache_creation_tokens_total,
            api_thinking_tokens_total, last_updated,
            plan_content_tokens_est_total, plan_api_tokens_total
         FROM {STAGE_USAGE_DAILY}"
    ))?;

    tx.execute("DELETE FROM usage_models_daily")?;
    tx.execute(&format!(
        "INSERT INTO usage_models_daily (
            day_id, agent_slug, workspace_id, source_id, model_family, model_tier,
            message_count, user_message_count, assistant_message_count,
            tool_call_count, plan_message_count, api_coverage_message_count,
            content_tokens_est_total, content_tokens_est_user, content_tokens_est_assistant,
            api_tokens_total, api_input_tokens_total, api_output_tokens_total,
            api_cache_read_tokens_total, api_cache_creation_tokens_total,
            api_thinking_tokens_total, last_updated
         )
         SELECT
            day_id, agent_slug, workspace_id, source_id, model_family, model_tier,
            message_count, user_message_count, assistant_message_count,
            tool_call_count, plan_message_count, api_coverage_message_count,
            content_tokens_est_total, content_tokens_est_user, content_tokens_est_assistant,
            api_tokens_total, api_input_tokens_total, api_output_tokens_total,
            api_cache_read_tokens_total, api_cache_creation_tokens_total,
            api_thinking_tokens_total, last_updated
         FROM {STAGE_USAGE_MODELS_DAILY}"
    ))?;

    tx.execute("DELETE FROM token_usage")?;
    tx.execute(&format!(
        "INSERT INTO token_usage (
            message_id, conversation_id, agent_id, workspace_id, source_id,
            timestamp_ms, day_id,
            model_name, model_family, model_tier, service_tier, provider,
            input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
            thinking_tokens, total_tokens, estimated_cost_usd,
            role, content_chars, has_tool_calls, tool_call_count, data_source
         )
         SELECT
            message_id, conversation_id, agent_id, workspace_id, source_id,
            timestamp_ms, day_id,
            model_name, model_family, model_tier, service_tier, provider,
            input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
            thinking_tokens, total_tokens, estimated_cost_usd,
            role, content_chars, has_tool_calls, tool_call_count, data_source
         FROM {STAGE_TOKEN_USAGE}
         ORDER BY message_id"
    ))?;

    tx.execute("DELETE FROM token_daily_stats")?;
    tx.execute(&format!(
        "INSERT INTO token_daily_stats (
            day_id, agent_slug, source_id, model_family,
            api_call_count, user_message_count, assistant_message_count, tool_message_count,
            total_input_tokens, total_output_tokens, total_cache_read_tokens,
            total_cache_creation_tokens, total_thinking_tokens, grand_total_tokens,
            total_content_chars, total_tool_calls, estimated_cost_usd, session_count,
            last_updated
         )
         SELECT
            day_id, agent_slug, source_id, model_family,
            api_call_count, user_message_count, assistant_message_count, tool_message_count,
            total_input_tokens, total_output_tokens, total_cache_read_tokens,
            total_cache_creation_tokens, total_thinking_tokens, grand_total_tokens,
            total_content_chars, total_tool_calls, estimated_cost_usd, session_count,
            last_updated
         FROM {STAGE_TOKEN_DAILY_STATS}"
    ))?;

    tx.execute("DELETE FROM daily_stats")?;
    tx.execute(&format!(
        "INSERT INTO daily_stats (
            day_id, agent_slug, source_id, session_count, message_count, total_chars, last_updated
         )
         SELECT
            day_id, agent_slug, source_id, session_count, message_count, total_chars, last_updated
         FROM {STAGE_DAILY_STATS}"
    ))?;

    if has_conv_summaries {
        tx.execute(
            "UPDATE conversations SET
                total_input_tokens = NULL,
                total_output_tokens = NULL,
                total_cache_read_tokens = NULL,
                total_cache_creation_tokens = NULL,
                grand_total_tokens = NULL,
                estimated_cost_usd = NULL,
                primary_model = NULL,
                api_call_count = 0,
                tool_call_count = 0,
                user_message_count = 0,
                assistant_message_count = 0",
        )?;
        let summary_rows: Vec<ConvSummaryRow> = tx.query_map_collect(
            &format!(
                "SELECT conversation_id, total_input_tokens, total_output_tokens,
                        total_cache_read_tokens, total_cache_creation_tokens,
                        grand_total_tokens, estimated_cost_usd, primary_model,
                        api_call_count, tool_call_count, user_message_count, assistant_message_count
                 FROM {STAGE_CONV_SUMMARIES}"
            ),
            &[],
            |r: &Row| {
                Ok(ConvSummaryRow {
                    conversation_id: r.get_typed(0)?,
                    total_input_tokens: r.get_typed(1)?,
                    total_output_tokens: r.get_typed(2)?,
                    total_cache_read_tokens: r.get_typed(3)?,
                    total_cache_creation_tokens: r.get_typed(4)?,
                    grand_total_tokens: r.get_typed(5)?,
                    estimated_cost_usd: r.get_typed(6)?,
                    primary_model: r.get_typed(7)?,
                    api_call_count: r.get_typed(8)?,
                    tool_call_count: r.get_typed(9)?,
                    user_message_count: r.get_typed(10)?,
                    assistant_message_count: r.get_typed(11)?,
                })
            },
        )?;
        for s in summary_rows {
            tx.execute_compat(
                "UPDATE conversations SET
                    total_input_tokens = ?2,
                    total_output_tokens = ?3,
                    total_cache_read_tokens = ?4,
                    total_cache_creation_tokens = ?5,
                    grand_total_tokens = ?6,
                    estimated_cost_usd = ?7,
                    primary_model = ?8,
                    api_call_count = ?9,
                    tool_call_count = ?10,
                    user_message_count = ?11,
                    assistant_message_count = ?12
                 WHERE id = ?1",
                fparams![
                    s.conversation_id,
                    s.total_input_tokens,
                    s.total_output_tokens,
                    s.total_cache_read_tokens,
                    s.total_cache_creation_tokens,
                    s.grand_total_tokens,
                    s.estimated_cost_usd,
                    s.primary_model.as_deref(),
                    s.api_call_count,
                    s.tool_call_count,
                    s.user_message_count,
                    s.assistant_message_count
                ],
            )?;
        }
    }

    // Persist active generation metadata and retire staging tables + stage cursor
    // inside the same atomic transaction.
    let active_json = serde_json::to_string(active_generation)
        .context("serializing active canonical replay generation metadata")?;
    tx.execute_compat(
        "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
        fparams![
            ANALYTICS_REPLAY_ACTIVE_GENERATION_META_KEY,
            active_json.as_str()
        ],
    )?;
    tx.execute_compat(
        "DELETE FROM meta WHERE key IN (?1, 'token_daily_stats_rebuild_cursor')",
        fparams![ANALYTICS_REPLAY_STAGE_META_KEY],
    )?;
    tx.execute("DROP TABLE IF EXISTS token_daily_stats_rebuild_stage")?;
    for table in ALL_STAGE_TABLES {
        tx.execute(&format!("DROP TABLE IF EXISTS {table}"))?;
    }

    // Hook fires right before commit: returning an error rolls back the entire
    // activation transaction, leaving both the earlier active generation AND
    // the completed staging generation intact for clean retry.
    if let Err(err) = fire_control(
        control,
        &ReplayControlEvent {
            phase: ReplayPhase::BeforeActivationCommit,
            generation_id: &active_generation.generation_id,
            source_key: None,
            batch_index,
            records_staged: active_generation.observations.deduplicated_messages as usize,
        },
    ) {
        tx.rollback()?;
        return Err(err);
    }

    tx.commit()?;
    Ok(None)
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_minimal_canonical_db() -> Connection {
        let conn = Connection::open(":memory:").unwrap();
        conn.execute_batch(
            "CREATE TABLE sources (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                host_label TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
             );
             INSERT INTO sources VALUES ('local', 'local', NULL, 0, 0);
             CREATE TABLE agents (
                id INTEGER PRIMARY KEY,
                slug TEXT NOT NULL UNIQUE
             );
             CREATE TABLE conversations (
                id INTEGER PRIMARY KEY,
                agent_id INTEGER NOT NULL,
                workspace_id INTEGER,
                source_id TEXT NOT NULL DEFAULT 'local',
                external_id TEXT,
                source_path TEXT NOT NULL,
                started_at INTEGER,
                ended_at INTEGER
             );
             CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                conversation_id INTEGER NOT NULL,
                idx INTEGER NOT NULL,
                role TEXT NOT NULL,
                author TEXT,
                created_at INTEGER,
                content TEXT NOT NULL,
                extra_json TEXT
             );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn selector_matching_supports_source_agent_composite_and_path() {
        assert!(selector_matches_source(
            "local",
            "local",
            "claude_code",
            None
        ));
        assert!(selector_matches_source(
            "claude_code",
            "local",
            "claude_code",
            None
        ));
        assert!(selector_matches_source(
            "local/claude_code",
            "local",
            "claude_code",
            None
        ));
        assert!(selector_matches_source(
            "local:claude_code",
            "local",
            "claude_code",
            None
        ));
        assert!(selector_matches_source(
            "local/*",
            "local",
            "claude_code",
            None
        ));
        assert!(selector_matches_source(
            "/sessions/a.jsonl",
            "local",
            "claude_code",
            Some("/sessions/a.jsonl")
        ));
        assert!(!selector_matches_source(
            "codex",
            "local",
            "claude_code",
            None
        ));
        assert!(!selector_matches_source(
            "remote/claude_code",
            "local",
            "claude_code",
            None
        ));
    }

    #[test]
    fn dedup_keys_are_stable_and_distinguish_unmarked_positions() {
        let conv_a = compute_conv_dedup_key("local", "claude_code", "/a.jsonl", Some("s1"));
        let conv_b = compute_conv_dedup_key("local", "claude_code", "/b.jsonl", Some("s1"));
        assert_eq!(conv_a, conv_b, "same external_id maps to same conv key");

        let k1 = compute_message_dedup_key(&conv_a, Some(1000), 0, "agent", None, "hello");
        let k2 = compute_message_dedup_key(&conv_a, Some(1000), 99, "agent", None, "hello");
        assert_eq!(
            k1, k2,
            "timestamped duplicate at different idx must collide"
        );

        let u1 = compute_message_dedup_key(&conv_a, None, 0, "user", None, "ok");
        let u2 = compute_message_dedup_key(&conv_a, None, 1, "user", None, "ok");
        assert_ne!(
            u1, u2,
            "untimestamped messages at different idx stay distinct"
        );
    }

    #[test]
    fn tokenless_api_flag_downgrades_to_estimated_without_inventing_usage() {
        let conn = setup_minimal_canonical_db();
        conn.execute_batch(
            "INSERT INTO agents VALUES (1, 'codex');
             INSERT INTO conversations VALUES (1, 1, 0, 'local', 'ext-1', '/s.jsonl', 1749950000000, 1749950001000);
             INSERT INTO messages VALUES (
                1, 1, 0, 'agent', NULL, 1749950000000, 'abcd1234',
                '{\"cass\":{\"token_usage\":{\"data_source\":\"api\"}}}'
             );",
        )
        .unwrap();

        let report = run_canonical_replay(&conn, None, &CanonicalReplayConfig::default()).unwrap();
        assert_eq!(report.status, ReplayRunStatus::Activated);
        assert_eq!(report.completeness, ReplayCompleteness::Complete);
        assert!(!report.exact_usage_complete);
        assert_eq!(report.observations.exact_api_messages, 0);
        assert_eq!(report.observations.estimated_only_messages, 1);
        assert_eq!(report.observations.exact_api_tokens_total, 0);

        let (mm_source, mm_in): (String, Option<i64>) = conn
            .query_row_map(
                "SELECT api_data_source, api_input_tokens FROM message_metrics WHERE message_id = 1",
                &[],
                |r: &Row| Ok((r.get_typed(0)?, r.get_typed(1)?)),
            )
            .unwrap();
        assert_eq!(mm_source, "estimated");
        assert_eq!(mm_in, None);
    }

    #[test]
    fn missing_required_source_marks_generation_incomplete_and_never_invents_rows() {
        let conn = setup_minimal_canonical_db();
        conn.execute_batch(
            "INSERT INTO agents VALUES (1, 'claude_code');
             INSERT INTO conversations VALUES (1, 1, 0, 'local', 'ext-1', '/a.jsonl', 1749950000000, 1749950001000);
             INSERT INTO messages VALUES (
                1, 1, 0, 'agent', NULL, 1749950000000, 'hello world',
                '{\"message\":{\"model\":\"claude-opus-4-20250514\",\"usage\":{\"input_tokens\":100,\"output_tokens\":50}}}'
             );",
        )
        .unwrap();

        let cfg = CanonicalReplayConfig {
            required_sources: vec!["local/claude_code".into(), "remote-missing".into()],
            ..Default::default()
        };
        let report = run_canonical_replay(&conn, None, &cfg).unwrap();
        assert_eq!(report.status, ReplayRunStatus::Activated);
        assert_eq!(report.completeness, ReplayCompleteness::IncompleteWithGaps);
        assert!(
            report
                .gaps
                .iter()
                .any(|g| g.kind == GapKind::MissingRequiredSource && g.source == "remote-missing")
        );
        assert_eq!(report.observations.exact_api_tokens_total, 150);
    }

    #[test]
    fn missing_canonical_tables_fail_before_creating_staging_tables() {
        let conn = Connection::open(":memory:").unwrap();
        let err = run_canonical_replay(&conn, None, &CanonicalReplayConfig::default()).unwrap_err();
        assert!(err.to_string().contains("canonical archive table"));
        assert!(!table_exists(&conn, STAGE_CHECKPOINTS));
    }

    #[test]
    fn prior_derived_source_missing_without_tombstone_surfaces_irrecoverable_gap() {
        let conn = setup_minimal_canonical_db();
        conn.execute_batch(CURRENT_SCHEMA_REPAIR_MESSAGE_METRICS_SQL)
            .unwrap();
        conn.execute_batch(
            "INSERT INTO agents VALUES (1, 'claude_code');
             INSERT INTO conversations VALUES (1, 1, 0, 'local', 'ext-1', '/a.jsonl', 1749950000000, 1749950001000);
             INSERT INTO messages VALUES (
                1, 1, 0, 'agent', NULL, 1749950000000, 'hello world',
                '{\"message\":{\"model\":\"claude-opus-4-20250514\",\"usage\":{\"input_tokens\":100,\"output_tokens\":50}}}'
             );
             INSERT INTO usage_daily (day_id, agent_slug, workspace_id, source_id, message_count, api_tokens_total)
             VALUES (19999, 'missing_agent', 0, 'local', 12, 5000);",
        )
        .unwrap();

        let report = run_canonical_replay(&conn, None, &CanonicalReplayConfig::default()).unwrap();
        assert_eq!(report.status, ReplayRunStatus::Activated);
        assert_eq!(report.completeness, ReplayCompleteness::IncompleteWithGaps);
        assert!(report.gaps.iter().any(|g| {
            g.kind == GapKind::MissingCanonicalRecords && g.source == "local/missing_agent"
        }));
        assert_eq!(report.observations.exact_api_tokens_total, 150);
    }
}

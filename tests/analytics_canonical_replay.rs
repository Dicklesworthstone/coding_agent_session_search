//! End-to-end acceptance tests for GH #606:
//! "[FrankenOS audit] Offer bounded canonical analytics replay where rollup repair is insufficient"
//!
//! Covers all three acceptance criteria via both the library API
//! (`coding_agent_search::analytics::replay`) and the real `cass` CLI binary:
//!
//! 1. Disposable two-provider fixture with damaged derived data (including
//!    dropped `token_usage` ledger that rollup-only `--fix` cannot recover),
//!    duplicate records (both duplicate conversation twins and duplicate
//!    messages), and delayed records (both pre-existing out-of-order timestamps
//!    and mid-rebuild delayed arrivals). Compares every derived total and
//!    identity against a clean independent replay.
//! 2. Withholding a required canonical source while withdrawing another source
//!    during rebuild (`forget_conversations` + tombstone reconciliation).
//!    Verifies zero invented usage, zero restored withdrawn content, exact vs
//!    estimate vs suppressed separation, and explicit incomplete/gap reporting
//!    across `analytics replay`, `analytics validate`, and `analytics status`
//!    (plus `--fail-on-gaps` refusal).
//! 3. Interrupting checkpointing (`BeforeCheckpointCommit` and bounded
//!    `AfterCheckpointCommit` pause), failing pre-activation validation, and
//!    interrupting activation (`BeforeActivationCommit`), then resuming and
//!    validating. Verifies bounded resources, zero double counting, and
//!    uninterrupted access to the earlier active generation on every failure.

mod util;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use assert_cmd::Command;
use coding_agent_search::analytics::query::{
    query_breakdown, query_status, query_tokens_timeseries, table_exists,
};
use coding_agent_search::analytics::replay::{
    CanonicalReplayConfig, GapKind, ReplayCompleteness, ReplayControlEvent, ReplayPhase,
    ReplayRunStatus, read_active_replay_generation, run_canonical_replay,
    run_canonical_replay_with_control,
};
use coding_agent_search::analytics::types::{AnalyticsFilter, Dim, GroupBy, Metric};
use coding_agent_search::analytics::validate::{ValidateConfig, run_validation};
use coding_agent_search::franken_sync::compat::{ConnectionExt, RowExt};
use coding_agent_search::franken_sync::{Connection as FrankenConnection, Row, params as fparams};
use coding_agent_search::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
use coding_agent_search::storage::sqlite::FrankenStorage;
use serde_json::{Value, json};
use tempfile::TempDir;

use util::cass_bin;

// Fixed deterministic UTC timestamps (2025-06-15 and 2025-06-16).
const DAY1_TS: i64 = 1_749_950_000_000; // 2025-06-15T01:13:20Z
const DAY2_TS: i64 = 1_750_040_000_000; // 2025-06-16T02:13:20Z

fn cass_cmd(home: &Path, data_dir: &Path) -> Command {
    let mut cmd = Command::new(cass_bin());
    cmd.env("HOME", home)
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CASS_DATA_DIR", data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .current_dir(home);
    cmd
}

fn make_agent(slug: &str, name: &str) -> Agent {
    Agent {
        id: None,
        slug: slug.to_owned(),
        name: name.to_owned(),
        version: None,
        kind: AgentKind::Cli,
    }
}

fn make_message(
    idx: i64,
    role: MessageRole,
    created_at: i64,
    content: &str,
    extra_json: Value,
) -> Message {
    Message {
        id: None,
        idx,
        role,
        author: None,
        created_at: Some(created_at),
        content: content.to_owned(),
        extra_json,
        snippets: Vec::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn make_conversation(
    source_id: &str,
    agent_slug: &str,
    workspace: &Path,
    source_path: &Path,
    external_id: &str,
    title: &str,
    started_at: i64,
    messages: Vec<Message>,
) -> Conversation {
    Conversation {
        id: None,
        agent_slug: agent_slug.to_owned(),
        workspace: Some(workspace.to_path_buf()),
        external_id: Some(external_id.to_owned()),
        title: Some(title.to_owned()),
        source_path: source_path.to_path_buf(),
        started_at: Some(started_at),
        ended_at: messages.iter().filter_map(|m| m.created_at).max(),
        approx_tokens: None,
        metadata_json: json!({}),
        messages,
        source_id: source_id.to_owned(),
        origin_host: None,
    }
}

fn claude_exact_extra(
    model: &str,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_creation: i64,
) -> Value {
    json!({
        "message": {
            "model": model,
            "usage": {
                "input_tokens": input,
                "output_tokens": output,
                "cache_read_input_tokens": cache_read,
                "cache_creation_input_tokens": cache_creation
            },
            "content": [
                {"type": "tool_use", "id": "tu_1", "name": "Read", "input": {}}
            ]
        }
    })
}

fn codex_exact_extra(model: &str, input: i64, output: i64) -> Value {
    json!({
        "type": "event_msg",
        "model": model,
        "payload": {
            "type": "token_count",
            "info": {
                "last_token_usage": {
                    "input_tokens": input,
                    "output_tokens": output
                }
            }
        }
    })
}

fn cline_suppressed_extra() -> Value {
    json!({
        "type": "say",
        "say": "api_req_finished",
        "text": "{\"tokensIn\": 9999, \"tokensOut\": 9999}"
    })
}

fn ensure_source_row(conn: &FrankenConnection, source_id: &str, kind: &str) {
    conn.execute_compat(
        "INSERT OR IGNORE INTO sources (id, kind, host_label, created_at, updated_at)
         VALUES (?1, ?2, ?3, 1749950000000, 1749950000000)",
        fparams![source_id, kind, source_id],
    )
    .expect("ensure source row");
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UsageBucketRow {
    bucket_id: i64,
    agent_slug: String,
    workspace_id: i64,
    source_id: String,
    message_count: i64,
    user_message_count: i64,
    assistant_message_count: i64,
    tool_call_count: i64,
    plan_message_count: i64,
    api_coverage_message_count: i64,
    content_tokens_est_total: i64,
    content_tokens_est_user: i64,
    content_tokens_est_assistant: i64,
    api_tokens_total: i64,
    api_input_tokens_total: i64,
    api_output_tokens_total: i64,
    api_cache_read_tokens_total: i64,
    api_cache_creation_tokens_total: i64,
    api_thinking_tokens_total: i64,
    plan_content_tokens_est_total: i64,
    plan_api_tokens_total: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UsageModelsDailyRow {
    day_id: i64,
    agent_slug: String,
    workspace_id: i64,
    source_id: String,
    model_family: String,
    model_tier: String,
    message_count: i64,
    user_message_count: i64,
    assistant_message_count: i64,
    tool_call_count: i64,
    plan_message_count: i64,
    api_coverage_message_count: i64,
    content_tokens_est_total: i64,
    content_tokens_est_user: i64,
    content_tokens_est_assistant: i64,
    api_tokens_total: i64,
    api_input_tokens_total: i64,
    api_output_tokens_total: i64,
    api_cache_read_tokens_total: i64,
    api_cache_creation_tokens_total: i64,
    api_thinking_tokens_total: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TokenDailyStatsRow {
    day_id: i64,
    agent_slug: String,
    source_id: String,
    model_family: String,
    api_call_count: i64,
    user_message_count: i64,
    assistant_message_count: i64,
    tool_message_count: i64,
    total_input_tokens: i64,
    total_output_tokens: i64,
    total_cache_read_tokens: i64,
    total_cache_creation_tokens: i64,
    total_thinking_tokens: i64,
    grand_total_tokens: i64,
    total_content_chars: i64,
    total_tool_calls: i64,
    /// Cost rounded to 1e-6 micro-dollars for exact deterministic comparison.
    estimated_cost_micro_usd: i64,
    session_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct MessageMetricIdentity {
    day_id: i64,
    hour_id: i64,
    agent_slug: String,
    source_id: String,
    role: String,
    model_name: Option<String>,
    model_family: String,
    model_tier: String,
    provider: String,
    api_data_source: String,
    content_chars: i64,
    content_tokens_est: i64,
    api_input_tokens: Option<i64>,
    api_output_tokens: Option<i64>,
    api_cache_read_tokens: Option<i64>,
    api_cache_creation_tokens: Option<i64>,
    api_thinking_tokens: Option<i64>,
    tool_call_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct TokenUsageIdentity {
    day_id: i64,
    agent_slug: String,
    source_id: String,
    role: String,
    model_name: Option<String>,
    model_family: Option<String>,
    model_tier: Option<String>,
    provider: Option<String>,
    data_source: String,
    content_chars: i64,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_creation_tokens: Option<i64>,
    thinking_tokens: Option<i64>,
    total_tokens: Option<i64>,
    tool_call_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DerivedSnapshot {
    usage_daily: Vec<UsageBucketRow>,
    usage_hourly: Vec<UsageBucketRow>,
    usage_models_daily: Vec<UsageModelsDailyRow>,
    token_daily_stats: Vec<TokenDailyStatsRow>,
    daily_stats: Vec<(i64, String, String, i64, i64, i64)>,
    message_metrics_identities: BTreeMap<MessageMetricIdentity, usize>,
    token_usage_identities: BTreeMap<TokenUsageIdentity, usize>,
}

fn capture_derived_snapshot(conn: &FrankenConnection) -> DerivedSnapshot {
    let usage_daily = conn
        .query_map_collect(
            "SELECT day_id, agent_slug, workspace_id, source_id,
                    message_count, user_message_count, assistant_message_count,
                    tool_call_count, plan_message_count, api_coverage_message_count,
                    content_tokens_est_total, content_tokens_est_user, content_tokens_est_assistant,
                    api_tokens_total, api_input_tokens_total, api_output_tokens_total,
                    api_cache_read_tokens_total, api_cache_creation_tokens_total,
                    api_thinking_tokens_total, plan_content_tokens_est_total, plan_api_tokens_total
             FROM usage_daily
             ORDER BY day_id, agent_slug, workspace_id, source_id",
            &[],
            |r: &Row| {
                Ok(UsageBucketRow {
                    bucket_id: r.get_typed(0)?,
                    agent_slug: r.get_typed(1)?,
                    workspace_id: r.get_typed(2)?,
                    source_id: r.get_typed(3)?,
                    message_count: r.get_typed(4)?,
                    user_message_count: r.get_typed(5)?,
                    assistant_message_count: r.get_typed(6)?,
                    tool_call_count: r.get_typed(7)?,
                    plan_message_count: r.get_typed(8)?,
                    api_coverage_message_count: r.get_typed(9)?,
                    content_tokens_est_total: r.get_typed(10)?,
                    content_tokens_est_user: r.get_typed(11)?,
                    content_tokens_est_assistant: r.get_typed(12)?,
                    api_tokens_total: r.get_typed(13)?,
                    api_input_tokens_total: r.get_typed(14)?,
                    api_output_tokens_total: r.get_typed(15)?,
                    api_cache_read_tokens_total: r.get_typed(16)?,
                    api_cache_creation_tokens_total: r.get_typed(17)?,
                    api_thinking_tokens_total: r.get_typed(18)?,
                    plan_content_tokens_est_total: r.get_typed(19)?,
                    plan_api_tokens_total: r.get_typed(20)?,
                })
            },
        )
        .expect("read usage_daily");

    let usage_hourly = conn
        .query_map_collect(
            "SELECT hour_id, agent_slug, workspace_id, source_id,
                    message_count, user_message_count, assistant_message_count,
                    tool_call_count, plan_message_count, api_coverage_message_count,
                    content_tokens_est_total, content_tokens_est_user, content_tokens_est_assistant,
                    api_tokens_total, api_input_tokens_total, api_output_tokens_total,
                    api_cache_read_tokens_total, api_cache_creation_tokens_total,
                    api_thinking_tokens_total, plan_content_tokens_est_total, plan_api_tokens_total
             FROM usage_hourly
             ORDER BY hour_id, agent_slug, workspace_id, source_id",
            &[],
            |r: &Row| {
                Ok(UsageBucketRow {
                    bucket_id: r.get_typed(0)?,
                    agent_slug: r.get_typed(1)?,
                    workspace_id: r.get_typed(2)?,
                    source_id: r.get_typed(3)?,
                    message_count: r.get_typed(4)?,
                    user_message_count: r.get_typed(5)?,
                    assistant_message_count: r.get_typed(6)?,
                    tool_call_count: r.get_typed(7)?,
                    plan_message_count: r.get_typed(8)?,
                    api_coverage_message_count: r.get_typed(9)?,
                    content_tokens_est_total: r.get_typed(10)?,
                    content_tokens_est_user: r.get_typed(11)?,
                    content_tokens_est_assistant: r.get_typed(12)?,
                    api_tokens_total: r.get_typed(13)?,
                    api_input_tokens_total: r.get_typed(14)?,
                    api_output_tokens_total: r.get_typed(15)?,
                    api_cache_read_tokens_total: r.get_typed(16)?,
                    api_cache_creation_tokens_total: r.get_typed(17)?,
                    api_thinking_tokens_total: r.get_typed(18)?,
                    plan_content_tokens_est_total: r.get_typed(19)?,
                    plan_api_tokens_total: r.get_typed(20)?,
                })
            },
        )
        .expect("read usage_hourly");

    let usage_models_daily = conn
        .query_map_collect(
            "SELECT day_id, agent_slug, workspace_id, source_id, model_family, model_tier,
                    message_count, user_message_count, assistant_message_count,
                    tool_call_count, plan_message_count, api_coverage_message_count,
                    content_tokens_est_total, content_tokens_est_user, content_tokens_est_assistant,
                    api_tokens_total, api_input_tokens_total, api_output_tokens_total,
                    api_cache_read_tokens_total, api_cache_creation_tokens_total,
                    api_thinking_tokens_total
             FROM usage_models_daily
             ORDER BY day_id, agent_slug, workspace_id, source_id, model_family, model_tier",
            &[],
            |r: &Row| {
                Ok(UsageModelsDailyRow {
                    day_id: r.get_typed(0)?,
                    agent_slug: r.get_typed(1)?,
                    workspace_id: r.get_typed(2)?,
                    source_id: r.get_typed(3)?,
                    model_family: r.get_typed(4)?,
                    model_tier: r.get_typed(5)?,
                    message_count: r.get_typed(6)?,
                    user_message_count: r.get_typed(7)?,
                    assistant_message_count: r.get_typed(8)?,
                    tool_call_count: r.get_typed(9)?,
                    plan_message_count: r.get_typed(10)?,
                    api_coverage_message_count: r.get_typed(11)?,
                    content_tokens_est_total: r.get_typed(12)?,
                    content_tokens_est_user: r.get_typed(13)?,
                    content_tokens_est_assistant: r.get_typed(14)?,
                    api_tokens_total: r.get_typed(15)?,
                    api_input_tokens_total: r.get_typed(16)?,
                    api_output_tokens_total: r.get_typed(17)?,
                    api_cache_read_tokens_total: r.get_typed(18)?,
                    api_cache_creation_tokens_total: r.get_typed(19)?,
                    api_thinking_tokens_total: r.get_typed(20)?,
                })
            },
        )
        .expect("read usage_models_daily");

    let token_daily_stats = conn
        .query_map_collect(
            "SELECT day_id, agent_slug, source_id, model_family,
                    api_call_count, user_message_count, assistant_message_count, tool_message_count,
                    total_input_tokens, total_output_tokens, total_cache_read_tokens,
                    total_cache_creation_tokens, total_thinking_tokens, grand_total_tokens,
                    total_content_chars, total_tool_calls, estimated_cost_usd, session_count
             FROM token_daily_stats
             ORDER BY day_id, agent_slug, source_id, model_family",
            &[],
            |r: &Row| {
                let cost: f64 = r.get_typed(16)?;
                Ok(TokenDailyStatsRow {
                    day_id: r.get_typed(0)?,
                    agent_slug: r.get_typed(1)?,
                    source_id: r.get_typed(2)?,
                    model_family: r.get_typed(3)?,
                    api_call_count: r.get_typed(4)?,
                    user_message_count: r.get_typed(5)?,
                    assistant_message_count: r.get_typed(6)?,
                    tool_message_count: r.get_typed(7)?,
                    total_input_tokens: r.get_typed(8)?,
                    total_output_tokens: r.get_typed(9)?,
                    total_cache_read_tokens: r.get_typed(10)?,
                    total_cache_creation_tokens: r.get_typed(11)?,
                    total_thinking_tokens: r.get_typed(12)?,
                    grand_total_tokens: r.get_typed(13)?,
                    total_content_chars: r.get_typed(14)?,
                    total_tool_calls: r.get_typed(15)?,
                    estimated_cost_micro_usd: (cost * 1_000_000.0).round() as i64,
                    session_count: r.get_typed(17)?,
                })
            },
        )
        .expect("read token_daily_stats");

    let daily_stats = conn
        .query_map_collect(
            "SELECT day_id, agent_slug, source_id, session_count, message_count, total_chars
             FROM daily_stats
             ORDER BY day_id, agent_slug, source_id",
            &[],
            |r: &Row| {
                Ok((
                    r.get_typed(0)?,
                    r.get_typed(1)?,
                    r.get_typed(2)?,
                    r.get_typed(3)?,
                    r.get_typed(4)?,
                    r.get_typed(5)?,
                ))
            },
        )
        .expect("read daily_stats");

    let mut message_metrics_identities = BTreeMap::new();
    let mm_rows = conn
        .query_map_collect(
            "SELECT day_id, hour_id, agent_slug, source_id, role,
                    model_name, model_family, model_tier, provider, api_data_source,
                    content_chars, content_tokens_est,
                    api_input_tokens, api_output_tokens, api_cache_read_tokens,
                    api_cache_creation_tokens, api_thinking_tokens, tool_call_count
             FROM message_metrics",
            &[],
            |r: &Row| {
                Ok(MessageMetricIdentity {
                    day_id: r.get_typed(0)?,
                    hour_id: r.get_typed(1)?,
                    agent_slug: r.get_typed(2)?,
                    source_id: r.get_typed(3)?,
                    role: r.get_typed(4)?,
                    model_name: r.get_typed(5)?,
                    model_family: r.get_typed(6)?,
                    model_tier: r.get_typed(7)?,
                    provider: r.get_typed(8)?,
                    api_data_source: r.get_typed(9)?,
                    content_chars: r.get_typed(10)?,
                    content_tokens_est: r.get_typed(11)?,
                    api_input_tokens: r.get_typed(12)?,
                    api_output_tokens: r.get_typed(13)?,
                    api_cache_read_tokens: r.get_typed(14)?,
                    api_cache_creation_tokens: r.get_typed(15)?,
                    api_thinking_tokens: r.get_typed(16)?,
                    tool_call_count: r.get_typed(17)?,
                })
            },
        )
        .expect("read message_metrics");
    for row in mm_rows {
        *message_metrics_identities.entry(row).or_insert(0) += 1;
    }

    let agents_map: BTreeMap<i64, String> = conn
        .query_map_collect("SELECT id, slug FROM agents", &[], |r: &Row| {
            Ok((r.get_typed::<i64>(0)?, r.get_typed::<String>(1)?))
        })
        .expect("read agents")
        .into_iter()
        .collect();

    let mut token_usage_identities = BTreeMap::new();
    let tu_rows = conn
        .query_map_collect(
            "SELECT day_id,
                    agent_id,
                    source_id, role,
                    model_name, model_family, model_tier, provider, data_source,
                    content_chars,
                    input_tokens, output_tokens, cache_read_tokens,
                    cache_creation_tokens, thinking_tokens, total_tokens, tool_call_count
             FROM token_usage",
            &[],
            |r: &Row| {
                let agent_id: i64 = r.get_typed(1)?;
                let agent_slug = agents_map
                    .get(&agent_id)
                    .cloned()
                    .unwrap_or_else(|| "unknown".to_string());
                Ok(TokenUsageIdentity {
                    day_id: r.get_typed(0)?,
                    agent_slug,
                    source_id: r.get_typed(2)?,
                    role: r.get_typed(3)?,
                    model_name: r.get_typed(4)?,
                    model_family: r.get_typed(5)?,
                    model_tier: r.get_typed(6)?,
                    provider: r.get_typed(7)?,
                    data_source: r.get_typed(8)?,
                    content_chars: r.get_typed(9)?,
                    input_tokens: r.get_typed(10)?,
                    output_tokens: r.get_typed(11)?,
                    cache_read_tokens: r.get_typed(12)?,
                    cache_creation_tokens: r.get_typed(13)?,
                    thinking_tokens: r.get_typed(14)?,
                    total_tokens: r.get_typed(15)?,
                    tool_call_count: r.get_typed(16)?,
                })
            },
        )
        .expect("read token_usage");
    for row in tu_rows {
        *token_usage_identities.entry(row).or_insert(0) += 1;
    }

    DerivedSnapshot {
        usage_daily,
        usage_hourly,
        usage_models_daily,
        token_daily_stats,
        daily_stats,
        message_metrics_identities,
        token_usage_identities,
    }
}

/// Helper to create a clean disposable two-provider fixture (Claude Code + Codex
/// + a suppressed Cline finish row) for acceptance test 1.
fn seed_two_provider_canonical_archive(
    db_path: &Path,
    workspace: &Path,
    include_duplicates: bool,
    defer_delayed_codex_record: bool,
) -> (i64, i64) {
    let storage = FrankenStorage::open(db_path).expect("open storage");
    let claude_id = storage
        .ensure_agent(&make_agent("claude_code", "Claude Code"))
        .expect("ensure claude_code");
    let codex_id = storage
        .ensure_agent(&make_agent("codex", "Codex"))
        .expect("ensure codex");
    let cline_id = storage
        .ensure_agent(&make_agent("cline", "Cline"))
        .expect("ensure cline");
    let ws_id = storage
        .ensure_workspace(workspace, Some("ws-two-prov"))
        .expect("ensure workspace");
    ensure_source_row(storage.raw(), "remote-b", "ssh");

    let claude_path = workspace.join("claude-sess-1.jsonl");
    let codex_path = workspace.join("codex-sess-1.jsonl");
    let cline_path = workspace.join("cline-sess-1.jsonl");

    // Claude Code conversation:
    // - msg 0: user prompt (estimated-only, 400 chars -> 100 est tokens)
    // - msg 1: Day 2 assistant reply (exact API: 800 in, 300 out -> 1100 tokens)
    // - msg 2: DELAYED Day 1 assistant reply (higher id, earlier timestamp! exact API: 1200 in, 450 out, 200 cache_read, 50 cache_create -> 1900 tokens)
    let claude_msgs = vec![
        make_message(0, MessageRole::User, DAY1_TS, &"u".repeat(400), json!({})),
        make_message(
            1,
            MessageRole::Agent,
            DAY2_TS + 1_000,
            &"a".repeat(320),
            claude_exact_extra("claude-opus-4-20250514", 800, 300, 0, 0),
        ),
        make_message(
            2,
            MessageRole::Agent,
            DAY1_TS + 5_000,
            &"d".repeat(600),
            claude_exact_extra("claude-opus-4-20250514", 1200, 450, 200, 50),
        ),
    ];

    let claude_conv_id = storage
        .insert_conversation_tree(
            claude_id,
            Some(ws_id),
            &make_conversation(
                "local",
                "claude_code",
                workspace,
                &claude_path,
                "claude-sess-1",
                "Claude Two-Provider Session",
                DAY1_TS,
                claude_msgs.clone(),
            ),
        )
        .expect("insert claude conv")
        .conversation_id;

    // Codex conversation on remote-b:
    // - msg 0: user prompt (estimated-only, 200 chars -> 50 est tokens)
    // - msg 1: Day 2 assistant reply (exact API: 600 in, 250 out -> 850 tokens)
    // - msg 2: Day 2 assistant reply WITHOUT exact API metadata (estimate-only!)
    // - msg 3 (delayed): Day 1 assistant reply (exact API: 500 in, 150 out -> 650 tokens)
    let mut codex_msgs = vec![
        make_message(
            0,
            MessageRole::User,
            DAY1_TS + 100,
            &"p".repeat(200),
            json!({}),
        ),
        make_message(
            1,
            MessageRole::Agent,
            DAY2_TS + 2_000,
            &"c".repeat(400),
            codex_exact_extra("gpt-4o-2024-08-06", 600, 250),
        ),
        make_message(
            2,
            MessageRole::Agent,
            DAY2_TS + 3_000,
            &"e".repeat(240),
            json!({"model": "gpt-4o-2024-08-06"}),
        ),
    ];
    if !defer_delayed_codex_record {
        codex_msgs.push(make_message(
            3,
            MessageRole::Agent,
            DAY1_TS + 2_000,
            &"l".repeat(360),
            codex_exact_extra("gpt-4o-2024-08-06", 500, 150),
        ));
    }

    let codex_conv_id = storage
        .insert_conversation_tree(
            codex_id,
            Some(ws_id),
            &make_conversation(
                "remote-b",
                "codex",
                workspace,
                &codex_path,
                "codex-sess-1",
                "Codex Remote Session",
                DAY1_TS + 100,
                codex_msgs,
            ),
        )
        .expect("insert codex conv")
        .conversation_id;

    // Cline conversation containing a deliberately suppressed request-finish row
    // (must contribute 0 API tokens AND 0 estimated content tokens).
    storage
        .insert_conversation_tree(
            cline_id,
            Some(ws_id),
            &make_conversation(
                "local",
                "cline",
                workspace,
                &cline_path,
                "cline-sess-1",
                "Cline Suppressed Row Session",
                DAY1_TS + 300,
                vec![make_message(
                    0,
                    MessageRole::Agent,
                    DAY1_TS + 300,
                    &"s".repeat(400),
                    cline_suppressed_extra(),
                )],
            ),
        )
        .expect("insert cline conv");

    if include_duplicates {
        // 1. Historical `projects/`-prefixed duplicate conversation twin on the
        //    same (source_id, agent_id, source_path) with duplicate messages!
        storage
            .insert_conversation_tree(
                claude_id,
                Some(ws_id),
                &make_conversation(
                    "local",
                    "claude_code",
                    workspace,
                    &claude_path,
                    "projects/claude-sess-1",
                    "Claude Twin Duplicate",
                    DAY1_TS,
                    claude_msgs,
                ),
            )
            .expect("insert duplicate claude twin");

        // 2. Duplicate message row inserted inside the same Codex conversation
        //    at a higher idx with identical (created_at, role, author, content).
        storage
            .raw()
            .execute_compat(
                "INSERT INTO messages (conversation_id, idx, role, author, created_at, content, extra_json)
                 VALUES (?1, 99, 'agent', NULL, ?2, ?3, ?4)",
                fparams![
                    codex_conv_id,
                    DAY2_TS + 2_000,
                    "c".repeat(400),
                    codex_exact_extra("gpt-4o-2024-08-06", 600, 250).to_string()
                ],
            )
            .expect("insert duplicate codex message");
    }

    storage.close().expect("close seeded storage");
    (claude_conv_id, codex_conv_id)
}

#[test]
fn acceptance_1_two_provider_damaged_derived_replay_matches_clean_independent_replay() {
    let tmp = TempDir::new().expect("tempdir");
    let workspace = tmp.path().join("workspace");
    fs::create_dir_all(&workspace).expect("create workspace");

    // 1. Build clean independent reference archive (no duplicates, all records present).
    let clean_dir = tmp.path().join("clean_data");
    fs::create_dir_all(&clean_dir).expect("create clean dir");
    let clean_db = clean_dir.join("agent_search.db");
    seed_two_provider_canonical_archive(&clean_db, &workspace, false, false);

    let clean_conn =
        FrankenConnection::open(clean_db.to_string_lossy().to_string()).expect("open clean db");
    let clean_report = run_canonical_replay(
        &clean_conn,
        Some(&clean_db),
        &CanonicalReplayConfig::default(),
    )
    .expect("clean independent replay");
    assert_eq!(clean_report.status, ReplayRunStatus::Activated);
    assert_eq!(clean_report.completeness, ReplayCompleteness::Complete);
    assert!(clean_report.validation_passed);
    let clean_snapshot = capture_derived_snapshot(&clean_conn);
    clean_conn.close().expect("close clean conn");

    // 2. Build damaged archive with duplicates AND a delayed record that arrives mid-rebuild.
    let damaged_dir = tmp.path().join("damaged_data");
    fs::create_dir_all(&damaged_dir).expect("create damaged dir");
    let damaged_db = damaged_dir.join("agent_search.db");
    let (claude_conv_id, codex_conv_id) =
        seed_two_provider_canonical_archive(&damaged_db, &workspace, true, true);

    // Damage derived tables severely so rollup-only `--fix` CANNOT recover:
    {
        let conn = FrankenConnection::open(damaged_db.to_string_lossy().to_string())
            .expect("open damaged db");
        // Drop Track B ledger completely -> triggers TrackAllRebuildUnavailable!
        conn.execute("DROP TABLE token_usage")
            .expect("drop token_usage ledger");
        // Corrupt Track A rollups with negative counters and phantom day rows!
        conn.execute("DELETE FROM usage_daily")
            .expect("clear usage_daily");
        conn.execute(
            "INSERT INTO usage_daily (day_id, agent_slug, workspace_id, source_id, message_count, api_tokens_total, tool_call_count)
             VALUES (19999, 'claude_code', 0, 'local', 77, 99999, -5)",
        )
        .expect("insert corrupt usage_daily");
        // Corrupt Track B rollups and conversation summaries!
        conn.execute(
            "INSERT OR REPLACE INTO token_daily_stats (day_id, agent_slug, source_id, model_family, grand_total_tokens, last_updated)
             VALUES (19999, 'claude_code', 'local', 'phantom', 88888, 0)",
        )
        .expect("insert corrupt token_daily_stats");
        conn.execute_compat(
            "UPDATE conversations SET total_input_tokens = 999999, api_call_count = 777 WHERE id = ?1",
            fparams![claude_conv_id],
        )
        .expect("corrupt conversation summary");
        conn.close().expect("close damaged db");
    }

    // 3. Prove rollup-only `cass analytics validate --fix --json` cannot repair
    //    missing `token_usage` and explicitly directs operators to `cass analytics replay`.
    let fix_out = cass_cmd(tmp.path(), &damaged_dir)
        .args([
            "analytics",
            "validate",
            "--fix",
            "--json",
            "--data-dir",
            damaged_dir.to_str().unwrap(),
        ])
        .assert()
        .success()
        .get_output()
        .clone();
    let fix_json: Value =
        serde_json::from_slice(&fix_out.stdout).expect("valid validate --fix JSON");
    let skipped = fix_json["data"]["fix"]["skipped_repairs"]
        .as_array()
        .expect("skipped_repairs array");
    assert!(
        skipped.iter().any(|entry| {
            entry["kind"] == "track_all_rebuild_unavailable"
                && entry["reason"]
                    .as_str()
                    .is_some_and(|r| r.contains("cass analytics replay"))
        }),
        "rollup-only --fix must report track_all_rebuild_unavailable and point to canonical replay: {fix_json}"
    );

    // 4. Start bounded canonical replay via real CLI (`--max-batches 1`), pausing mid-run.
    let paused_out = cass_cmd(tmp.path(), &damaged_dir)
        .args([
            "analytics",
            "replay",
            "--max-batches",
            "1",
            "--message-batch-size",
            "2",
            "--json",
            "--data-dir",
            damaged_dir.to_str().unwrap(),
        ])
        .assert()
        .success()
        .get_output()
        .clone();
    let paused_json: Value = serde_json::from_slice(&paused_out.stdout).expect("paused JSON");
    assert_eq!(paused_json["command"], "analytics/replay");
    assert_eq!(paused_json["data"]["status"], "paused");
    assert_eq!(paused_json["data"]["activated"], false);
    assert_eq!(paused_json["data"]["earlier_generation_preserved"], true);
    let gen_id = paused_json["data"]["generation_id"]
        .as_str()
        .expect("generation_id")
        .to_owned();

    // 5. Inject the DELAYED Day-1 Codex record mid-rebuild (arriving after the first checkpoint!).
    {
        let conn = FrankenConnection::open(damaged_db.to_string_lossy().to_string())
            .expect("open damaged db for delayed arrival");
        conn.execute_compat(
            "INSERT INTO messages (conversation_id, idx, role, author, created_at, content, extra_json)
             VALUES (?1, 3, 'agent', NULL, ?2, ?3, ?4)",
            fparams![
                codex_conv_id,
                DAY1_TS + 2_000,
                "l".repeat(360),
                codex_exact_extra("gpt-4o-2024-08-06", 500, 150).to_string()
            ],
        )
        .expect("insert delayed codex record");
        conn.close().expect("close after delayed arrival");
    }

    // 6. Resume and finish canonical replay via real CLI.
    let final_out = cass_cmd(tmp.path(), &damaged_dir)
        .args([
            "analytics",
            "replay",
            "--message-batch-size",
            "2",
            "--json",
            "--data-dir",
            damaged_dir.to_str().unwrap(),
        ])
        .assert()
        .success()
        .get_output()
        .clone();
    let final_json: Value = serde_json::from_slice(&final_out.stdout).expect("final replay JSON");
    assert_eq!(final_json["data"]["generation_id"], gen_id);
    assert_eq!(final_json["data"]["resumed"], true);
    assert_eq!(final_json["data"]["status"], "activated");
    assert_eq!(final_json["data"]["activated"], true);
    assert_eq!(final_json["data"]["completeness"], "complete");
    assert_eq!(final_json["data"]["validation_passed"], true);
    // Estimate-only and suppressed records exist, so exact_usage_complete must remain false!
    assert_eq!(final_json["data"]["exact_usage_complete"], false);
    assert!(
        final_json["data"]["observations"]["duplicate_conversations_collapsed"]
            .as_u64()
            .unwrap()
            >= 1,
        "expected duplicate conversation twin to be collapsed: {final_json}"
    );
    assert!(
        final_json["data"]["observations"]["duplicate_messages_skipped"]
            .as_u64()
            .unwrap()
            >= 4,
        "expected duplicate twin + intra-conversation messages to be deduplicated: {final_json}"
    );
    assert_eq!(final_json["data"]["observations"]["exact_api_messages"], 4);
    assert_eq!(
        final_json["data"]["observations"]["estimated_only_messages"],
        3
    );
    assert_eq!(final_json["data"]["observations"]["suppressed_messages"], 1);
    assert_eq!(
        final_json["data"]["observations"]["exact_api_tokens_total"],
        1100 + 1900 + 850 + 650
    );

    // 7. Compare EVERY derived total and identity bit-for-bit against the clean independent replay!
    let repaired_conn =
        FrankenConnection::open(damaged_db.to_string_lossy().to_string()).expect("open repaired");
    let repaired_snapshot = capture_derived_snapshot(&repaired_conn);
    assert_eq!(repaired_snapshot.usage_daily, clean_snapshot.usage_daily);
    assert_eq!(repaired_snapshot.usage_hourly, clean_snapshot.usage_hourly);
    assert_eq!(
        repaired_snapshot.usage_models_daily,
        clean_snapshot.usage_models_daily
    );
    assert_eq!(
        repaired_snapshot.token_daily_stats,
        clean_snapshot.token_daily_stats
    );
    assert_eq!(repaired_snapshot.daily_stats, clean_snapshot.daily_stats);
    assert_eq!(
        repaired_snapshot.message_metrics_identities,
        clean_snapshot.message_metrics_identities
    );
    assert_eq!(
        repaired_snapshot.token_usage_identities,
        clean_snapshot.token_usage_identities
    );
    // Verify suppressed Cline message contributed 0 estimated tokens and 0 API tokens.
    let (cline_est, cline_api): (i64, i64) = repaired_conn
        .query_row_map(
            "SELECT content_tokens_est_total, api_tokens_total FROM usage_daily WHERE agent_slug = 'cline'",
            &[],
            |r: &Row| Ok((r.get_typed(0)?, r.get_typed(1)?)),
        )
        .expect("query cline row");
    assert_eq!(
        cline_est, 0,
        "suppressed row must not invent estimated tokens"
    );
    assert_eq!(cline_api, 0, "suppressed row must not invent API tokens");
    repaired_conn.close().expect("close repaired conn");

    // 8. Real CLI `cass analytics validate --json` must pass with 0 errors, 0 warnings, 0 drift.
    let validate_out = cass_cmd(tmp.path(), &damaged_dir)
        .args([
            "analytics",
            "validate",
            "--json",
            "--data-dir",
            damaged_dir.to_str().unwrap(),
        ])
        .assert()
        .success()
        .get_output()
        .clone();
    let validate_json: Value =
        serde_json::from_slice(&validate_out.stdout).expect("valid post-replay validate JSON");
    assert_eq!(
        validate_json["data"]["summary"]["errors"], 0,
        "{validate_json}"
    );
    assert_eq!(
        validate_json["data"]["summary"]["warnings"], 0,
        "{validate_json}"
    );
    assert_eq!(
        validate_json["data"]["summary"]["drift_entries"], 0,
        "{validate_json}"
    );
}

#[test]
fn acceptance_2_withheld_required_source_and_mid_rebuild_withdrawal_preserve_honesty() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let workspace = tmp.path().join("workspace");
    fs::create_dir_all(&data_dir).expect("create data dir");
    fs::create_dir_all(&workspace).expect("create workspace");
    let db_path = data_dir.join("agent_search.db");

    let gamma_path = workspace.join("gamma-withdrawn.jsonl");
    let alpha_path = workspace.join("alpha-eligible.jsonl");
    let beta_path = workspace.join("beta-withheld.jsonl");
    fs::write(&gamma_path, "{}\n").expect("write gamma");
    fs::write(&alpha_path, "{}\n").expect("write alpha");
    fs::write(&beta_path, "{}\n").expect("write beta");

    // Seed three sources in lexicographic order so `a-gamma` is staged FIRST,
    // `b-alpha` is eligible, and `c-beta` is a required source that will be withheld.
    {
        let storage = FrankenStorage::open(&db_path).expect("open storage");
        let claude_id = storage
            .ensure_agent(&make_agent("claude_code", "Claude Code"))
            .expect("ensure claude_code");
        let codex_id = storage
            .ensure_agent(&make_agent("codex", "Codex"))
            .expect("ensure codex");
        let ws_id = storage
            .ensure_workspace(&workspace, Some("ws-acc2"))
            .expect("ensure workspace");

        for sid in ["a-gamma", "b-alpha", "c-beta"] {
            ensure_source_row(storage.raw(), sid, "ssh");
        }

        // a-gamma: will be staged in batch 1, then WITHDRAWN via forget during rebuild!
        storage
            .insert_conversation_tree(
                claude_id,
                Some(ws_id),
                &make_conversation(
                    "a-gamma",
                    "claude_code",
                    &workspace,
                    &gamma_path,
                    "gamma-sess",
                    "Gamma Session To Withdraw",
                    DAY1_TS,
                    vec![make_message(
                        0,
                        MessageRole::Agent,
                        DAY1_TS + 1_000,
                        &"g".repeat(400),
                        claude_exact_extra("claude-opus-4-20250514", 6000, 3000, 0, 0),
                    )],
                ),
            )
            .expect("insert gamma");

        // b-alpha: eligible source with 1 exact API message (700 tokens) + 1 estimate-only user message (400 chars -> 100 est tokens).
        storage
            .insert_conversation_tree(
                claude_id,
                Some(ws_id),
                &make_conversation(
                    "b-alpha",
                    "claude_code",
                    &workspace,
                    &alpha_path,
                    "alpha-sess",
                    "Alpha Eligible Session",
                    DAY1_TS + 2_000,
                    vec![
                        make_message(
                            0,
                            MessageRole::User,
                            DAY1_TS + 2_000,
                            &"u".repeat(400),
                            json!({}),
                        ),
                        make_message(
                            1,
                            MessageRole::Agent,
                            DAY1_TS + 3_000,
                            &"a".repeat(200),
                            claude_exact_extra("claude-sonnet-4-20250514", 500, 200, 0, 0),
                        ),
                    ],
                ),
            )
            .expect("insert alpha");

        // c-beta: required canonical source that will be WITHHELD during replay.
        storage
            .insert_conversation_tree(
                codex_id,
                Some(ws_id),
                &make_conversation(
                    "c-beta",
                    "codex",
                    &workspace,
                    &beta_path,
                    "beta-sess",
                    "Beta Withheld Required Session",
                    DAY1_TS + 4_000,
                    vec![make_message(
                        0,
                        MessageRole::Agent,
                        DAY1_TS + 4_000,
                        &"b".repeat(800),
                        codex_exact_extra("gpt-4o-2024-08-06", 30_000, 12_000),
                    )],
                ),
            )
            .expect("insert beta");

        // Seed pre-existing active analytics containing stale usage for BOTH c-beta and a-gamma
        // to prove neither withheld nor withdrawn usage is carried forward or restored!
        storage.rebuild_analytics().expect("seed prior track a");
        storage.raw().execute(
            "INSERT OR REPLACE INTO token_daily_stats
                (day_id, agent_slug, source_id, model_family, api_call_count, grand_total_tokens, last_updated)
             VALUES
                (1988, 'codex', 'c-beta', 'gpt', 1, 42000, 1749950000000),
                (1988, 'claude_code', 'a-gamma', 'claude', 1, 9000, 1749950000000)",
        )
        .expect("seed stale track b");
        storage.close().expect("close after seeding");
    }

    // Step 1: Run bounded replay (`--max-batches 1`) with `c-beta` required and withheld.
    // This stages `a-gamma` into the isolated generation BEFORE `a-gamma` is withdrawn!
    let paused_out = cass_cmd(tmp.path(), &data_dir)
        .args([
            "analytics",
            "replay",
            "--require-source",
            "c-beta",
            "--withhold-source",
            "c-beta",
            "--max-batches",
            "1",
            "--message-batch-size",
            "1",
            "--json",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ])
        .assert()
        .success()
        .get_output()
        .clone();
    let paused_json: Value = serde_json::from_slice(&paused_out.stdout).expect("paused JSON");
    assert_eq!(paused_json["data"]["status"], "paused");

    // Verify `a-gamma` REALLY WAS staged in the isolated generation before withdrawal!
    {
        let conn = FrankenConnection::open(db_path.to_string_lossy().to_string()).unwrap();
        let staged_gamma: i64 = conn
            .query_row_map(
                "SELECT COUNT(*) FROM analytics_replay_stage_message_metrics WHERE source_id = 'a-gamma'",
                &[],
                |r: &Row| r.get_typed(0),
            )
            .expect("check staged gamma");
        assert_eq!(
            staged_gamma, 1,
            "a-gamma must have been durably staged before mid-rebuild withdrawal"
        );
        conn.close().unwrap();
    }

    // Step 2: WITHDRAW `a-gamma` DURING REBUILD using real `forget_conversations_by_source_glob`!
    {
        let storage = FrankenStorage::open(&db_path).expect("open storage for forget");
        let forgotten = storage
            .forget_conversations_by_source_glob("*/gamma-withdrawn.jsonl", false)
            .expect("forget gamma during rebuild");
        assert_eq!(forgotten.conversations_deleted, 1);
        storage.close().expect("close after forget");
    }

    // Step 3: Prove `--fail-on-gaps` refuses activation when required source `c-beta` is withheld,
    // leaving earlier active tables intact.
    let refused_out = cass_cmd(tmp.path(), &data_dir)
        .args([
            "analytics",
            "replay",
            "--require-source",
            "c-beta",
            "--withhold-source",
            "c-beta",
            "--fail-on-gaps",
            "--json",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run fail-on-gaps replay");
    assert_eq!(
        refused_out.status.code(),
        Some(9),
        "--fail-on-gaps must refuse activation with exit code 9"
    );

    // Earlier active generation must still contain the untouched pre-replay stale c-beta row.
    {
        let conn = FrankenConnection::open(db_path.to_string_lossy().to_string()).unwrap();
        let prior_beta: i64 = conn
            .query_row_map(
                "SELECT COUNT(*) FROM usage_daily WHERE source_id = 'c-beta'",
                &[],
                |r: &Row| r.get_typed(0),
            )
            .unwrap();
        assert!(
            prior_beta > 0,
            "earlier active generation must stay intact after --fail-on-gaps refusal"
        );
        conn.close().unwrap();
    }

    // Step 4: Resume and activate canonical replay preserving irrecoverable gaps visibly.
    let final_out = cass_cmd(tmp.path(), &data_dir)
        .args([
            "analytics",
            "replay",
            "--require-source",
            "c-beta",
            "--withhold-source",
            "c-beta",
            "--json",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ])
        .assert()
        .success()
        .get_output()
        .clone();
    let final_json: Value = serde_json::from_slice(&final_out.stdout).expect("final JSON");
    assert_eq!(final_json["data"]["status"], "activated");
    assert_eq!(
        final_json["data"]["completeness"], "incomplete_with_gaps",
        "must never emit misleading completeness claim when required source is withheld: {final_json}"
    );
    assert_eq!(final_json["data"]["exact_usage_complete"], false);
    assert!(
        final_json["data"]["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["kind"] == "withheld_required_source"
                && g["source"].as_str().is_some_and(|s| s.contains("c-beta"))),
        "gaps must explicitly name withheld required source c-beta: {final_json}"
    );
    assert!(
        final_json["data"]["withdrawn_sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s.as_str().is_some_and(|v| v.contains("a-gamma"))),
        "withdrawn_sources must record mid-rebuild withdrawal of a-gamma: {final_json}"
    );
    assert!(
        final_json["data"]["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["source_id"] == "a-gamma"
                && s["disposition"] == "withdrawn"
                && s["reconciled_after_staging"] == true
                && s["messages_staged"] == 0),
        "a-gamma source summary must prove reconciliation purged staged content: {final_json}"
    );

    // Step 5: Verify directly in SQLite:
    // - ZERO rows for withheld `c-beta` across ALL derived tables (no invented or carried-over usage).
    // - ZERO rows for withdrawn `a-gamma` across ALL derived tables (no restored withdrawn content).
    // - Exact vs estimated separation strictly preserved for eligible `b-alpha`.
    {
        let conn = FrankenConnection::open(db_path.to_string_lossy().to_string()).unwrap();
        for (table, col) in [
            ("message_metrics", "source_id"),
            ("usage_hourly", "source_id"),
            ("usage_daily", "source_id"),
            ("usage_models_daily", "source_id"),
            ("token_usage", "source_id"),
            ("token_daily_stats", "source_id"),
            ("daily_stats", "source_id"),
        ] {
            for forbidden in ["c-beta", "a-gamma"] {
                let count: i64 = conn
                    .query_row_map(
                        &format!("SELECT COUNT(*) FROM {table} WHERE {col} = ?1"),
                        fparams![forbidden],
                        |r: &Row| r.get_typed(0),
                    )
                    .unwrap();
                assert_eq!(
                    count, 0,
                    "table {table} must contain zero rows for {forbidden} (got {count})"
                );
            }
        }

        // Eligible `b-alpha`: exact API total must be strictly 700 (500 + 200),
        // estimate-only user message must carry NULL API tokens & NULL cost!
        let (alpha_msgs, alpha_api_cov, alpha_api_tokens, alpha_est_tokens): (i64, i64, i64, i64) =
            conn.query_row_map(
                "SELECT message_count, api_coverage_message_count, api_tokens_total, content_tokens_est_total
                 FROM usage_daily WHERE source_id = 'b-alpha'",
                &[],
                |r: &Row| {
                    Ok((
                        r.get_typed(0)?,
                        r.get_typed(1)?,
                        r.get_typed(2)?,
                        r.get_typed(3)?,
                    ))
                },
            )
            .expect("query b-alpha usage_daily");
        assert_eq!(alpha_msgs, 2);
        assert_eq!(alpha_api_cov, 1);
        assert_eq!(alpha_api_tokens, 700);
        assert_eq!(alpha_est_tokens, 100 + 50);

        let est_user_leak: i64 = conn
            .query_row_map(
                "SELECT COUNT(*) FROM token_usage
                 WHERE source_id = 'b-alpha' AND role = 'user'
                   AND (data_source != 'estimated' OR total_tokens IS NOT NULL OR estimated_cost_usd IS NOT NULL)",
                &[],
                |r: &Row| r.get_typed(0),
            )
            .unwrap();
        assert_eq!(
            est_user_leak, 0,
            "estimate-only user message must never have invented API tokens or cost"
        );

        let active_gen = read_active_replay_generation(&conn)
            .expect("read active generation")
            .expect("active generation metadata must be persisted");
        assert_eq!(
            active_gen.completeness,
            ReplayCompleteness::IncompleteWithGaps
        );
        assert!(
            active_gen
                .gaps
                .iter()
                .any(|g| g.kind == GapKind::WithheldRequiredSource)
        );
        conn.close().unwrap();
    }

    // Step 6: Downstream `cass analytics validate` and `cass analytics status`
    // MUST visibly surface the incomplete generation (never claim completeness!).
    // Note: clear the forget privacy fence first only if needed for readonly CLI;
    // `validate` and `status` read SQLite directly so verify them now.
    let val_out = cass_cmd(tmp.path(), &data_dir)
        .args([
            "analytics",
            "validate",
            "--json",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ])
        .assert()
        .success()
        .get_output()
        .clone();
    let val_json: Value = serde_json::from_slice(&val_out.stdout).expect("validate JSON");
    assert!(
        val_json["data"]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["id"] == "replay.completeness"
                && c["ok"] == false
                && c["severity"] == "warning"),
        "analytics validate must surface replay.completeness warning for incomplete generation: {val_json}"
    );

    let status_out = cass_cmd(tmp.path(), &data_dir)
        .args([
            "analytics",
            "status",
            "--json",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ])
        .assert()
        .success()
        .get_output()
        .clone();
    let status_json: Value = serde_json::from_slice(&status_out.stdout).expect("status JSON");
    assert_eq!(
        status_json["data"]["replay_generation"]["completeness"],
        "incomplete_with_gaps"
    );
    assert!(
        status_json["data"]["drift"]["signals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["signal"] == "canonical_replay_incomplete"),
        "analytics status must surface canonical_replay_incomplete drift signal: {status_json}"
    );
}

#[test]
fn acceptance_2b_tombstoned_session_still_present_in_canonical_table_is_never_restored() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("agent_search.db");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let shared_path = workspace.join("shared.jsonl");

    let storage = FrankenStorage::open(&db_path).unwrap();
    let claude_id = storage
        .ensure_agent(&make_agent("claude_code", "Claude Code"))
        .unwrap();
    let ws_id = storage
        .ensure_workspace(&workspace, Some("ws-tomb"))
        .unwrap();

    storage
        .insert_conversation_tree(
            claude_id,
            Some(ws_id),
            &make_conversation(
                "local",
                "claude_code",
                &workspace,
                &shared_path,
                "kept-sess",
                "Kept",
                DAY1_TS,
                vec![make_message(
                    0,
                    MessageRole::Agent,
                    DAY1_TS,
                    &"k".repeat(200),
                    claude_exact_extra("claude-sonnet-4-20250514", 300, 100, 0, 0),
                )],
            ),
        )
        .unwrap();
    storage
        .insert_conversation_tree(
            claude_id,
            Some(ws_id),
            &make_conversation(
                "local",
                "claude_code",
                &workspace,
                &shared_path,
                "tombstoned-sess",
                "Withdrawn",
                DAY1_TS + 1_000,
                vec![make_message(
                    0,
                    MessageRole::Agent,
                    DAY1_TS + 1_000,
                    &"w".repeat(200),
                    claude_exact_extra("claude-sonnet-4-20250514", 9_000, 1_000, 0, 0),
                )],
            ),
        )
        .unwrap();

    // Simulate a session-level tombstone that exists in `forgotten_conversations`
    // even though the canonical row wasn't cleaned up yet.
    storage
        .raw()
        .execute_compat(
            "INSERT INTO forgotten_conversations (source_id, agent_slug, source_path, external_id, forgotten_at_ms)
             VALUES ('local', 'claude_code', ?1, 'tombstoned-sess', 1750000000000)",
            fparams![shared_path.to_string_lossy().as_ref()],
        )
        .unwrap();

    let report = run_canonical_replay(
        storage.raw(),
        Some(&db_path),
        &CanonicalReplayConfig::default(),
    )
    .expect("canonical replay with session tombstone");
    assert_eq!(report.status, ReplayRunStatus::Activated);
    assert_eq!(report.observations.withdrawn_conversations_excluded, 1);
    assert_eq!(report.observations.exact_api_tokens_total, 400);
    assert_eq!(report.observations.deduplicated_messages, 1);
}

#[test]
fn acceptance_3_interrupt_checkpointing_and_activation_resume_validate_and_preserve_earlier_generation()
 {
    let tmp = TempDir::new().expect("tempdir");
    let workspace = tmp.path().join("workspace");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("agent_search.db");

    // 1. Seed a two-provider fixture with multiple batches and one oversized 5 KiB message.
    {
        let storage = FrankenStorage::open(&db_path).unwrap();
        let claude_id = storage
            .ensure_agent(&make_agent("claude_code", "Claude Code"))
            .unwrap();
        let codex_id = storage.ensure_agent(&make_agent("codex", "Codex")).unwrap();
        let ws_id = storage
            .ensure_workspace(&workspace, Some("ws-acc3"))
            .unwrap();

        let p1 = workspace.join("p1.jsonl");
        let p2 = workspace.join("p2.jsonl");
        let p3 = workspace.join("p3.jsonl");

        storage
            .insert_conversation_tree(
                claude_id,
                Some(ws_id),
                &make_conversation(
                    "local",
                    "claude_code",
                    &workspace,
                    &p1,
                    "c-1",
                    "Claude Conv 1",
                    DAY1_TS,
                    vec![
                        make_message(
                            0,
                            MessageRole::Agent,
                            DAY1_TS + 1_000,
                            &"a".repeat(200),
                            claude_exact_extra("claude-opus-4-20250514", 400, 100, 0, 0),
                        ),
                        make_message(
                            1,
                            MessageRole::Agent,
                            DAY1_TS + 2_000,
                            &"b".repeat(5_120), // oversized > max_page_bytes (2048), processed intact alone
                            claude_exact_extra("claude-opus-4-20250514", 600, 200, 0, 0),
                        ),
                        make_message(
                            2,
                            MessageRole::Agent,
                            DAY1_TS + 3_000,
                            &"c".repeat(200),
                            claude_exact_extra("claude-opus-4-20250514", 300, 150, 0, 0),
                        ),
                    ],
                ),
            )
            .unwrap();

        storage
            .insert_conversation_tree(
                claude_id,
                Some(ws_id),
                &make_conversation(
                    "local",
                    "claude_code",
                    &workspace,
                    &p2,
                    "c-2",
                    "Claude Conv 2",
                    DAY2_TS,
                    vec![
                        make_message(
                            0,
                            MessageRole::User,
                            DAY2_TS + 1_000,
                            &"u".repeat(240),
                            json!({}),
                        ),
                        make_message(
                            1,
                            MessageRole::Agent,
                            DAY2_TS + 2_000,
                            &"d".repeat(200),
                            claude_exact_extra("claude-sonnet-4-20250514", 700, 300, 0, 0),
                        ),
                    ],
                ),
            )
            .unwrap();

        storage
            .insert_conversation_tree(
                codex_id,
                Some(ws_id),
                &make_conversation(
                    "local",
                    "codex",
                    &workspace,
                    &p3,
                    "x-1",
                    "Codex Conv 1",
                    DAY1_TS + 500,
                    vec![
                        make_message(
                            0,
                            MessageRole::Agent,
                            DAY1_TS + 5_000,
                            &"x".repeat(200),
                            codex_exact_extra("gpt-4o-2024-08-06", 500, 250),
                        ),
                        make_message(
                            1,
                            MessageRole::Agent,
                            DAY2_TS + 5_000,
                            &"y".repeat(200),
                            codex_exact_extra("gpt-4o-2024-08-06", 650, 200),
                        ),
                    ],
                ),
            )
            .unwrap();

        // Establish a distinctive, completely valid EARLIER ACTIVE GENERATION (Generation 0)
        // with known sentinel values (message_count = 1, api_tokens_total = 111) so we can
        // prove readers keep uninterrupted access to Generation 0 across every failure.
        storage.raw().execute_batch(
            "DELETE FROM message_metrics;
             DELETE FROM usage_hourly;
             DELETE FROM usage_daily;
             DELETE FROM usage_models_daily;
             DELETE FROM token_usage;
             DELETE FROM token_daily_stats;
             DELETE FROM daily_stats;
             INSERT INTO message_metrics (
                message_id, created_at_ms, hour_id, day_id, agent_slug, workspace_id, source_id,
                role, content_chars, content_tokens_est, model_name, model_family, model_tier,
                provider, api_input_tokens, api_output_tokens, api_data_source
             ) VALUES (
                1, 1749951000000, 47800, 1991, 'claude_code', 1, 'local',
                'agent', 40, 10, 'claude-opus-4-20250514', 'claude', 'opus', 'anthropic', 100, 11, 'api'
             );
             INSERT INTO usage_daily (
                day_id, agent_slug, workspace_id, source_id, message_count, assistant_message_count,
                api_coverage_message_count, content_tokens_est_total, content_tokens_est_assistant,
                api_tokens_total, api_input_tokens_total, api_output_tokens_total, last_updated
             ) VALUES (
                1991, 'claude_code', 1, 'local', 1, 1, 1, 10, 10, 111, 100, 11, 1749951000000
             );
             INSERT INTO usage_hourly (
                hour_id, agent_slug, workspace_id, source_id, message_count, assistant_message_count,
                api_coverage_message_count, content_tokens_est_total, content_tokens_est_assistant,
                api_tokens_total, api_input_tokens_total, api_output_tokens_total, last_updated
             ) VALUES (
                47800, 'claude_code', 1, 'local', 1, 1, 1, 10, 10, 111, 100, 11, 1749951000000
             );
             INSERT INTO token_usage (
                message_id, conversation_id, agent_id, workspace_id, source_id, timestamp_ms, day_id,
                model_name, model_family, model_tier, provider, input_tokens, output_tokens, total_tokens,
                role, content_chars, data_source
             ) VALUES (
                1, 1, 1, 1, 'local', 1749951000000, 1991,
                'claude-opus-4-20250514', 'claude', 'opus', 'anthropic', 100, 11, 111,
                'agent', 40, 'api'
             );
             INSERT INTO token_daily_stats (
                day_id, agent_slug, source_id, model_family, api_call_count, assistant_message_count,
                total_input_tokens, total_output_tokens, grand_total_tokens, total_content_chars,
                session_count, last_updated
             ) VALUES (
                1991, 'claude_code', 'local', 'claude', 1, 1, 100, 11, 111, 40, 1, 1749951000000
             );",
        )
        .expect("seed generation 0 baseline");
        storage.close().unwrap();
    }

    // Build an independent reference copy of the DB before interruptions to compare final output.
    let reference_db = tmp.path().join("reference.db");
    fs::copy(&db_path, &reference_db).expect("copy reference db");
    let ref_conn =
        FrankenConnection::open(reference_db.to_string_lossy().to_string()).expect("open ref");
    let ref_report = run_canonical_replay(
        &ref_conn,
        Some(&reference_db),
        &CanonicalReplayConfig::default(),
    )
    .expect("reference single-pass replay");
    assert_eq!(ref_report.status, ReplayRunStatus::Activated);
    let expected_snapshot = capture_derived_snapshot(&ref_conn);
    ref_conn.close().unwrap();

    // Helper proving Generation 0 stays 100% intact and queryable through analytics queries.
    let assert_generation_0_intact = |conn: &FrankenConnection, label: &str| {
        let ts = query_tokens_timeseries(conn, &AnalyticsFilter::default(), GroupBy::Day)
            .expect("query generation 0 timeseries");
        assert_eq!(
            ts.totals.message_count, 1,
            "{label}: Generation 0 message_count must stay intact"
        );
        assert_eq!(
            ts.totals.api_tokens_total, 111,
            "{label}: Generation 0 api_tokens_total must stay intact"
        );
        let bd = query_breakdown(
            conn,
            &AnalyticsFilter::default(),
            Dim::Agent,
            Metric::ApiTotal,
            10,
        )
        .expect("query generation 0 breakdown");
        assert_eq!(bd.rows.len(), 1, "{label}: Generation 0 breakdown");
        assert_eq!(bd.rows[0].value, 111, "{label}: Generation 0 agent total");
        let st =
            query_status(conn, &AnalyticsFilter::default()).expect("query generation 0 status");
        let tu_rows = st
            .tables
            .iter()
            .find(|t| t.table == "token_usage")
            .expect("token_usage status")
            .row_count;
        assert_eq!(tu_rows, 1, "{label}: Generation 0 token_usage row count");
    };

    let conn = FrankenConnection::open(db_path.to_string_lossy().to_string()).expect("open db");
    assert_generation_0_intact(&conn, "initial");

    let bounded_config = CanonicalReplayConfig {
        conversation_batch_size: 1,
        message_batch_size: 2,
        max_page_bytes: 2048,
        ..Default::default()
    };

    // 2. Interrupt during checkpointing (`BeforeCheckpointCommit` on batch 2).
    let before_commit_hits = AtomicUsize::new(0);
    let mut interrupt_checkpoint = |ev: &ReplayControlEvent<'_>| {
        if ev.phase == ReplayPhase::BeforeCheckpointCommit {
            let n = before_commit_hits.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 2 {
                anyhow::bail!("simulated crash before checkpoint commit 2");
            }
        }
        Ok(())
    };
    let err = run_canonical_replay_with_control(
        &conn,
        Some(&db_path),
        &bounded_config,
        Some(&mut interrupt_checkpoint),
    )
    .expect_err("must fail on simulated checkpoint crash");
    assert!(err.to_string().contains("checkpoint commit 2"));
    assert_generation_0_intact(&conn, "after BeforeCheckpointCommit crash");

    // Verify batch 1 checkpoint is durable while batch 2 rolled back cleanly.
    let staged_after_crash_1: i64 = conn
        .query_row_map(
            "SELECT COUNT(*) FROM analytics_replay_stage_message_metrics",
            &[],
            |r: &Row| r.get_typed(0),
        )
        .unwrap();
    assert_eq!(
        staged_after_crash_1, 1,
        "batch 1 staged 1 message (before 5 KiB oversized message forced page split), batch 2 rolled back"
    );

    // 3. Resume with bounded `--max-batches 2` pause (verifies bounded batch rows & clean pause).
    let mut paused_cfg = bounded_config.clone();
    paused_cfg.max_batches = Some(2);
    let paused_report =
        run_canonical_replay(&conn, Some(&db_path), &paused_cfg).expect("bounded resume pause");
    assert_eq!(paused_report.status, ReplayRunStatus::Paused);
    assert!(paused_report.resumed);
    assert!(!paused_report.activated);
    assert!(paused_report.earlier_generation_preserved);
    assert_eq!(paused_report.resource_bounds.batches_committed_this_run, 2);
    assert!(paused_report.resource_bounds.max_batch_rows_observed <= 2);
    assert_generation_0_intact(&conn, "after bounded max_batches pause");
    let gen_id = paused_report.generation_id.clone();

    // 4. Corrupt the isolated staging rollup right before validation -> validation MUST fail
    //    and refuse activation, leaving Generation 0 completely intact!
    let corrupted_once = AtomicBool::new(false);
    let mut corrupt_stage_for_validation = |ev: &ReplayControlEvent<'_>| {
        if ev.phase == ReplayPhase::PreActivationValidation
            && !corrupted_once.swap(true, Ordering::SeqCst)
        {
            let side = FrankenConnection::open(db_path.to_string_lossy().to_string())?;
            side.execute("UPDATE analytics_replay_stage_usage_daily SET api_tokens_total = -999")?;
            side.close()?;
        }
        Ok(())
    };
    let aborted_report = run_canonical_replay_with_control(
        &conn,
        Some(&db_path),
        &bounded_config,
        Some(&mut corrupt_stage_for_validation),
    )
    .expect("validation failure returns structured Aborted report");
    assert_eq!(aborted_report.generation_id, gen_id);
    assert_eq!(aborted_report.status, ReplayRunStatus::Aborted);
    assert!(!aborted_report.activated);
    assert!(!aborted_report.validation_passed);
    assert!(aborted_report.earlier_generation_preserved);
    assert!(
        aborted_report
            .validation_checks
            .iter()
            .any(|c| c.id == "stage.track_a.parity" && !c.ok),
        "track A parity check must fail on corrupt staging: {aborted_report:#?}"
    );
    assert!(
        aborted_report
            .validation_checks
            .iter()
            .any(|c| c.id == "stage.non_negative_counters" && !c.ok),
        "non-negative counter check must fail on corrupt staging: {aborted_report:#?}"
    );
    assert_generation_0_intact(&conn, "after pre-activation validation failure");

    // 5. Interrupt DURING ACTIVATION (`BeforeActivationCommit`) -> atomic rollback MUST
    //    preserve Generation 0 AND keep completed staging checkpoints intact!
    let mut interrupt_activation = |ev: &ReplayControlEvent<'_>| {
        if ev.phase == ReplayPhase::BeforeActivationCommit {
            anyhow::bail!("simulated crash right before activation commit");
        }
        Ok(())
    };
    let act_err = run_canonical_replay_with_control(
        &conn,
        Some(&db_path),
        &bounded_config,
        Some(&mut interrupt_activation),
    )
    .expect_err("must fail on simulated activation crash");
    assert!(act_err.to_string().contains("activation commit"));
    assert_generation_0_intact(&conn, "after BeforeActivationCommit rollback");
    assert!(
        table_exists(&conn, "analytics_replay_stage_checkpoints"),
        "staging checkpoints must survive activation rollback for clean retry"
    );

    // 6. Final clean resume & activation: zero double counting, staging cleaned up,
    //    exact match with single-pass independent replay, and deep validation passes!
    let final_report =
        run_canonical_replay(&conn, Some(&db_path), &bounded_config).expect("final clean resume");
    assert_eq!(final_report.generation_id, gen_id);
    assert!(final_report.resumed);
    assert_eq!(final_report.status, ReplayRunStatus::Activated);
    assert!(final_report.activated);
    assert!(final_report.validation_passed);
    assert_eq!(final_report.completeness, ReplayCompleteness::Complete);
    // All sources were already checkpointed before the activation crash, so 0 new
    // checkpoint batches were needed on the final retry (zero double counting!).
    assert_eq!(final_report.resource_bounds.batches_committed_this_run, 0);
    assert!(
        !table_exists(&conn, "analytics_replay_stage_checkpoints"),
        "staging tables must be retired atomically on activation"
    );

    let final_snapshot = capture_derived_snapshot(&conn);
    assert_eq!(final_snapshot, expected_snapshot);

    let val_report = run_validation(&conn, &ValidateConfig::deep());
    assert!(
        val_report.all_ok(),
        "post-activation deep validation must pass: {:#?}",
        val_report
            .checks
            .iter()
            .filter(|c| !c.ok)
            .collect::<Vec<_>>()
    );
    assert!(val_report.drift.is_empty());
    conn.close().unwrap();

    // 7. Verify CLI usage validation rejects unsupported filters and zero bounds with exit code 2.
    let bad_filter = cass_cmd(tmp.path(), &data_dir)
        .args([
            "analytics",
            "replay",
            "--since",
            "2025-06-01",
            "--json",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run replay with unsupported filter");
    assert_eq!(bad_filter.status.code(), Some(2));

    let bad_bound = cass_cmd(tmp.path(), &data_dir)
        .args([
            "analytics",
            "replay",
            "--message-batch-size",
            "0",
            "--json",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run replay with zero batch size");
    assert_eq!(bad_bound.status.code(), Some(2));
}

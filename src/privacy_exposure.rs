//! Read-only privacy exposure preview.
//!
//! Shows what CASS *would* read, index, export, or include in support/repro
//! capsules before an operator proceeds. It reports provider roots (redacted),
//! file counts, size ranges, source classes, secret-looking samples **after
//! redaction**, exclusion rules, raw-mirror policy, export/capsule privacy
//! tier, and optional archive review commands. Only fixtures supply observations.
//!
//! Hard guarantees enforced by this module:
//! * It never mutates files, the database, or the network.
//! * It withholds the contents of all secret samples, including unknown
//!   formats, and applies the swarm evidence redactor to fixture labels.
//! * The preview never scans providers, decrypts exports or captures sources.
//!   A separate indexing process may capture eligible sources by default.

use chrono::Utc;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// Schema identifier for the privacy exposure preview payload.
pub const SCHEMA_VERSION: &str = "cass.swarm.privacy_exposure.v1";

/// Catalog of sensitive modes that require explicit operator opt-in.
///
/// Fixture intentions are descriptive. Only advertise commands the CLI accepts.
const OPT_IN_MODES: &[(&str, &str, &str)] = &[
    (
        "archive-secret-scan",
        "review",
        "Review archived messages for secret-like strings. This reads the archive only.",
    ),
    (
        "decrypt-export",
        "high",
        "Decrypting ChatGPT exports exposes plaintext conversation content.",
    ),
    (
        "support-capsule",
        "review",
        "Support capsules bundle redacted diagnostics intended for sharing.",
    ),
    (
        "repro-capsule",
        "review",
        "Repro capsules embed redacted session excerpts for failure reproduction.",
    ),
    (
        "source-mirror-capture",
        "high",
        "Source-mirror capture stores raw copies of source files on disk.",
    ),
];

#[derive(Debug, Clone)]
struct ProviderExposure {
    name: String,
    source_class: String,
    roots_redacted: Vec<String>,
    enabled: bool,
    file_count: Option<u64>,
    total_bytes: Option<u64>,
    min_file_bytes: Option<u64>,
    max_file_bytes: Option<u64>,
    symlink_count: u64,
    unreadable_count: u64,
    secret_sample_count: u64,
    redacted_samples: Vec<RedactedSample>,
}

#[derive(Debug, Clone)]
struct RedactedSample {
    kind: &'static str,
    original_len: u64,
}

#[derive(Debug, Clone)]
struct ExposureFacts {
    fixture_problem: Option<String>,
    live_enumeration: bool,
    providers: Vec<ProviderExposure>,
    excluded_agents: Vec<String>,
    configured_exclude_paths: Option<usize>,
    configured_exclude_workspaces: Option<usize>,
    raw_mirror_enabled: Option<bool>,
    raw_mirror_manifest_count: Option<u64>,
    raw_mirror_storage_bytes: Option<u64>,
    encrypted_export_present: bool,
    html_export_tier: String,
    support_capsule_requested: bool,
    repro_capsule_requested: bool,
    source_mirror_requested: bool,
}

/// One scoped provider root for opt-in metadata-only live exposure inventory.
#[derive(Debug, Clone)]
pub struct PrivacyProfileRoot {
    pub name: String,
    pub source_class: String,
    pub path: PathBuf,
    pub enabled: bool,
}

/// Explicit opt-in scope for metadata-only exposure inventory.
///
/// The collector uses only directory metadata (`symlink_metadata` / `read_dir`)
/// and never opens or reads raw session or transcript content.
#[derive(Debug, Clone)]
pub struct PrivacyInventoryScope {
    pub profile_roots: Vec<PrivacyProfileRoot>,
    pub raw_mirror_dir: Option<PathBuf>,
    pub raw_mirror_enabled: Option<bool>,
    pub excluded_agents: Vec<String>,
    pub exclude_paths_count: Option<usize>,
    pub exclude_workspaces_count: Option<usize>,
    pub max_files_per_root: usize,
    pub max_depth: usize,
}

impl Default for PrivacyInventoryScope {
    fn default() -> Self {
        Self {
            profile_roots: Vec::new(),
            raw_mirror_dir: None,
            raw_mirror_enabled: None,
            excluded_agents: Vec::new(),
            exclude_paths_count: None,
            exclude_workspaces_count: None,
            max_files_per_root: 10_000,
            max_depth: 8,
        }
    }
}

/// Render the live preview. Conservative and fast by default: it does not scan
/// the corpus or sample secrets (those are opt-in higher-risk reads). It only
/// surfaces the static policy and opt-in catalog so operators can see what each
/// action would require before turning it on.
#[must_use]
pub fn render_privacy_exposure_live() -> Value {
    let mut facts = live_facts();
    facts.raw_mirror_enabled = Some(crate::raw_mirror::capture_enabled());
    render_payload("live", "live", facts)
}

/// Render a live preview with opt-in, strictly metadata-only inventory over an
/// explicit isolated profile/root set. Never reads raw transcript contents and
/// redacts all paths and identifiers before returning.
#[must_use]
pub fn render_privacy_exposure_live_with_inventory(scope: &PrivacyInventoryScope) -> Value {
    let max_files = scope.max_files_per_root.max(1);
    let max_depth = scope.max_depth.max(1);
    let excluded_set: std::collections::BTreeSet<String> = scope
        .excluded_agents
        .iter()
        .map(|agent| agent.to_ascii_lowercase())
        .collect();

    let mut providers = Vec::with_capacity(scope.profile_roots.len());
    for root in &scope.profile_roots {
        let is_excluded = excluded_set.contains(&root.name.to_ascii_lowercase());
        let enabled = root.enabled && !is_excluded;
        let walk = if enabled {
            walk_metadata_only(&root.path, max_depth, max_files)
        } else {
            MetadataWalkStats::default()
        };
        providers.push(ProviderExposure {
            name: redact_sample(&root.name),
            source_class: redact_sample(&root.source_class),
            enabled,
            roots_redacted: vec![redact_sample(&root.path.display().to_string())],
            file_count: walk.file_count,
            total_bytes: walk.total_bytes,
            min_file_bytes: walk.min_file_bytes,
            max_file_bytes: walk.max_file_bytes,
            symlink_count: walk.symlink_count,
            unreadable_count: walk.unreadable_count,
            secret_sample_count: 0,
            redacted_samples: Vec::new(),
        });
    }

    let (mirror_manifests, mirror_bytes) =
        scope.raw_mirror_dir.as_deref().map_or((None, None), |dir| {
            let stats = walk_metadata_only(dir, max_depth, max_files);
            (stats.file_count, stats.total_bytes)
        });

    let mut facts = live_facts();
    facts.live_enumeration = true;
    facts.providers = providers;
    facts.excluded_agents = scope
        .excluded_agents
        .iter()
        .map(|agent| redact_sample(agent))
        .collect();
    facts.configured_exclude_paths = scope.exclude_paths_count.or(facts.configured_exclude_paths);
    facts.configured_exclude_workspaces = scope
        .exclude_workspaces_count
        .or(facts.configured_exclude_workspaces);
    facts.raw_mirror_enabled = Some(
        scope
            .raw_mirror_enabled
            .unwrap_or_else(crate::raw_mirror::capture_enabled),
    );
    facts.raw_mirror_manifest_count = mirror_manifests;
    facts.raw_mirror_storage_bytes = mirror_bytes;
    render_payload("live-inventory", "live", facts)
}

#[derive(Debug, Default)]
struct MetadataWalkStats {
    file_count: Option<u64>,
    total_bytes: Option<u64>,
    min_file_bytes: Option<u64>,
    max_file_bytes: Option<u64>,
    symlink_count: u64,
    unreadable_count: u64,
}

fn walk_metadata_only(root: &Path, max_depth: usize, max_files: usize) -> MetadataWalkStats {
    let mut stats = MetadataWalkStats::default();
    let root_meta = match fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            stats.file_count = Some(0);
            stats.total_bytes = Some(0);
            return stats;
        }
        Err(_) => {
            stats.unreadable_count = 1;
            return stats;
        }
    };
    if root_meta.file_type().is_symlink() {
        stats.symlink_count = 1;
        stats.file_count = Some(0);
        stats.total_bytes = Some(0);
        return stats;
    }
    if root_meta.is_file() {
        let len = root_meta.len();
        stats.file_count = Some(1);
        stats.total_bytes = Some(len);
        stats.min_file_bytes = Some(len);
        stats.max_file_bytes = Some(len);
        return stats;
    }
    if !root_meta.is_dir() {
        stats.unreadable_count = 1;
        return stats;
    }

    let mut files_seen: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut min_bytes: Option<u64> = None;
    let mut max_bytes: Option<u64> = None;
    let mut truncated = false;
    let mut stack = vec![(root.to_path_buf(), 0usize)];

    while let Some((dir, depth)) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => {
                stats.unreadable_count = stats.unreadable_count.saturating_add(1);
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    stats.unreadable_count = stats.unreadable_count.saturating_add(1);
                    continue;
                }
            };
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(_) => {
                    stats.unreadable_count = stats.unreadable_count.saturating_add(1);
                    continue;
                }
            };
            if meta.file_type().is_symlink() {
                stats.symlink_count = stats.symlink_count.saturating_add(1);
                continue;
            }
            if meta.is_dir() {
                if depth < max_depth {
                    stack.push((path, depth + 1));
                } else {
                    truncated = true;
                }
            } else if meta.is_file() {
                if files_seen >= max_files as u64 {
                    truncated = true;
                    break;
                }
                let len = meta.len();
                files_seen = files_seen.saturating_add(1);
                total_bytes = total_bytes.saturating_add(len);
                min_bytes = Some(min_bytes.map_or(len, |current| current.min(len)));
                max_bytes = Some(max_bytes.map_or(len, |current| current.max(len)));
            }
        }
    }

    if !truncated {
        stats.file_count = Some(files_seen);
        stats.total_bytes = Some(total_bytes);
    }
    stats.min_file_bytes = min_bytes;
    stats.max_file_bytes = max_bytes;
    stats
}

// Report configured terms only. Resolving paths could touch provider files.
fn configured_terms(key: &str) -> Option<usize> {
    match dotenvy::var(key) {
        Ok(value) => Some(
            value
                .split([',', '\n'])
                .filter(|entry| !entry.trim().is_empty())
                .count(),
        ),
        Err(dotenvy::Error::EnvVar(std::env::VarError::NotPresent)) => Some(0),
        Err(_) => None,
    }
}

/// Render the preview from a checked-in swarm fixture source value.
#[must_use]
pub fn render_privacy_exposure_fixture(fixture_id: &str, source: Option<&Value>) -> Value {
    render_payload(fixture_id, "fixture", fixture_facts(source))
}

/// Inspect fixture labels and paths before including them in the preview.
fn redact_sample(raw: &str) -> String {
    crate::pages::redact::redact_swarm_text(raw)
}

fn classify_sample(raw: &str) -> &'static str {
    let lower = raw.to_ascii_lowercase();
    if raw.contains("BEGIN") && raw.contains("PRIVATE KEY") {
        "pem-private-key"
    } else if lower.contains("sk-ant-") {
        "anthropic-key"
    } else if lower.starts_with("sk-") || lower.contains(" sk-") {
        "openai-key"
    } else if lower.contains("ghp_") || lower.contains("github_pat_") {
        "github-token"
    } else if lower.contains("bearer ") {
        "bearer-token"
    } else if raw.contains("AKIA") || raw.contains("ASIA") {
        "aws-access-key"
    } else if raw.contains('@') && raw.contains('.') {
        "email"
    } else if raw.contains('=') {
        "env-assignment"
    } else {
        "secret-like-string"
    }
}

fn render_payload(fixture_id: &str, source_kind: &str, facts: ExposureFacts) -> Value {
    let live = source_kind == "live";
    let mirror_source = if !live {
        "fixture"
    } else if dotenvy::var("CASS_RAW_MIRROR").is_ok() {
        "CASS_RAW_MIRROR"
    } else {
        "default"
    };
    let observed =
        (source_kind == "fixture" && facts.fixture_problem.is_none()) || facts.live_enumeration;
    let provider_payloads = facts
        .providers
        .iter()
        .map(render_provider)
        .collect::<Vec<_>>();
    let risk_categories = risk_categories(&facts);
    let required_opt_ins = required_opt_ins(&facts);
    let summary = summarize(&facts, &risk_categories, &required_opt_ins, observed);
    let status = summary
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("partial");
    let exclude_paths_value = facts.configured_exclude_paths.map(Some).unwrap_or_else(|| {
        live.then(|| configured_terms("CASS_EXCLUDE_PATHS"))
            .flatten()
    });
    let exclude_workspaces_value = facts
        .configured_exclude_workspaces
        .map(Some)
        .unwrap_or_else(|| {
            live.then(|| configured_terms("CASS_EXCLUDE_WORKSPACES"))
                .flatten()
        });

    json!({
        "schema_version": SCHEMA_VERSION,
        "status": status,
        "_meta": {
            "generated_at": Utc::now().to_rfc3339(),
            "source": source_kind,
            "fixture_id": redact_sample(fixture_id),
            "contract": "read-only privacy exposure preview"
        },
        "summary": summary,
        "providers": provider_payloads,
        "exclusions": {
            "agent_policy": if facts.live_enumeration {
                "metadata-only"
            } else if observed {
                "fixture"
            } else {
                "not-read"
            },
            "CASS_EXCLUDE_PATHS": live.then_some(exclude_paths_value),
            "CASS_EXCLUDE_WORKSPACES": live.then_some(exclude_workspaces_value),
            "excluded_agents": observed.then_some(&facts.excluded_agents),
            "policy": "Future exclusions can leave archived conversations and earlier raw captures intact."
        },
        "raw_mirror": {
            "default_enabled": true,
            "policy_source": mirror_source,
            "enabled": facts.raw_mirror_enabled,
            "manifest_count": facts.raw_mirror_manifest_count,
            "stored_bytes": facts.raw_mirror_storage_bytes,
            "policy": "Eligible sources can be copied verbatim during indexing. Turning capture off leaves existing copies intact."
        },
        "exports": {
            "html_export_privacy_tier": facts.html_export_tier,
            "chatgpt_encrypted_present": observed.then_some(facts.encrypted_export_present),
            "support_capsule_requested": facts.support_capsule_requested,
            "repro_capsule_requested": facts.repro_capsule_requested,
            "source_mirror_capture_requested": facts.source_mirror_requested,
            "policy": "Review archived content before sharing. This preview does not inspect exports."
        },
        "risk_categories": risk_categories,
        "required_opt_ins": required_opt_ins,
        "live_enumeration": {
            "performed": facts.live_enumeration,
            "note": if facts.live_enumeration {
                "live provider enumeration performed without scanning file contents"
            } else {
                "No providers were inspected. Fixture counts describe only the supplied fixture."
            }
        },
        "mutation_contract": {
            "read_only": true,
            "schedules_work": false,
            "apply_mode": false,
            "mutates_files": false,
            "mutates_db": false,
            "runs_builds": false,
            "touches_network": false,
            "reads_file_contents": false
        },
        "privacy": {
            "contains_session_content": false,
            "contains_raw_secrets": false,
            "contains_raw_paths": false,
            "redaction_applied": true,
            "redaction_policy": "ingestion-secret + strict-swarm-evidence",
            "sampling_is_opt_in": true
        },
        "guided_workflow": {
            "surface": "cass swarm privacy-preview --json",
            "list_exclusions_argv": ["cass", "sources", "agents", "list", "--json"],
            "bead_id": "coding_agent_session_search-guided-ops-repro-trust-5u82n.5",
            "apply_mode_available": false,
            "next_step": summary.get("recommended_action").cloned().unwrap_or_else(|| json!("review-exposure"))
        }
    })
}

fn render_provider(provider: &ProviderExposure) -> Value {
    json!({
        "name": provider.name,
        "source_class": provider.source_class,
        "enabled": provider.enabled,
        "roots_redacted": provider.roots_redacted,
        "file_count": provider.file_count,
        "size_range_bytes": {
            "total": provider.total_bytes,
            "min_file": provider.min_file_bytes,
            "max_file": provider.max_file_bytes
        },
        "symlink_count": provider.symlink_count,
        "unreadable_count": provider.unreadable_count,
        "secret_sample_count": provider.secret_sample_count,
        "redacted_samples": provider.redacted_samples.iter().map(|sample| json!({
            "kind": sample.kind,
            // Preserve the guided-ops email marker without echoing any
            // surrounding text that a pattern-based replacement might miss.
            "redacted": if sample.kind == "email" { "[EMAIL_REDACTED]" } else { "[REDACTED]" },
            "original_len": sample.original_len
        })).collect::<Vec<_>>(),
        "flags": provider_flags(provider)
    })
}

fn provider_flags(provider: &ProviderExposure) -> Vec<&'static str> {
    let mut flags = Vec::new();
    if !provider.enabled {
        flags.push("disabled");
    }
    if provider.secret_sample_count > 0 {
        flags.push("secrets-detected");
    }
    if provider.unreadable_count > 0 {
        flags.push("unreadable-paths");
    }
    if provider.symlink_count > 0 {
        flags.push("symlinks-present");
    }
    if provider.file_count.is_none() {
        flags.push("counts-unknown");
    }
    flags
}

fn risk_categories(facts: &ExposureFacts) -> Vec<Value> {
    let mut categories = Vec::new();

    let secret_total: u64 = facts
        .providers
        .iter()
        .map(|provider| provider.secret_sample_count)
        .fold(0, u64::saturating_add);
    if secret_total > 0 {
        categories.push(json!({
            "category": "secrets-detected",
            "severity": "high",
            "count": secret_total,
            "mitigation": "redaction-applied-automatically",
            "blocking": false
        }));
    }

    let unreadable_total: u64 = facts
        .providers
        .iter()
        .map(|provider| provider.unreadable_count)
        .fold(0, u64::saturating_add);
    if unreadable_total > 0 {
        categories.push(json!({
            "category": "unreadable-paths",
            "severity": "review",
            "count": unreadable_total,
            "mitigation": "skipped-during-read",
            "blocking": false
        }));
    }

    let symlink_total: u64 = facts
        .providers
        .iter()
        .map(|provider| provider.symlink_count)
        .fold(0, u64::saturating_add);
    if symlink_total > 0 {
        categories.push(json!({
            "category": "symlinks-present",
            "severity": "review",
            "count": symlink_total,
            "mitigation": "not-followed-outside-provider-root",
            "blocking": false
        }));
    }

    if facts.encrypted_export_present {
        categories.push(json!({
            "category": "encrypted-export-present",
            "severity": "opt-in",
            "count": 1,
            "mitigation": "decryption-requires-opt-in",
            "blocking": false
        }));
    }

    if facts.source_mirror_requested {
        categories.push(json!({
            "category": "source-mirror-capture-requested",
            "severity": "opt-in",
            "count": 1,
            "mitigation": "review-raw-capture-policy",
            "blocking": false
        }));
    }

    if facts.raw_mirror_enabled == Some(true) {
        categories.push(json!({
            "category": "raw-mirror-enabled",
            "severity": "info",
            "count": facts.raw_mirror_manifest_count,
            "mitigation": "stored-locally-treat-as-sensitive",
            "blocking": false
        }));
    }

    if facts.fixture_problem.is_some() {
        categories.push(json!({
            "category": "incomplete-input",
            "severity": "review",
            "count": 1,
            "mitigation": "fall-back-to-policy-only-preview",
            "blocking": false
        }));
    }

    categories
}

fn required_opt_ins(facts: &ExposureFacts) -> Vec<Value> {
    OPT_IN_MODES
        .iter()
        .map(|(mode, severity, reason)| {
            let (requested, argv) = match *mode {
                "archive-secret-scan" => {
                    (false, Some(["cass", "pages", "--scan-secrets", "--json"]))
                }
                "decrypt-export" => (facts.encrypted_export_present, None),
                "support-capsule" => (facts.support_capsule_requested, None),
                "repro-capsule" => (facts.repro_capsule_requested, None),
                "source-mirror-capture" => (facts.source_mirror_requested, None),
                _ => (false, None),
            };
            json!({
                "mode": mode,
                "argv": argv,
                "severity": severity,
                "default_state": if *mode == "source-mirror-capture" { "on-for-eligible-sources" } else { "off" },
                "currently_requested": requested,
                "reason": reason
            })
        })
        .collect()
}

fn summarize(
    facts: &ExposureFacts,
    risk_categories: &[Value],
    required_opt_ins: &[Value],
    observed: bool,
) -> Value {
    let provider_count = facts.providers.len();
    let enabled_count = facts
        .providers
        .iter()
        .filter(|provider| provider.enabled)
        .count();
    let secret_total: u64 = facts
        .providers
        .iter()
        .map(|provider| provider.secret_sample_count)
        .fold(0, u64::saturating_add);
    let high_risk_count = risk_categories
        .iter()
        .filter(|category| category.get("severity").and_then(Value::as_str) == Some("high"))
        .count();
    let review_count = risk_categories
        .iter()
        .filter(|category| category.get("severity").and_then(Value::as_str) == Some("review"))
        .count();
    let opt_in_pending = required_opt_ins
        .iter()
        .filter(|opt_in| opt_in.get("currently_requested").and_then(Value::as_bool) == Some(true))
        .count();

    let missing_counts = facts
        .providers
        .iter()
        .any(|p| p.enabled && p.file_count.is_none());
    let denied = facts.providers.iter().any(|p| p.unreadable_count > 0);
    let has_files = facts
        .providers
        .iter()
        .any(|p| p.file_count.unwrap_or(0) > 0);
    let coverage = if !observed {
        "policy-only"
    } else if denied && !has_files {
        "denied"
    } else if denied || missing_counts {
        "limited"
    } else if has_files || secret_total > 0 {
        "observed"
    } else {
        "observed-empty"
    };
    let readiness = if !observed {
        "unknown"
    } else if opt_in_pending > 0 {
        "opt-in-required"
    } else if high_risk_count > 0 || review_count > 0 || missing_counts {
        "review-required"
    } else {
        "ready"
    };
    let status = if !observed || missing_counts || coverage == "denied" {
        "partial"
    } else if high_risk_count > 0 || review_count > 0 || opt_in_pending > 0 {
        "warning"
    } else {
        "ok"
    };
    let recommended_action = if opt_in_pending > 0 {
        "confirm-required-opt-ins"
    } else if secret_total > 0 {
        "review-redacted-secret-samples"
    } else if review_count > 0 || missing_counts {
        "review-flagged-providers"
    } else if provider_count == 0 {
        "supply-fixture-or-enable-scan"
    } else {
        "proceed-with-redaction"
    };

    json!({
        "status": status,
        "readiness": readiness,
        "coverage": coverage,
        "provider_count": observed.then_some(provider_count),
        "enabled_provider_count": observed.then_some(enabled_count),
        "excluded_agent_count": observed.then_some(facts.excluded_agents.len()),
        "secret_sample_count": observed.then_some(secret_total),
        "high_risk_count": high_risk_count,
        "review_count": review_count,
        "opt_in_pending_count": opt_in_pending,
        "recommended_action": recommended_action
    })
}

fn live_facts() -> ExposureFacts {
    ExposureFacts {
        fixture_problem: None,
        live_enumeration: false,
        providers: Vec::new(),
        excluded_agents: Vec::new(),
        configured_exclude_paths: None,
        configured_exclude_workspaces: None,
        raw_mirror_enabled: None,
        raw_mirror_manifest_count: None,
        raw_mirror_storage_bytes: None,
        encrypted_export_present: false,
        html_export_tier: "redacted".to_string(),
        support_capsule_requested: false,
        repro_capsule_requested: false,
        source_mirror_requested: false,
    }
}

fn fixture_facts(source: Option<&Value>) -> ExposureFacts {
    let Some(source) = source else {
        return ExposureFacts {
            fixture_problem: Some("privacy_exposure fixture source is missing".to_string()),
            ..live_facts()
        };
    };

    let providers = source
        .get("providers")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(parse_provider).collect::<Vec<_>>())
        .unwrap_or_default();

    let excluded_agents = source
        .get("excluded_agents")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                // Agent names are not sensitive, but redact defensively in case
                // an operator mislabels a path as an agent name.
                .map(redact_sample)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    ExposureFacts {
        fixture_problem: (!source.get("providers").is_some_and(Value::is_array))
            .then(|| "missing provider observations".into()),
        live_enumeration: false,
        providers,
        excluded_agents,
        configured_exclude_paths: None,
        configured_exclude_workspaces: None,
        raw_mirror_enabled: value_bool(source, &["raw_mirror", "enabled"]),
        raw_mirror_manifest_count: value_u64(source, &["raw_mirror", "manifest_count"]),
        raw_mirror_storage_bytes: value_u64(source, &["raw_mirror", "total_storage_bytes"]),
        encrypted_export_present: value_bool(source, &["exports", "chatgpt_encrypted_present"])
            .unwrap_or(false),
        html_export_tier: value_str(source, &["exports", "html_export_tier"])
            .map(redact_sample)
            .unwrap_or_else(|| "redacted".into()),
        support_capsule_requested: value_bool(source, &["support_capsule", "requested"])
            .unwrap_or(false),
        repro_capsule_requested: value_bool(source, &["repro_capsule", "requested"])
            .unwrap_or(false),
        source_mirror_requested: value_bool(source, &["source_mirror_capture", "requested"])
            .unwrap_or(false),
    }
}

fn parse_provider(value: &Value) -> ProviderExposure {
    let roots_redacted = value
        .get("roots")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(redact_sample)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let raw_samples = value
        .get("secret_samples")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    let secret_sample_count = value_u64(value, &["secret_sample_count"])
        .unwrap_or_default()
        .max(raw_samples.len() as u64);
    let redacted_samples = raw_samples
        .iter()
        .map(|raw| RedactedSample {
            kind: classify_sample(raw),
            original_len: raw.chars().count() as u64,
        })
        .collect::<Vec<_>>();

    ProviderExposure {
        name: value
            .get("name")
            .and_then(Value::as_str)
            .map(redact_sample)
            .unwrap_or_else(|| "unknown".into()),
        source_class: value
            .get("source_class")
            .and_then(Value::as_str)
            .map(redact_sample)
            .unwrap_or_else(|| "unspecified".into()),
        enabled: value
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        roots_redacted,
        file_count: value_u64(value, &["file_count"]),
        total_bytes: value_u64(value, &["total_bytes"]),
        min_file_bytes: value_u64(value, &["min_file_bytes"]),
        max_file_bytes: value_u64(value, &["max_file_bytes"]),
        symlink_count: value_u64(value, &["symlink_count"]).unwrap_or(0),
        unreadable_count: value_u64(value, &["unreadable_count"]).unwrap_or(0),
        secret_sample_count,
        redacted_samples,
    }
}

fn value_u64(value: &Value, path: &[&str]) -> Option<u64> {
    get_value(value, path).and_then(Value::as_u64)
}

fn value_bool(value: &Value, path: &[&str]) -> Option<bool> {
    get_value(value, path).and_then(Value::as_bool)
}

fn value_str<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    get_value(value, path).and_then(Value::as_str)
}

fn get_value<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    Some(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_no_raw_leaks(value: &Value) {
        let text = serde_json::to_string(value).expect("serialize");
        for needle in [
            "/home/",
            "/Users/",
            "/data/projects/",
            "sk-ant-",
            "ghp_",
            "AKIA",
            "alice@example.com",
            "BEGIN RSA PRIVATE KEY",
            "Bearer abcd",
            "TOKEN=supersecret",
        ] {
            assert!(
                !text.contains(needle),
                "privacy preview leaked forbidden text: {needle}"
            );
        }
    }

    fn risky_source() -> Value {
        // Preserve a realistic runtime token shape for redaction/classification
        // coverage without storing a contiguous key-shaped literal that static
        // secret scanners can mistake for a live credential.
        let synthetic_anthropic_key =
            ["sk-ant-", "api03-", "AAAABBBBCCCCDDDDEEEEFFFFGGGG"].concat();
        json!({
            "providers": [
                {
                    "name": "claude-code",
                    "source_class": "local-agent-history",
                    "enabled": true,
                    "roots": ["/home/ubuntu/.claude/projects"],
                    "file_count": 1280,
                    "total_bytes": 524288000u64,
                    "min_file_bytes": 128,
                    "max_file_bytes": 8388608u64,
                    "symlink_count": 2,
                    "unreadable_count": 1,
                    "secret_samples": [
                        synthetic_anthropic_key,
                        "contact alice@example.com for access",
                        "TOKEN=supersecretvalue123456",
                        "-----BEGIN RSA PRIVATE KEY-----abcdef"
                    ]
                }
            ],
            "excluded_agents": ["aider", "cursor"],
            "raw_mirror": {"enabled": true, "manifest_count": 42, "total_storage_bytes": 104857600u64},
            "exports": {"chatgpt_encrypted_present": true, "html_export_tier": "redacted"},
            "support_capsule": {"requested": true},
            "source_mirror_capture": {"requested": true}
        })
    }

    #[test]
    fn redacts_all_secret_samples_and_paths() {
        let output = render_privacy_exposure_fixture("privacy-risky", Some(&risky_source()));
        assert_no_raw_leaks(&output);
    }

    #[test]
    fn flags_secrets_and_requires_opt_in() {
        let output = render_privacy_exposure_fixture("privacy-risky", Some(&risky_source()));
        assert_eq!(output["status"], json!("warning"));
        assert_eq!(output["summary"]["readiness"], json!("opt-in-required"));
        assert_eq!(output["summary"]["secret_sample_count"], json!(4));
        // Encrypted export and source-mirror capture must be requested opt-ins.
        let pending = output["required_opt_ins"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|opt_in| opt_in["currently_requested"] == json!(true))
            .count();
        assert!(pending >= 2, "expected at least two pending opt-ins");
    }

    #[test]
    fn redacted_samples_classify_kinds() {
        let output = render_privacy_exposure_fixture("privacy-risky", Some(&risky_source()));
        let samples = output["providers"][0]["redacted_samples"]
            .as_array()
            .unwrap();
        let kinds: Vec<&str> = samples
            .iter()
            .map(|sample| sample["kind"].as_str().unwrap())
            .collect();
        assert!(kinds.contains(&"anthropic-key"));
        assert!(kinds.contains(&"email"));
        assert!(kinds.contains(&"pem-private-key"));
        // Every redacted sample must differ from a raw secret marker.
        for sample in samples {
            let redacted = sample["redacted"].as_str().unwrap();
            if sample["kind"] == "email" {
                assert_eq!(redacted, "[EMAIL_REDACTED]");
            }
            assert!(!redacted.contains("sk-ant-"));
            assert!(!redacted.contains("alice@example.com"));
        }
    }

    #[test]
    fn fixture_withholds_opaque_values_and_never_undercounts_supplied_samples() {
        let path = "/home/alice/hiddenlabel";
        let mut source = json!({
            "providers": [{
                "name": path, "source_class": path, "file_count": 1,
                "secret_sample_count": 0, "secret_samples": ["opaqueplum"]
            }],
            "exports": {"html_export_tier": path}
        });
        let output = render_privacy_exposure_fixture(path, Some(&source));
        let rendered = output.to_string();
        assert!(!rendered.contains("opaqueplum"));
        assert!(!rendered.contains(path));
        let sample = &output["providers"][0]["redacted_samples"][0];
        assert_eq!(sample["redacted"], "[REDACTED]");
        assert_eq!(sample["original_len"], 10);
        assert_eq!(output["summary"]["secret_sample_count"], 1);
        assert_eq!(output["summary"]["readiness"], "review-required");

        source["providers"][0]["secret_sample_count"] = json!(u64::MAX);
        source["providers"].as_array_mut().unwrap().push(json!({
            "file_count": 1, "secret_sample_count": 1
        }));
        let output = render_privacy_exposure_fixture("overflow", Some(&source));
        assert_eq!(output["summary"]["secret_sample_count"], u64::MAX);
    }

    #[test]
    fn missing_source_is_partial_not_panic() {
        let output = render_privacy_exposure_fixture("privacy-empty", None);
        assert_eq!(output["status"], json!("partial"));
        assert_eq!(output["mutation_contract"]["read_only"], json!(true));
        assert_eq!(output["privacy"]["redaction_applied"], json!(true));
    }

    #[test]
    fn coverage_distinguishes_empty_denied_limited_and_observed_providers() {
        for (providers, coverage) in [
            (json!([]), "observed-empty"),
            (json!([{"file_count":0,"unreadable_count":1}]), "denied"),
            (json!([{"file_count":1,"unreadable_count":1}]), "limited"),
            (json!([{}]), "limited"),
            (json!([{"file_count":1}]), "observed"),
        ] {
            let source = json!({"providers": providers});
            let output = render_privacy_exposure_fixture("coverage", Some(&source));
            assert_eq!(output["summary"]["coverage"], coverage);
            if matches!(coverage, "limited" | "denied") {
                assert_ne!(output["summary"]["readiness"], "ready");
            }
        }
        let unknown = render_privacy_exposure_fixture("missing", Some(&json!({})));
        assert!(unknown["summary"]["provider_count"].is_null());
    }

    #[test]
    fn live_preview_is_policy_only_and_read_only() -> anyhow::Result<()> {
        use clap::Parser;

        let output = render_privacy_exposure_live();
        assert_eq!(output["status"], "partial");
        assert_eq!(output["summary"]["readiness"], "unknown");
        assert_eq!(output["summary"]["coverage"], "policy-only");
        for field in [
            "provider_count",
            "secret_sample_count",
            "excluded_agent_count",
        ] {
            assert!(output["summary"][field].is_null());
        }
        assert_eq!(
            output["raw_mirror"]["enabled"],
            crate::raw_mirror::capture_enabled()
        );
        assert!(output["raw_mirror"]["manifest_count"].is_null());
        let scan = &output["required_opt_ins"][0]["argv"];
        let list = &output["guided_workflow"]["list_exclusions_argv"];
        assert_eq!(scan, &json!(["cass", "pages", "--scan-secrets", "--json"]));
        for argv in [scan, list] {
            let args: Vec<String> = serde_json::from_value(argv.clone())?;
            crate::Cli::try_parse_from(args)?;
        }
        assert_eq!(output["live_enumeration"]["performed"], json!(false));
        assert_eq!(
            output["mutation_contract"]["reads_file_contents"],
            json!(false)
        );
        assert_eq!(
            output["summary"]["recommended_action"],
            json!("supply-fixture-or-enable-scan")
        );
        // The opt-in catalog is always present, even with no providers.
        assert_eq!(
            output["required_opt_ins"].as_array().unwrap().len(),
            OPT_IN_MODES.len()
        );
        Ok(())
    }

    #[test]
    fn opt_in_metadata_inventory_is_redacted_passive_by_default_and_never_reads_content()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let claude_dir = dir.path().join("users/alice/.claude/projects");
        let excluded_dir = dir.path().join("users/alice/.aider");
        let mirror_dir = dir.path().join("users/alice/raw-mirror");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(&excluded_dir)?;
        fs::create_dir_all(&mirror_dir)?;

        let secret_content =
            ["sk-ant-", "api03-", "SECRET_TRANSCRIPT_PAYLOAD_DO_NOT_READ"].concat();
        let transcript_path = claude_dir.join("session-1.jsonl");
        fs::write(
            &transcript_path,
            format!("{secret_content}\nalice@example.com\n"),
        )?;
        fs::write(excluded_dir.join("ignored.jsonl"), "TOKEN=supersecret")?;
        fs::write(mirror_dir.join("manifest-01.json"), b"{\"entries\":1}")?;

        // Default passive preview remains untouched and policy-only.
        let passive = render_privacy_exposure_live();
        assert_eq!(passive["summary"]["coverage"], "policy-only");
        assert_eq!(passive["live_enumeration"]["performed"], false);
        assert!(passive["summary"]["provider_count"].is_null());

        // Opt-in metadata-only inventory inspects only filesystem metadata.
        let scope = PrivacyInventoryScope {
            profile_roots: vec![
                PrivacyProfileRoot {
                    name: "claude-code".to_string(),
                    source_class: "local-agent-history".to_string(),
                    path: claude_dir.clone(),
                    enabled: true,
                },
                PrivacyProfileRoot {
                    name: "aider".to_string(),
                    source_class: "local-agent-history".to_string(),
                    path: excluded_dir.clone(),
                    enabled: true,
                },
            ],
            raw_mirror_dir: Some(mirror_dir),
            raw_mirror_enabled: Some(true),
            excluded_agents: vec!["aider".to_string()],
            exclude_paths_count: Some(2),
            exclude_workspaces_count: Some(1),
            ..PrivacyInventoryScope::default()
        };
        let inventory = render_privacy_exposure_live_with_inventory(&scope);
        assert_eq!(inventory["live_enumeration"]["performed"], true);
        assert_eq!(inventory["mutation_contract"]["reads_file_contents"], false);
        assert_eq!(inventory["privacy"]["contains_session_content"], false);
        assert_eq!(inventory["privacy"]["contains_raw_paths"], false);
        assert_eq!(inventory["summary"]["coverage"], "observed");
        assert_eq!(inventory["summary"]["provider_count"], 2);
        assert_eq!(inventory["summary"]["enabled_provider_count"], 1);
        assert_eq!(inventory["summary"]["excluded_agent_count"], 1);
        assert_eq!(inventory["exclusions"]["agent_policy"], "metadata-only");
        assert_eq!(inventory["exclusions"]["CASS_EXCLUDE_PATHS"], 2);
        assert_eq!(inventory["exclusions"]["CASS_EXCLUDE_WORKSPACES"], 1);
        assert_eq!(inventory["raw_mirror"]["enabled"], true);
        assert_eq!(inventory["raw_mirror"]["manifest_count"], 1);
        assert_eq!(inventory["raw_mirror"]["stored_bytes"], 13);

        let serialized = serde_json::to_string(&inventory)?;
        assert!(
            !serialized.contains("SECRET_TRANSCRIPT_PAYLOAD_DO_NOT_READ"),
            "metadata-only inventory must never read or emit file contents"
        );
        assert!(
            !serialized.contains(&claude_dir.display().to_string()),
            "raw filesystem path must be redacted"
        );
        assert_no_raw_leaks(&inventory);
        Ok(())
    }
}

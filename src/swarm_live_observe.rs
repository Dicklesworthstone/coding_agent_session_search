//! Shared bounded, read-only live observation layer for swarm workflow
//! analytics, workflow macros, and resource planning.
//!
//! Guarantees:
//! * Read-only: never opens a writable store, never reaps lock metadata,
//!   never creates directories/files, and never spawns subprocesses.
//! * Bounded: every file read is capped by `max_read_bytes`, every directory
//!   scan is entry-capped, and record extraction is capped by `max_records`.
//! * Independent freshness & availability: every observation source tracks
//!   its own status (`observed`, `measured_empty`, `missing`, `denied`,
//!   `stale`, `timed_out`, `unavailable`), freshness (`fresh`, `stale`,
//!   `unknown`), and unavailable fields. Missing, denied, stale, or
//!   timed-out sources retain `unknown` and never count as satisfied.
//! * Redacted: all emitted notes and record strings pass through
//!   `redact_swarm_text`; raw paths never leak in identifiers or diagnostics.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use serde_json::{Map, Value, json};

use crate::franken_sync::compat::{ConnectionExt, OpenFlags, RowExt, open_with_flags};
use crate::franken_sync::params;

/// Default lookback window in days.
pub const DEFAULT_OBSERVATION_WINDOW_DAYS: u64 = 30;
/// Default freshness TTL (24 hours in ms).
pub const DEFAULT_FRESHNESS_TTL_MS: u64 = 86_400_000;
/// Default bounded record limit for live workflow analytics.
pub const DEFAULT_MAX_OBSERVED_RECORDS: usize = 2048;
/// Hard ceiling on bounded records read during one live observation pass.
pub const HARD_MAX_OBSERVED_RECORDS: usize = 16_384;
/// Default bounded bytes per file read (1 MiB).
pub const DEFAULT_MAX_READ_BYTES: u64 = 1_048_576;
/// Hard ceiling on bytes per file read (4 MiB).
pub const HARD_MAX_READ_BYTES: u64 = 4_194_304;
/// Default cooperative probe budget in ms.
pub const DEFAULT_PROBE_BUDGET_MS: u64 = 2_000;

const MAX_DIR_ENTRIES: usize = 64;
const MAX_RECORD_FILES: usize = 32;
const DISK_HEADROOM_MIN_MB: u64 = 1024;

/// Configuration for a bounded read-only live observation pass.
#[derive(Debug, Clone)]
pub struct SwarmLiveObservationScope {
    pub data_dir: Option<PathBuf>,
    pub db_path: Option<PathBuf>,
    pub workspace: Option<PathBuf>,
    pub events_path: Option<PathBuf>,
    pub config_dir: Option<PathBuf>,
    pub window_days: u64,
    pub now_ms: Option<i64>,
    pub freshness_ttl_ms: u64,
    pub max_records: usize,
    pub max_read_bytes: u64,
    pub probe_budget_ms: u64,
    pub agent_filter: Option<String>,
    pub source_filter: Option<String>,
    pub workspace_filter: Option<String>,
    pub include_undated: bool,
}

impl Default for SwarmLiveObservationScope {
    fn default() -> Self {
        Self {
            data_dir: None,
            db_path: None,
            workspace: None,
            events_path: None,
            config_dir: None,
            window_days: DEFAULT_OBSERVATION_WINDOW_DAYS,
            now_ms: None,
            freshness_ttl_ms: DEFAULT_FRESHNESS_TTL_MS,
            max_records: DEFAULT_MAX_OBSERVED_RECORDS,
            max_read_bytes: DEFAULT_MAX_READ_BYTES,
            probe_budget_ms: DEFAULT_PROBE_BUDGET_MS,
            agent_filter: None,
            source_filter: None,
            workspace_filter: None,
            include_undated: true,
        }
    }
}

/// Independent status & freshness report for one observed source.
#[derive(Debug, Clone)]
pub struct ObservedSourceReport {
    pub status: &'static str,
    pub freshness: &'static str,
    pub observed_at_ms: i64,
    pub source_mtime_ms: Option<i64>,
    pub age_ms: Option<u64>,
    pub bytes_read: u64,
    pub truncated: bool,
    pub unavailable_fields: Vec<&'static str>,
    pub note: Option<String>,
}

impl ObservedSourceReport {
    fn timed_out(now_ms: i64, fields: Vec<&'static str>) -> Self {
        Self {
            status: "timed_out",
            freshness: "unknown",
            observed_at_ms: now_ms,
            source_mtime_ms: None,
            age_ms: None,
            bytes_read: 0,
            truncated: false,
            unavailable_fields: fields,
            note: Some("probe budget exhausted before source completed".to_string()),
        }
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "status": self.status,
            "freshness": self.freshness,
            "observed_at_ms": self.observed_at_ms,
            "source_mtime_ms": self.source_mtime_ms,
            "age_ms": self.age_ms,
            "bytes_read": self.bytes_read,
            "truncated": self.truncated,
            "unavailable_fields": self.unavailable_fields,
            "note": self.note,
        })
    }
}

/// Normalized, redacted workflow record extracted from bounded live archives.
#[derive(Debug, Clone)]
pub struct ObservedWorkflowRecord {
    pub ts_ms: Option<i64>,
    pub agent: Option<String>,
    pub source: Option<String>,
    pub workspace: Option<String>,
    pub skill: Option<String>,
    pub command: Option<String>,
    pub proof_gate: Option<String>,
    pub file_area: Option<String>,
    pub outcome: String,
    pub duration_ms: Option<u64>,
}

/// Complete read-only observation snapshot shared across workflow analytics,
/// workflow macros, and resource planning.
#[derive(Debug, Clone)]
pub struct SwarmLiveObservation {
    pub now_ms: i64,
    pub window_days: u64,
    pub include_undated: bool,
    pub max_records: usize,
    pub max_read_bytes: u64,
    pub agent_filter: Option<String>,
    pub source_filter: Option<String>,
    pub workspace_filter: Option<String>,

    // Observed archive & asset facts (None = unknown / unavailable).
    pub db_present: Option<bool>,
    pub db_size_mb: Option<u64>,
    pub message_count: Option<u64>,
    pub index_present: Option<bool>,
    pub active_rebuild: Option<bool>,
    pub semantic_model_installed: Option<bool>,
    pub sources_config_writable: Option<bool>,

    // Observed host facts (None = unknown / unavailable).
    pub cpu_count: Option<u64>,
    pub memory_total_mb: Option<u64>,
    pub memory_available_mb: Option<u64>,
    pub disk_available_mb: Option<u64>,
    pub build_pressure: String,

    // Observed bounded workflow records.
    pub workflow_records: Vec<ObservedWorkflowRecord>,

    // Independent source health & freshness reports.
    pub archive_db_source: ObservedSourceReport,
    pub lexical_index_source: ObservedSourceReport,
    pub maintenance_lock_source: ObservedSourceReport,
    pub semantic_model_source: ObservedSourceReport,
    pub host_resources_source: ObservedSourceReport,
    pub sources_config_source: ObservedSourceReport,
    pub workflow_records_source: ObservedSourceReport,
}

impl SwarmLiveObservation {
    /// Collect a bounded, strictly read-only live observation snapshot.
    #[must_use]
    pub fn collect(scope: &SwarmLiveObservationScope) -> Self {
        let started = Instant::now();
        let now_ms = scope
            .now_ms
            .unwrap_or_else(|| Utc::now().timestamp_millis());
        let window_days = scope.window_days.max(1);
        let max_records = scope.max_records.clamp(1, HARD_MAX_OBSERVED_RECORDS);
        let max_read_bytes = scope.max_read_bytes.clamp(1024, HARD_MAX_READ_BYTES);
        let budget = Duration::from_millis(scope.probe_budget_ms);
        let timed_out_now =
            |started: Instant| scope.probe_budget_ms == 0 || started.elapsed() >= budget;

        let data_dir = scope.data_dir.clone().unwrap_or_else(default_data_dir);
        let db_path = scope
            .db_path
            .clone()
            .unwrap_or_else(|| data_dir.join("agent_search.db"));
        let workspace = scope
            .workspace
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let config_dir = scope
            .config_dir
            .clone()
            .unwrap_or_else(|| data_dir.join("config"));

        // 1. Archive DB (pure read-only metadata + query_only message count).
        let (db_present, db_size_mb, message_count, archive_db_source) = if timed_out_now(started) {
            (
                None,
                None,
                None,
                ObservedSourceReport::timed_out(
                    now_ms,
                    vec!["db_present", "db_size_mb", "message_count"],
                ),
            )
        } else {
            probe_archive_db(&db_path, now_ms, scope.freshness_ttl_ms)
        };

        // 2. Lexical index (bounded read-only meta.json check).
        let (index_present, lexical_index_source) = if timed_out_now(started) {
            (
                None,
                ObservedSourceReport::timed_out(now_ms, vec!["index_present"]),
            )
        } else {
            probe_lexical_index(&data_dir, now_ms, scope.freshness_ttl_ms, max_read_bytes)
        };

        // 3. Maintenance lock (pure read-only non-reaping probe).
        let (active_rebuild, maintenance_lock_source) = if timed_out_now(started) {
            (
                None,
                ObservedSourceReport::timed_out(now_ms, vec!["active_rebuild"]),
            )
        } else {
            probe_maintenance_lock(&data_dir, now_ms)
        };

        // 4. Semantic model installation (bounded passive filesystem check).
        let (semantic_model_installed, semantic_model_source) = if timed_out_now(started) {
            (
                None,
                ObservedSourceReport::timed_out(now_ms, vec!["semantic_model_installed"]),
            )
        } else {
            probe_semantic_model(&data_dir, now_ms, max_read_bytes)
        };

        // 5. Host resources (native zero-exec probes: parallelism, /proc, fs2).
        let (
            cpu_count,
            memory_total_mb,
            memory_available_mb,
            disk_available_mb,
            build_pressure,
            host_resources_source,
        ) = if timed_out_now(started) {
            (
                None,
                None,
                None,
                None,
                "unknown".to_string(),
                ObservedSourceReport::timed_out(
                    now_ms,
                    vec![
                        "cpu_count",
                        "memory_total_mb",
                        "memory_available_mb",
                        "disk_available_mb",
                        "build_pressure",
                    ],
                ),
            )
        } else {
            probe_host_resources(&data_dir, &workspace, now_ms)
        };

        // 6. Sources config writability (metadata-only, zero write opens).
        let (sources_config_writable, sources_config_source) = if timed_out_now(started) {
            (
                None,
                ObservedSourceReport::timed_out(now_ms, vec!["sources_config_writable"]),
            )
        } else {
            probe_sources_config(&config_dir, now_ms)
        };

        // 7. Workflow records (bounded, redacted JSON/JSONL read).
        let (workflow_records, workflow_records_source) = if timed_out_now(started) {
            (
                Vec::new(),
                ObservedSourceReport::timed_out(now_ms, vec!["records"]),
            )
        } else {
            probe_workflow_records(
                scope.events_path.as_deref(),
                &data_dir,
                &workspace,
                now_ms,
                scope.freshness_ttl_ms,
                max_records,
                max_read_bytes,
            )
        };

        Self {
            now_ms,
            window_days,
            include_undated: scope.include_undated,
            max_records,
            max_read_bytes,
            agent_filter: scope.agent_filter.clone(),
            source_filter: scope.source_filter.clone(),
            workspace_filter: scope.workspace_filter.clone(),
            db_present,
            db_size_mb,
            message_count,
            index_present,
            active_rebuild,
            semantic_model_installed,
            sources_config_writable,
            cpu_count,
            memory_total_mb,
            memory_available_mb,
            disk_available_mb,
            build_pressure,
            workflow_records,
            archive_db_source,
            lexical_index_source,
            maintenance_lock_source,
            semantic_model_source,
            host_resources_source,
            sources_config_source,
            workflow_records_source,
        }
    }

    /// Tri-state derived readiness of search assets:
    /// - `Some(false)` when any required dependency is observed false/blocked
    ///   (missing DB, missing lexical index, active rebuild, or absent model).
    /// - `Some(true)` only when all four dependencies are freshly observed ready.
    /// - `None` when none is observed false but at least one is unknown/unavailable.
    #[must_use]
    pub fn search_assets_ready(&self) -> Option<bool> {
        let deps = [
            self.db_present,
            self.index_present,
            self.active_rebuild.map(|active| !active),
            self.semantic_model_installed,
        ];
        if deps.contains(&Some(false)) {
            Some(false)
        } else if deps.iter().all(|dep| *dep == Some(true)) {
            Some(true)
        } else {
            None
        }
    }

    /// Tri-state disk headroom check (`>= 1024 MiB` free).
    #[must_use]
    pub fn disk_headroom_ok(&self) -> Option<bool> {
        self.disk_available_mb.map(|mb| mb >= DISK_HEADROOM_MIN_MB)
    }

    /// Build the shared tri-state preflight fact map (`Value::Bool` for
    /// observed true/false, `Value::Null` for unknown/unavailable).
    #[must_use]
    pub fn preflight_facts_value(&self) -> Value {
        let mut map = Map::new();
        let insert_opt = |map: &mut Map<String, Value>, key: &str, val: Option<bool>| {
            map.insert(key.to_string(), val.map_or(Value::Null, Value::Bool));
        };
        insert_opt(&mut map, "db_present", self.db_present);
        insert_opt(&mut map, "index_present", self.index_present);
        insert_opt(&mut map, "search_assets_ready", self.search_assets_ready());
        insert_opt(&mut map, "disk_headroom_ok", self.disk_headroom_ok());
        insert_opt(
            &mut map,
            "sources_config_writable",
            self.sources_config_writable,
        );
        insert_opt(
            &mut map,
            "semantic_model_installed",
            self.semantic_model_installed,
        );
        insert_opt(&mut map, "active_rebuild", self.active_rebuild);
        insert_opt(
            &mut map,
            "no_active_rebuild",
            self.active_rebuild.map(|active| !active),
        );
        // Facts not passively observable from an archive remain explicitly unknown (null).
        insert_opt(&mut map, "git_clean_or_known", None);
        insert_opt(&mut map, "ci_logs_available", None);
        insert_opt(&mut map, "version_bumped", None);
        insert_opt(&mut map, "session_selected", None);
        insert_opt(&mut map, "export_key_available", None);
        Value::Object(map)
    }

    /// Independent source & unavailable-field summary for all evaluators.
    #[must_use]
    pub fn observation_metadata_json(&self) -> Value {
        let sources = json!({
            "archive_db": self.archive_db_source.to_json(),
            "lexical_index": self.lexical_index_source.to_json(),
            "maintenance_lock": self.maintenance_lock_source.to_json(),
            "semantic_model": self.semantic_model_source.to_json(),
            "host_resources": self.host_resources_source.to_json(),
            "sources_config": self.sources_config_source.to_json(),
            "workflow_records": self.workflow_records_source.to_json(),
        });

        let all_reports = [
            ("archive_db", &self.archive_db_source),
            ("lexical_index", &self.lexical_index_source),
            ("maintenance_lock", &self.maintenance_lock_source),
            ("semantic_model", &self.semantic_model_source),
            ("host_resources", &self.host_resources_source),
            ("sources_config", &self.sources_config_source),
            ("workflow_records", &self.workflow_records_source),
        ];

        let mut unavailable_fields: Vec<String> = Vec::new();
        let mut stale_sources: Vec<&'static str> = Vec::new();
        let mut denied_sources: Vec<&'static str> = Vec::new();
        let mut timed_out_sources: Vec<&'static str> = Vec::new();
        let mut total_bytes_read: u64 = 0;
        let mut any_truncated = false;

        for (name, report) in all_reports {
            total_bytes_read = total_bytes_read.saturating_add(report.bytes_read);
            any_truncated |= report.truncated;
            if report.freshness == "stale" || report.status == "stale" {
                stale_sources.push(name);
            }
            if report.status == "denied" {
                denied_sources.push(name);
            }
            if report.status == "timed_out" {
                timed_out_sources.push(name);
            }
            for field in &report.unavailable_fields {
                unavailable_fields.push(format!("{name}.{field}"));
            }
        }

        let archive_state = match self.archive_db_source.status {
            "measured_empty" => "measured_empty",
            "observed" => "populated",
            other => other,
        };

        json!({
            "observed_at_ms": self.now_ms,
            "archive_state": archive_state,
            "workflow_records_state": self.workflow_records_source.status,
            "read_only": true,
            "subprocesses_executed": 0,
            "bytes_read_total": total_bytes_read,
            "max_read_bytes": self.max_read_bytes,
            "max_records": self.max_records,
            "truncated": any_truncated,
            "stale_sources": stale_sources,
            "denied_sources": denied_sources,
            "timed_out_sources": timed_out_sources,
            "unavailable_fields": unavailable_fields,
            "sources": sources,
        })
    }
}

fn default_data_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("CASS_DATA_DIR")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit);
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("coding-agent-search");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".local/share/coding-agent-search");
    }
    PathBuf::from(".cass-data")
}

fn mtime_ms(meta: &fs::Metadata) -> Option<i64> {
    let modified: SystemTime = meta.modified().ok()?;
    let dur = modified.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(dur.as_millis()).ok()
}

fn evaluate_freshness(
    source_mtime_ms: Option<i64>,
    now_ms: i64,
    ttl_ms: u64,
) -> (&'static str, Option<u64>) {
    match source_mtime_ms {
        Some(mtime) => {
            let age = u64::try_from(now_ms.saturating_sub(mtime).max(0)).unwrap_or(u64::MAX);
            if age > ttl_ms {
                ("stale", Some(age))
            } else {
                ("fresh", Some(age))
            }
        }
        None => ("unknown", None),
    }
}

fn probe_archive_db(
    db_path: &Path,
    now_ms: i64,
    freshness_ttl_ms: u64,
) -> (Option<bool>, Option<u64>, Option<u64>, ObservedSourceReport) {
    let meta = match fs::symlink_metadata(db_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return (
                Some(false),
                None,
                None,
                ObservedSourceReport {
                    status: "missing",
                    freshness: "unknown",
                    observed_at_ms: now_ms,
                    source_mtime_ms: None,
                    age_ms: None,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: vec!["db_size_mb", "message_count"],
                    note: Some("archive database not found".to_string()),
                },
            );
        }
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            return (
                None,
                None,
                None,
                ObservedSourceReport {
                    status: "denied",
                    freshness: "unknown",
                    observed_at_ms: now_ms,
                    source_mtime_ms: None,
                    age_ms: None,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: vec!["db_present", "db_size_mb", "message_count"],
                    note: Some("archive database permission denied".to_string()),
                },
            );
        }
        Err(_) => {
            return (
                None,
                None,
                None,
                ObservedSourceReport {
                    status: "unavailable",
                    freshness: "unknown",
                    observed_at_ms: now_ms,
                    source_mtime_ms: None,
                    age_ms: None,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: vec!["db_present", "db_size_mb", "message_count"],
                    note: Some("archive database metadata unavailable".to_string()),
                },
            );
        }
    };

    if !meta.file_type().is_file() {
        return (
            None,
            None,
            None,
            ObservedSourceReport {
                status: "unavailable",
                freshness: "unknown",
                observed_at_ms: now_ms,
                source_mtime_ms: mtime_ms(&meta),
                age_ms: None,
                bytes_read: 0,
                truncated: false,
                unavailable_fields: vec!["db_present", "db_size_mb", "message_count"],
                note: Some("archive database path is not a regular file".to_string()),
            },
        );
    }

    // Verify read permission passively before touching SQLite so chmod 000
    // is cleanly classified as `denied`.
    if let Err(err) = OpenOptions::new().read(true).open(db_path) {
        let status = if err.kind() == ErrorKind::PermissionDenied {
            "denied"
        } else {
            "unavailable"
        };
        return (
            None,
            None,
            None,
            ObservedSourceReport {
                status,
                freshness: "unknown",
                observed_at_ms: now_ms,
                source_mtime_ms: mtime_ms(&meta),
                age_ms: None,
                bytes_read: 0,
                truncated: false,
                unavailable_fields: vec!["db_present", "db_size_mb", "message_count"],
                note: Some(format!("archive database unreadable ({status})")),
            },
        );
    }

    let source_mtime = mtime_ms(&meta);
    let (freshness, age_ms) = evaluate_freshness(source_mtime, now_ms, freshness_ttl_ms);
    let size_bytes = meta.len();
    let db_size_mb = Some(if size_bytes == 0 {
        0
    } else {
        size_bytes.div_ceil(1_048_576)
    });

    if freshness == "stale" {
        return (
            None,
            db_size_mb,
            None,
            ObservedSourceReport {
                status: "stale",
                freshness: "stale",
                observed_at_ms: now_ms,
                source_mtime_ms: source_mtime,
                age_ms,
                bytes_read: 0,
                truncated: false,
                unavailable_fields: vec!["db_present", "message_count"],
                note: Some("archive database exceeds freshness window".to_string()),
            },
        );
    }

    // Read message count strictly read-only via FrankenSQLite compat API.
    let message_count = read_only_sqlite_message_count(db_path);
    match message_count {
        Ok(count) => {
            let status = if count == 0 {
                "measured_empty"
            } else {
                "observed"
            };
            (
                Some(true),
                db_size_mb,
                Some(count),
                ObservedSourceReport {
                    status,
                    freshness,
                    observed_at_ms: now_ms,
                    source_mtime_ms: source_mtime,
                    age_ms,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: Vec::new(),
                    note: None,
                },
            )
        }
        Err(reason) => (
            None,
            db_size_mb,
            None,
            ObservedSourceReport {
                status: "unavailable",
                freshness,
                observed_at_ms: now_ms,
                source_mtime_ms: source_mtime,
                age_ms,
                bytes_read: 0,
                truncated: false,
                unavailable_fields: vec!["db_present", "message_count"],
                note: Some(reason),
            },
        ),
    }
}

fn read_only_sqlite_message_count(db_path: &Path) -> Result<u64, String> {
    let path_str = db_path
        .to_str()
        .ok_or_else(|| "archive database path is not valid UTF-8".to_string())?;
    let conn = open_with_flags(path_str, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| "archive database could not be opened read-only".to_string())?;
    conn.execute("PRAGMA query_only = ON")
        .map_err(|_| "archive database rejected query_only mode".to_string())?;
    let counts = conn
        .query_map_collect("SELECT COUNT(*) FROM messages", params![], |row| {
            row.get_typed::<i64>(0)
        })
        .map_err(|_| "messages table missing or unreadable".to_string())?;
    let raw = counts.first().copied().unwrap_or(0);
    Ok(u64::try_from(raw.max(0)).unwrap_or(0))
}

fn probe_lexical_index(
    data_dir: &Path,
    now_ms: i64,
    freshness_ttl_ms: u64,
    max_read_bytes: u64,
) -> (Option<bool>, ObservedSourceReport) {
    let index_root = data_dir.join("index");
    let root_meta = match fs::symlink_metadata(&index_root) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return (
                Some(false),
                ObservedSourceReport {
                    status: "missing",
                    freshness: "unknown",
                    observed_at_ms: now_ms,
                    source_mtime_ms: None,
                    age_ms: None,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: Vec::new(),
                    note: Some("lexical index directory absent".to_string()),
                },
            );
        }
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            return (
                None,
                ObservedSourceReport {
                    status: "denied",
                    freshness: "unknown",
                    observed_at_ms: now_ms,
                    source_mtime_ms: None,
                    age_ms: None,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: vec!["index_present"],
                    note: Some("lexical index directory permission denied".to_string()),
                },
            );
        }
        Err(_) => {
            return (
                None,
                ObservedSourceReport {
                    status: "unavailable",
                    freshness: "unknown",
                    observed_at_ms: now_ms,
                    source_mtime_ms: None,
                    age_ms: None,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: vec!["index_present"],
                    note: Some("lexical index metadata unavailable".to_string()),
                },
            );
        }
    };

    if !root_meta.is_dir() {
        return (
            Some(false),
            ObservedSourceReport {
                status: "missing",
                freshness: "unknown",
                observed_at_ms: now_ms,
                source_mtime_ms: mtime_ms(&root_meta),
                age_ms: None,
                bytes_read: 0,
                truncated: false,
                unavailable_fields: Vec::new(),
                note: Some("lexical index path is not a directory".to_string()),
            },
        );
    }

    // Look for meta.json directly under index/ or one level down (e.g. index/v7/meta.json).
    let mut candidate_meta: Option<PathBuf> = None;
    let direct = index_root.join("meta.json");
    match fs::symlink_metadata(&direct) {
        Ok(m) if m.is_file() => candidate_meta = Some(direct),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            return (
                None,
                ObservedSourceReport {
                    status: "denied",
                    freshness: "unknown",
                    observed_at_ms: now_ms,
                    source_mtime_ms: None,
                    age_ms: None,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: vec!["index_present"],
                    note: Some("lexical index metadata permission denied".to_string()),
                },
            );
        }
        _ => {}
    }

    if candidate_meta.is_none() {
        let entries = match fs::read_dir(&index_root) {
            Ok(rd) => rd,
            Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                return (
                    None,
                    ObservedSourceReport {
                        status: "denied",
                        freshness: "unknown",
                        observed_at_ms: now_ms,
                        source_mtime_ms: mtime_ms(&root_meta),
                        age_ms: None,
                        bytes_read: 0,
                        truncated: false,
                        unavailable_fields: vec!["index_present"],
                        note: Some("lexical index directory unreadable".to_string()),
                    },
                );
            }
            Err(_) => {
                return (
                    None,
                    ObservedSourceReport {
                        status: "unavailable",
                        freshness: "unknown",
                        observed_at_ms: now_ms,
                        source_mtime_ms: mtime_ms(&root_meta),
                        age_ms: None,
                        bytes_read: 0,
                        truncated: false,
                        unavailable_fields: vec!["index_present"],
                        note: Some("lexical index directory read failed".to_string()),
                    },
                );
            }
        };

        let mut dirs: Vec<PathBuf> = entries
            .take(MAX_DIR_ENTRIES)
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs.into_iter().rev() {
            let nested = dir.join("meta.json");
            if fs::symlink_metadata(&nested).is_ok_and(|m| m.is_file()) {
                candidate_meta = Some(nested);
                break;
            }
        }
    }

    let Some(meta_path) = candidate_meta else {
        return (
            Some(false),
            ObservedSourceReport {
                status: "missing",
                freshness: "unknown",
                observed_at_ms: now_ms,
                source_mtime_ms: mtime_ms(&root_meta),
                age_ms: None,
                bytes_read: 0,
                truncated: false,
                unavailable_fields: Vec::new(),
                note: Some("lexical index meta.json absent".to_string()),
            },
        );
    };

    let meta = match fs::symlink_metadata(&meta_path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            return (
                None,
                ObservedSourceReport {
                    status: "denied",
                    freshness: "unknown",
                    observed_at_ms: now_ms,
                    source_mtime_ms: None,
                    age_ms: None,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: vec!["index_present"],
                    note: Some("lexical index meta.json permission denied".to_string()),
                },
            );
        }
        Err(_) => {
            return (
                None,
                ObservedSourceReport {
                    status: "unavailable",
                    freshness: "unknown",
                    observed_at_ms: now_ms,
                    source_mtime_ms: None,
                    age_ms: None,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: vec!["index_present"],
                    note: Some("lexical index meta.json unavailable".to_string()),
                },
            );
        }
    };

    let (raw, bytes_read, truncated) = match read_file_bounded(&meta_path, max_read_bytes) {
        Ok(result) => result,
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            return (
                None,
                ObservedSourceReport {
                    status: "denied",
                    freshness: "unknown",
                    observed_at_ms: now_ms,
                    source_mtime_ms: mtime_ms(&meta),
                    age_ms: None,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: vec!["index_present"],
                    note: Some("lexical index meta.json unreadable".to_string()),
                },
            );
        }
        Err(_) => {
            return (
                None,
                ObservedSourceReport {
                    status: "unavailable",
                    freshness: "unknown",
                    observed_at_ms: now_ms,
                    source_mtime_ms: mtime_ms(&meta),
                    age_ms: None,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: vec!["index_present"],
                    note: Some("lexical index meta.json read failed".to_string()),
                },
            );
        }
    };

    let valid_json = serde_json::from_str::<Value>(&raw)
        .ok()
        .is_some_and(|val| val.is_object());
    let source_mtime = mtime_ms(&meta);
    let (freshness, age_ms) = evaluate_freshness(source_mtime, now_ms, freshness_ttl_ms);

    if !valid_json {
        return (
            Some(false),
            ObservedSourceReport {
                status: "unavailable",
                freshness,
                observed_at_ms: now_ms,
                source_mtime_ms: source_mtime,
                age_ms,
                bytes_read,
                truncated,
                unavailable_fields: Vec::new(),
                note: Some("lexical index meta.json is invalid JSON".to_string()),
            },
        );
    }

    if freshness == "stale" {
        return (
            None,
            ObservedSourceReport {
                status: "stale",
                freshness: "stale",
                observed_at_ms: now_ms,
                source_mtime_ms: source_mtime,
                age_ms,
                bytes_read,
                truncated,
                unavailable_fields: vec!["index_present"],
                note: Some("lexical index metadata exceeds freshness window".to_string()),
            },
        );
    }

    (
        Some(true),
        ObservedSourceReport {
            status: "observed",
            freshness,
            observed_at_ms: now_ms,
            source_mtime_ms: source_mtime,
            age_ms,
            bytes_read,
            truncated,
            unavailable_fields: Vec::new(),
            note: None,
        },
    )
}

fn probe_maintenance_lock(data_dir: &Path, now_ms: i64) -> (Option<bool>, ObservedSourceReport) {
    let lock_path = crate::search::asset_state::index_run_lock_path(data_dir);
    match fs::symlink_metadata(&lock_path) {
        Err(err) if err.kind() == ErrorKind::NotFound => (
            Some(false),
            ObservedSourceReport {
                status: "observed",
                freshness: "fresh",
                observed_at_ms: now_ms,
                source_mtime_ms: None,
                age_ms: Some(0),
                bytes_read: 0,
                truncated: false,
                unavailable_fields: Vec::new(),
                note: None,
            },
        ),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => (
            None,
            ObservedSourceReport {
                status: "denied",
                freshness: "unknown",
                observed_at_ms: now_ms,
                source_mtime_ms: None,
                age_ms: None,
                bytes_read: 0,
                truncated: false,
                unavailable_fields: vec!["active_rebuild"],
                note: Some("maintenance lock permission denied".to_string()),
            },
        ),
        Err(_) => (
            None,
            ObservedSourceReport {
                status: "unavailable",
                freshness: "unknown",
                observed_at_ms: now_ms,
                source_mtime_ms: None,
                age_ms: None,
                bytes_read: 0,
                truncated: false,
                unavailable_fields: vec!["active_rebuild"],
                note: Some("maintenance lock metadata unavailable".to_string()),
            },
        ),
        Ok(meta) => {
            if let Err(err) = OpenOptions::new().read(true).open(&lock_path) {
                let status = if err.kind() == ErrorKind::PermissionDenied {
                    "denied"
                } else {
                    "unavailable"
                };
                return (
                    None,
                    ObservedSourceReport {
                        status,
                        freshness: "unknown",
                        observed_at_ms: now_ms,
                        source_mtime_ms: mtime_ms(&meta),
                        age_ms: None,
                        bytes_read: 0,
                        truncated: false,
                        unavailable_fields: vec!["active_rebuild"],
                        note: Some(format!("maintenance lock unreadable ({status})")),
                    },
                );
            }
            // Pure read-only maintenance probe (never reaps or truncates).
            let snapshot = crate::search::asset_state::read_search_maintenance_snapshot(data_dir);
            if snapshot.active {
                let rebuilding = snapshot.mode.is_none_or(|mode| mode.rebuild_active());
                (
                    Some(rebuilding),
                    ObservedSourceReport {
                        status: "observed",
                        freshness: "fresh",
                        observed_at_ms: now_ms,
                        source_mtime_ms: mtime_ms(&meta),
                        age_ms: mtime_ms(&meta)
                            .map(|m| u64::try_from(now_ms.saturating_sub(m).max(0)).unwrap_or(0)),
                        bytes_read: meta.len().min(64 * 1024),
                        truncated: false,
                        unavailable_fields: Vec::new(),
                        note: Some("active maintenance lock held".to_string()),
                    },
                )
            } else if meta.len() > 0 {
                // Non-empty unlocked lock file holds stale/orphaned metadata:
                // do not assume rebuild is inactive or mutate the lock file.
                (
                    None,
                    ObservedSourceReport {
                        status: "stale",
                        freshness: "stale",
                        observed_at_ms: now_ms,
                        source_mtime_ms: mtime_ms(&meta),
                        age_ms: mtime_ms(&meta)
                            .map(|m| u64::try_from(now_ms.saturating_sub(m).max(0)).unwrap_or(0)),
                        bytes_read: meta.len().min(64 * 1024),
                        truncated: false,
                        unavailable_fields: vec!["active_rebuild"],
                        note: Some("stale unlocked maintenance metadata present".to_string()),
                    },
                )
            } else {
                (
                    Some(false),
                    ObservedSourceReport {
                        status: "observed",
                        freshness: "fresh",
                        observed_at_ms: now_ms,
                        source_mtime_ms: mtime_ms(&meta),
                        age_ms: mtime_ms(&meta)
                            .map(|m| u64::try_from(now_ms.saturating_sub(m).max(0)).unwrap_or(0)),
                        bytes_read: 0,
                        truncated: false,
                        unavailable_fields: Vec::new(),
                        note: None,
                    },
                )
            }
        }
    }
}

fn probe_semantic_model(
    data_dir: &Path,
    now_ms: i64,
    max_read_bytes: u64,
) -> (Option<bool>, ObservedSourceReport) {
    let models_dir = data_dir.join("models");
    let meta = match fs::symlink_metadata(&models_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return (
                Some(false),
                ObservedSourceReport {
                    status: "observed",
                    freshness: "fresh",
                    observed_at_ms: now_ms,
                    source_mtime_ms: None,
                    age_ms: Some(0),
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: Vec::new(),
                    note: Some("semantic models directory absent".to_string()),
                },
            );
        }
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            return (
                None,
                ObservedSourceReport {
                    status: "denied",
                    freshness: "unknown",
                    observed_at_ms: now_ms,
                    source_mtime_ms: None,
                    age_ms: None,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: vec!["semantic_model_installed"],
                    note: Some("semantic models directory permission denied".to_string()),
                },
            );
        }
        Err(_) => {
            return (
                None,
                ObservedSourceReport {
                    status: "unavailable",
                    freshness: "unknown",
                    observed_at_ms: now_ms,
                    source_mtime_ms: None,
                    age_ms: None,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: vec!["semantic_model_installed"],
                    note: Some("semantic models directory metadata unavailable".to_string()),
                },
            );
        }
    };

    if !meta.is_dir() {
        return (
            Some(false),
            ObservedSourceReport {
                status: "observed",
                freshness: "fresh",
                observed_at_ms: now_ms,
                source_mtime_ms: mtime_ms(&meta),
                age_ms: Some(0),
                bytes_read: 0,
                truncated: false,
                unavailable_fields: Vec::new(),
                note: Some("semantic models path is not a directory".to_string()),
            },
        );
    }

    let mut found_model = false;
    let mut latest_mtime = mtime_ms(&meta);
    let mut truncated = false;
    let entries = match fs::read_dir(&models_dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            return (
                None,
                ObservedSourceReport {
                    status: "denied",
                    freshness: "unknown",
                    observed_at_ms: now_ms,
                    source_mtime_ms: latest_mtime,
                    age_ms: None,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: vec!["semantic_model_installed"],
                    note: Some("semantic models directory unreadable".to_string()),
                },
            );
        }
        Err(_) => {
            return (
                None,
                ObservedSourceReport {
                    status: "unavailable",
                    freshness: "unknown",
                    observed_at_ms: now_ms,
                    source_mtime_ms: latest_mtime,
                    age_ms: None,
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: vec!["semantic_model_installed"],
                    note: Some("semantic models directory scan failed".to_string()),
                },
            );
        }
    };

    for (idx, entry) in entries.enumerate() {
        if idx >= MAX_DIR_ENTRIES {
            truncated = true;
            break;
        }
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if is_nonempty_onnx_file(&path) {
            found_model = true;
            if let Ok(m) = fs::symlink_metadata(&path) {
                latest_mtime = latest_mtime.max(mtime_ms(&m));
            }
            break;
        }
        if path.is_dir()
            && let Ok(sub_entries) = fs::read_dir(&path)
        {
            for (sub_idx, sub) in sub_entries.enumerate() {
                if sub_idx >= MAX_DIR_ENTRIES {
                    truncated = true;
                    break;
                }
                let Ok(sub) = sub else { continue };
                let sub_path = sub.path();
                if is_nonempty_onnx_file(&sub_path) {
                    found_model = true;
                    if let Ok(m) = fs::symlink_metadata(&sub_path) {
                        latest_mtime = latest_mtime.max(mtime_ms(&m));
                    }
                    break;
                }
            }
            if found_model {
                break;
            }
        }
    }

    // Also inspect bounded semantic_manifest.json if present (never mutates).
    let mut bytes_read = 0u64;
    let manifest_path = data_dir.join("semantic_manifest.json");
    if let Ok((raw, read_len, was_trunc)) = read_file_bounded(&manifest_path, max_read_bytes) {
        bytes_read = bytes_read.saturating_add(read_len);
        truncated |= was_trunc;
        if !found_model
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && val
                .get("model_installed")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            found_model = true;
        }
    }

    (
        Some(found_model),
        ObservedSourceReport {
            status: "observed",
            freshness: "fresh",
            observed_at_ms: now_ms,
            source_mtime_ms: latest_mtime,
            age_ms: latest_mtime
                .map(|m| u64::try_from(now_ms.saturating_sub(m).max(0)).unwrap_or(0)),
            bytes_read,
            truncated,
            unavailable_fields: Vec::new(),
            note: if found_model {
                None
            } else {
                Some("no semantic model weights installed".to_string())
            },
        },
    )
}

fn is_nonempty_onnx_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("onnx"))
        && fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

fn probe_host_resources(
    data_dir: &Path,
    workspace: &Path,
    now_ms: i64,
) -> (
    Option<u64>,
    Option<u64>,
    Option<u64>,
    Option<u64>,
    String,
    ObservedSourceReport,
) {
    let cpu_count = thread::available_parallelism()
        .ok()
        .and_then(|count| u64::try_from(count.get()).ok());
    let (memory_total_mb, memory_available_mb, mem_bytes) = read_linux_memory_mb_bounded();
    let disk_available_mb = read_disk_available_mb_no_exec(data_dir, workspace);
    let (build_pressure, load_bytes) = read_build_pressure_bounded(cpu_count);

    let mut unavailable_fields = Vec::new();
    if cpu_count.is_none() {
        unavailable_fields.push("cpu_count");
    }
    if memory_total_mb.is_none() {
        unavailable_fields.push("memory_total_mb");
    }
    if memory_available_mb.is_none() {
        unavailable_fields.push("memory_available_mb");
    }
    if disk_available_mb.is_none() {
        unavailable_fields.push("disk_available_mb");
    }
    if build_pressure == "unknown" {
        unavailable_fields.push("build_pressure");
    }

    let status = if unavailable_fields.len() == 5 {
        "unavailable"
    } else {
        "observed"
    };

    (
        cpu_count,
        memory_total_mb,
        memory_available_mb,
        disk_available_mb,
        build_pressure,
        ObservedSourceReport {
            status,
            freshness: if status == "observed" {
                "fresh"
            } else {
                "unknown"
            },
            observed_at_ms: now_ms,
            source_mtime_ms: Some(now_ms),
            age_ms: Some(0),
            bytes_read: mem_bytes.saturating_add(load_bytes),
            truncated: false,
            unavailable_fields,
            note: None,
        },
    )
}

/// Native, zero-subprocess available disk space query via `fs2::available_space`.
pub(crate) fn read_disk_available_mb_no_exec(primary: &Path, fallback: &Path) -> Option<u64> {
    let probe = nearest_existing_ancestor(primary)
        .or_else(|| nearest_existing_ancestor(fallback))
        .or_else(|| std::env::current_dir().ok())?;
    let bytes = fs2::available_space(probe).ok()?;
    Some(bytes / 1_048_576)
}

fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut current = Some(path);
    while let Some(candidate) = current {
        if fs::symlink_metadata(candidate).is_ok() {
            return Some(candidate.to_path_buf());
        }
        current = candidate.parent();
    }
    None
}

fn read_linux_memory_mb_bounded() -> (Option<u64>, Option<u64>, u64) {
    let Ok((body, bytes_read, _)) = read_file_bounded(Path::new("/proc/meminfo"), 64 * 1024) else {
        return (None, None, 0);
    };
    let mut total = None;
    let mut available = None;
    for line in body.lines() {
        if let Some(value) = line.strip_prefix("MemTotal:") {
            total = parse_meminfo_mb(value);
        } else if let Some(value) = line.strip_prefix("MemAvailable:") {
            available = parse_meminfo_mb(value);
        }
    }
    (total, available, bytes_read)
}

fn parse_meminfo_mb(value: &str) -> Option<u64> {
    let kb = value.split_whitespace().next()?.parse::<u64>().ok()?;
    Some(kb / 1024)
}

fn read_build_pressure_bounded(cpu_count: Option<u64>) -> (String, u64) {
    let Some(cpus) = cpu_count.filter(|c| *c > 0) else {
        return ("unknown".to_string(), 0);
    };
    let Ok((body, bytes_read, _)) = read_file_bounded(Path::new("/proc/loadavg"), 1024) else {
        return ("unknown".to_string(), 0);
    };
    let Some(load1) = body
        .split_whitespace()
        .next()
        .and_then(|tok| tok.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
    else {
        return ("unknown".to_string(), bytes_read);
    };
    let ratio = load1 / (cpus as f64);
    let level = if ratio >= 0.85 {
        "high"
    } else if ratio >= 0.45 {
        "medium"
    } else {
        "low"
    };
    (level.to_string(), bytes_read)
}

fn probe_sources_config(config_dir: &Path, now_ms: i64) -> (Option<bool>, ObservedSourceReport) {
    let sources_file = config_dir.join("sources.toml");
    let target = if fs::symlink_metadata(&sources_file).is_ok() {
        &sources_file
    } else {
        config_dir
    };

    match fs::symlink_metadata(target) {
        Ok(meta) => {
            let writable = metadata_is_writable(&meta);
            (
                Some(writable),
                ObservedSourceReport {
                    status: "observed",
                    freshness: "fresh",
                    observed_at_ms: now_ms,
                    source_mtime_ms: mtime_ms(&meta),
                    age_ms: mtime_ms(&meta)
                        .map(|m| u64::try_from(now_ms.saturating_sub(m).max(0)).unwrap_or(0)),
                    bytes_read: 0,
                    truncated: false,
                    unavailable_fields: Vec::new(),
                    note: if writable {
                        None
                    } else {
                        Some("sources configuration path is read-only".to_string())
                    },
                },
            )
        }
        Err(err) if err.kind() == ErrorKind::NotFound => (
            Some(false),
            ObservedSourceReport {
                status: "missing",
                freshness: "unknown",
                observed_at_ms: now_ms,
                source_mtime_ms: None,
                age_ms: None,
                bytes_read: 0,
                truncated: false,
                unavailable_fields: Vec::new(),
                note: Some("sources configuration directory absent".to_string()),
            },
        ),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => (
            None,
            ObservedSourceReport {
                status: "denied",
                freshness: "unknown",
                observed_at_ms: now_ms,
                source_mtime_ms: None,
                age_ms: None,
                bytes_read: 0,
                truncated: false,
                unavailable_fields: vec!["sources_config_writable"],
                note: Some("sources configuration path permission denied".to_string()),
            },
        ),
        Err(_) => (
            None,
            ObservedSourceReport {
                status: "unavailable",
                freshness: "unknown",
                observed_at_ms: now_ms,
                source_mtime_ms: None,
                age_ms: None,
                bytes_read: 0,
                truncated: false,
                unavailable_fields: vec!["sources_config_writable"],
                note: Some("sources configuration metadata unavailable".to_string()),
            },
        ),
    }
}

fn metadata_is_writable(meta: &fs::Metadata) -> bool {
    if meta.permissions().readonly() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o222) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn probe_workflow_records(
    explicit_path: Option<&Path>,
    data_dir: &Path,
    workspace: &Path,
    now_ms: i64,
    freshness_ttl_ms: u64,
    max_records: usize,
    max_read_bytes: u64,
) -> (Vec<ObservedWorkflowRecord>, ObservedSourceReport) {
    let mut candidate_files: Vec<PathBuf> = Vec::new();
    let mut truncated = false;

    if let Some(explicit) = explicit_path {
        match fs::symlink_metadata(explicit) {
            Ok(meta) if meta.is_file() => candidate_files.push(explicit.to_path_buf()),
            Ok(meta) if meta.is_dir() => match fs::read_dir(explicit) {
                Ok(rd) => {
                    let mut paths: Vec<PathBuf> = rd
                        .take(MAX_DIR_ENTRIES)
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| is_json_or_jsonl(p))
                        .collect();
                    paths.sort();
                    if paths.len() > MAX_RECORD_FILES {
                        paths.truncate(MAX_RECORD_FILES);
                        truncated = true;
                    }
                    candidate_files.extend(paths);
                }
                Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                    return (
                        Vec::new(),
                        ObservedSourceReport {
                            status: "denied",
                            freshness: "unknown",
                            observed_at_ms: now_ms,
                            source_mtime_ms: mtime_ms(&meta),
                            age_ms: None,
                            bytes_read: 0,
                            truncated: false,
                            unavailable_fields: vec!["records"],
                            note: Some("workflow records directory permission denied".to_string()),
                        },
                    );
                }
                Err(_) => {
                    return (
                        Vec::new(),
                        ObservedSourceReport {
                            status: "unavailable",
                            freshness: "unknown",
                            observed_at_ms: now_ms,
                            source_mtime_ms: mtime_ms(&meta),
                            age_ms: None,
                            bytes_read: 0,
                            truncated: false,
                            unavailable_fields: vec!["records"],
                            note: Some("workflow records directory unreadable".to_string()),
                        },
                    );
                }
            },
            Ok(_) => {
                return (
                    Vec::new(),
                    ObservedSourceReport {
                        status: "unavailable",
                        freshness: "unknown",
                        observed_at_ms: now_ms,
                        source_mtime_ms: None,
                        age_ms: None,
                        bytes_read: 0,
                        truncated: false,
                        unavailable_fields: vec!["records"],
                        note: Some(
                            "workflow records path is neither file nor directory".to_string(),
                        ),
                    },
                );
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return (
                    Vec::new(),
                    ObservedSourceReport {
                        status: "missing",
                        freshness: "unknown",
                        observed_at_ms: now_ms,
                        source_mtime_ms: None,
                        age_ms: None,
                        bytes_read: 0,
                        truncated: false,
                        unavailable_fields: vec!["records"],
                        note: Some("selected workflow records source not found".to_string()),
                    },
                );
            }
            Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                return (
                    Vec::new(),
                    ObservedSourceReport {
                        status: "denied",
                        freshness: "unknown",
                        observed_at_ms: now_ms,
                        source_mtime_ms: None,
                        age_ms: None,
                        bytes_read: 0,
                        truncated: false,
                        unavailable_fields: vec!["records"],
                        note: Some(
                            "selected workflow records source permission denied".to_string(),
                        ),
                    },
                );
            }
            Err(_) => {
                return (
                    Vec::new(),
                    ObservedSourceReport {
                        status: "unavailable",
                        freshness: "unknown",
                        observed_at_ms: now_ms,
                        source_mtime_ms: None,
                        age_ms: None,
                        bytes_read: 0,
                        truncated: false,
                        unavailable_fields: vec!["records"],
                        note: Some("selected workflow records source unavailable".to_string()),
                    },
                );
            }
        }
    } else {
        for path in [
            data_dir.join("workflow_events.jsonl"),
            data_dir.join("workflow_events.json"),
            workspace.join(".cass/workflow_events.jsonl"),
            workspace.join(".cass/proofs/proof-manifest.jsonl"),
        ] {
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_file() => candidate_files.push(path),
                Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                    return (
                        Vec::new(),
                        ObservedSourceReport {
                            status: "denied",
                            freshness: "unknown",
                            observed_at_ms: now_ms,
                            source_mtime_ms: None,
                            age_ms: None,
                            bytes_read: 0,
                            truncated: false,
                            unavailable_fields: vec!["records"],
                            note: Some("workflow records file permission denied".to_string()),
                        },
                    );
                }
                _ => {}
            }
        }
    }

    if candidate_files.is_empty() {
        return (
            Vec::new(),
            ObservedSourceReport {
                status: "missing",
                freshness: "unknown",
                observed_at_ms: now_ms,
                source_mtime_ms: None,
                age_ms: None,
                bytes_read: 0,
                truncated,
                unavailable_fields: Vec::new(),
                note: Some("no workflow event log present in scope".to_string()),
            },
        );
    }

    let mut records: Vec<ObservedWorkflowRecord> = Vec::new();
    let mut total_bytes_read: u64 = 0;
    let mut newest_mtime: Option<i64> = None;

    for path in &candidate_files {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                return (
                    Vec::new(),
                    ObservedSourceReport {
                        status: "denied",
                        freshness: "unknown",
                        observed_at_ms: now_ms,
                        source_mtime_ms: newest_mtime,
                        age_ms: None,
                        bytes_read: total_bytes_read,
                        truncated,
                        unavailable_fields: vec!["records"],
                        note: Some("workflow records file permission denied".to_string()),
                    },
                );
            }
            Err(_) => continue,
        };
        if let Some(m) = mtime_ms(&meta) {
            newest_mtime = Some(newest_mtime.map_or(m, |cur| cur.max(m)));
        }

        let remaining_bytes = max_read_bytes.saturating_sub(total_bytes_read);
        if remaining_bytes == 0 {
            truncated = true;
            break;
        }
        let (raw, read_bytes, file_truncated) = match read_file_bounded(path, remaining_bytes) {
            Ok(res) => res,
            Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                return (
                    Vec::new(),
                    ObservedSourceReport {
                        status: "denied",
                        freshness: "unknown",
                        observed_at_ms: now_ms,
                        source_mtime_ms: newest_mtime,
                        age_ms: None,
                        bytes_read: total_bytes_read,
                        truncated,
                        unavailable_fields: vec!["records"],
                        note: Some("workflow records file unreadable".to_string()),
                    },
                );
            }
            Err(_) => {
                return (
                    Vec::new(),
                    ObservedSourceReport {
                        status: "unavailable",
                        freshness: "unknown",
                        observed_at_ms: now_ms,
                        source_mtime_ms: newest_mtime,
                        age_ms: None,
                        bytes_read: total_bytes_read,
                        truncated,
                        unavailable_fields: vec!["records"],
                        note: Some("workflow records file read error".to_string()),
                    },
                );
            }
        };
        total_bytes_read = total_bytes_read.saturating_add(read_bytes);
        truncated |= file_truncated;

        parse_records_from_text(&raw, &mut records, max_records, &mut truncated);
        if records.len() >= max_records {
            break;
        }
    }

    let (freshness, age_ms) = evaluate_freshness(newest_mtime, now_ms, freshness_ttl_ms);
    let status = if freshness == "stale" {
        "stale"
    } else if records.is_empty() {
        "measured_empty"
    } else {
        "observed"
    };

    let note = if freshness == "stale" {
        Some("workflow records source exceeds freshness window".to_string())
    } else if truncated {
        Some("workflow records read reached configured byte or record bound".to_string())
    } else {
        None
    };

    let unavailable_fields = if freshness == "stale" {
        vec!["fresh_records"]
    } else {
        Vec::new()
    };

    (
        records,
        ObservedSourceReport {
            status,
            freshness,
            observed_at_ms: now_ms,
            source_mtime_ms: newest_mtime,
            age_ms,
            bytes_read: total_bytes_read,
            truncated,
            unavailable_fields,
            note,
        },
    )
}

fn is_json_or_jsonl(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json") || ext.eq_ignore_ascii_case("jsonl"))
}

fn read_file_bounded(path: &Path, max_bytes: u64) -> std::io::Result<(String, u64, bool)> {
    let file = File::open(path)?;
    let mut buf = Vec::new();
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited.read_to_end(&mut buf)?;
    let truncated = (buf.len() as u64) > max_bytes;
    if truncated {
        buf.truncate(usize::try_from(max_bytes).unwrap_or(usize::MAX));
    }
    let bytes_read = buf.len() as u64;
    let text = String::from_utf8_lossy(&buf).into_owned();
    Ok((text, bytes_read, truncated))
}

fn parse_records_from_text(
    raw: &str,
    out: &mut Vec<ObservedWorkflowRecord>,
    max_records: usize,
    truncated: &mut bool,
) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }

    // Whole-document JSON array or envelope (`{"records": [...]}` / `{"events": [...]}`).
    if let Ok(doc) = serde_json::from_str::<Value>(trimmed) {
        if let Some(items) = doc.as_array() {
            for item in items {
                if out.len() >= max_records {
                    *truncated = true;
                    return;
                }
                if let Some(rec) = parse_observed_record(item) {
                    out.push(rec);
                }
            }
            return;
        }
        if let Some(items) = doc
            .get("records")
            .or_else(|| doc.get("events"))
            .and_then(Value::as_array)
        {
            for item in items {
                if out.len() >= max_records {
                    *truncated = true;
                    return;
                }
                if let Some(rec) = parse_observed_record(item) {
                    out.push(rec);
                }
            }
            return;
        }
        if let Some(rec) = parse_observed_record(&doc) {
            if out.len() >= max_records {
                *truncated = true;
                return;
            }
            out.push(rec);
            return;
        }
    }

    // Fallback: newline-delimited JSON objects (JSONL).
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if out.len() >= max_records {
            *truncated = true;
            return;
        }
        if let Some(rec) = parse_observed_record(&val) {
            out.push(rec);
        }
    }
}

fn parse_observed_record(value: &Value) -> Option<ObservedWorkflowRecord> {
    let obj = value.as_object()?;
    let opt_str = |keys: &[&str]| -> Option<String> {
        for key in keys {
            if let Some(text) = obj
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(crate::pages::redact::redact_swarm_text(text));
            }
        }
        None
    };

    let ts_ms = obj
        .get("ts_ms")
        .or_else(|| obj.get("timestamp_ms"))
        .and_then(Value::as_i64);

    let outcome = normalize_outcome(obj);
    let duration_ms = obj
        .get("duration_ms")
        .or_else(|| obj.get("elapsed_ms"))
        .and_then(Value::as_u64);

    Some(ObservedWorkflowRecord {
        ts_ms,
        agent: opt_str(&["agent", "actor"]),
        source: opt_str(&["source", "origin"]),
        workspace: opt_str(&["workspace", "repo"]),
        skill: opt_str(&["skill"]),
        command: opt_str(&["command", "cmd"]),
        proof_gate: opt_str(&["proof_gate", "gate", "label"]),
        file_area: opt_str(&["file_area", "path", "area"]),
        outcome,
        duration_ms,
    })
}

fn normalize_outcome(obj: &Map<String, Value>) -> String {
    if obj
        .get("evidence_outstanding")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || obj
            .get("outstanding_evidence")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return "proof_debt".to_string();
    }
    if obj.get("retried").and_then(Value::as_bool).unwrap_or(false)
        || obj
            .get("retry_of")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    {
        return "reopen".to_string();
    }

    let raw = obj
        .get("outcome")
        .or_else(|| obj.get("status"))
        .or_else(|| obj.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("unspecified")
        .trim()
        .to_ascii_lowercase();

    match raw.as_str() {
        "clean_close" | "success" | "succeeded" | "pass" | "passed" | "ok" | "completed" => {
            "clean_close".to_string()
        }
        "failed_gate" | "failure" | "failed" | "fail" | "error" | "timeout" | "timed_out" => {
            "failed_gate".to_string()
        }
        "reopen" | "reopened" | "retry" | "retried" => "reopen".to_string(),
        "proof_debt"
        | "outstanding_evidence"
        | "missing_proof"
        | "pending_evidence"
        | "unverified"
        | "pending" => "proof_debt".to_string(),
        "" => "unspecified".to_string(),
        other => crate::pages::redact::redact_swarm_text(other),
    }
}

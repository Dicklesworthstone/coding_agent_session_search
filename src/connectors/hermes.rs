//! Hermes homes and their independent named-profile session stores.
//!
//! CASS owns bounded store discovery plus SQLite parsing for Hermes so each
//! physical store is a real source boundary: its database and fixed sidecars
//! are observed, unchanged stores reuse the durable source receipt, and a
//! failed store read can never be certified as complete. Named profiles keep
//! store-qualified identities before they reach the archive's uniqueness key.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::franken_sync::compat::{ConnectionExt, OpenFlags, RowExt, open_with_flags};
use crate::franken_sync::{Connection, params};

use super::codex::path_policy::ScanExclusions;
use super::{
    Connector, DetectionResult, DiscoveredSourceFile, DiscoveredSourceRole, NormalizedConversation,
    NormalizedMessage, ScanContext, ScanRoot, reindex_messages,
};
use franken_agent_detection::NormalizedInvocation;
use franken_agent_detection::connectors::{SourceCompletion, SourceScanHooks};

#[derive(Default)]
pub struct HermesConnector;

struct HermesStore {
    root: ScanRoot,
    database: PathBuf,
    physical_database: PathBuf,
    profile: Option<String>,
}

impl HermesConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// A watcher observes the physical SQLite bundle but must scan the selected
    /// spelling so profile metadata and virtual session paths match batch ingest.
    pub(crate) fn watch_databases(root: &ScanRoot) -> Result<BTreeMap<PathBuf, PathBuf>> {
        let ctx = ScanContext::with_roots(PathBuf::new(), vec![root.clone()], None);
        Ok(Self::stores(&ctx, &ScanExclusions::from_env())?
            .into_iter()
            .map(|store| (store.physical_database, store.database))
            .collect())
    }

    fn stores(ctx: &ScanContext, exclusions: &ScanExclusions) -> Result<Vec<HermesStore>> {
        exclusions.validate()?;
        let mut stores = Vec::new();
        let mut seen = HashSet::new();
        for root in selected_roots(ctx) {
            if exclusions.excludes(&root.path) {
                continue;
            }
            let mut candidates = Vec::new();
            if let Some(database) = selected_database(&root.path) {
                candidates.push(database);
            } else {
                collect_home_databases(&root.path, exclusions, &mut candidates)?;
                collect_home_databases(&root.path.join(".hermes"), exclusions, &mut candidates)?;
            }

            for database in candidates {
                if !database.is_file() || exclusions.excludes(&database) {
                    continue;
                }
                // There are only as many canonicalizations as stores, not
                // messages. Resolve directory aliases too, so an overlapping
                // home/profile/DB selection parses each physical store once.
                let physical_database = dunce::canonicalize(&database).with_context(|| {
                    format!("failed to resolve Hermes database {}", database.display())
                })?;
                if exclusions.excludes(&physical_database)
                    || ["-wal", "-shm", "-journal"].into_iter().any(|suffix| {
                        exclusions.excludes(&sidecar_path(&database, suffix))
                            || exclusions.excludes(&sidecar_path(&physical_database, suffix))
                    })
                    || !seen.insert(physical_database.clone())
                {
                    continue;
                }
                let profile = profile_name(&physical_database).or_else(|| profile_name(&database));
                stores.push(HermesStore {
                    root: root.clone(),
                    database,
                    physical_database,
                    profile,
                });
            }
        }
        Ok(stores)
    }

    /// Discover the exact primary + fixed sidecar inventory for one store.
    /// The physical bundle is captured under its containing directory while
    /// conversations keep the selected logical database spelling.
    fn store_sources(store: &HermesStore) -> Result<(DiscoveredSourceFile, Vec<DiscoveredSourceFile>)> {
        let capture_root = store.root.with_path(
            store
                .physical_database
                .parent()
                .context("Hermes database has no containing directory")?
                .to_path_buf(),
        );
        let primary = DiscoveredSourceFile::new(
            "hermes",
            &capture_root,
            store.physical_database.clone(),
            DiscoveredSourceRole::SqliteDatabase,
            true,
        )
        .with_fs_metadata();
        // Committed messages can live only in the WAL (required), and a hot
        // rollback journal also affects reconstruction. SHM is useful metadata,
        // but is not required to reconstruct the conversation.
        let mut sidecars = Vec::new();
        for (suffix, required) in [("-wal", true), ("-shm", false), ("-journal", true)] {
            let path = sidecar_path(&store.physical_database, suffix);
            if path.is_file() {
                sidecars.push(
                    DiscoveredSourceFile::new(
                        "hermes",
                        &capture_root,
                        path,
                        DiscoveredSourceRole::MetadataSidecar,
                        required,
                    )
                    .with_fs_metadata(),
                );
            }
        }
        Ok((primary, sidecars))
    }

    /// Read one store completely, returning an error instead of silently
    /// emitting a partial store. The caller decides whether to continue with
    /// healthy sibling stores; a failed read never produces a completion.
    fn read_store(store: &HermesStore) -> Result<Vec<NormalizedConversation>> {
        Ok(Self::read_store_with_plan(store, false)?.0)
    }

    /// Read one store and, when incremental mode is enabled and the store has a
    /// transcript_revision column, compute a fingerprint for every session.
    /// Sessions whose fingerprint matches the last committed receipt are not
    /// parsed again; their map entry is still returned for the next receipt.
    fn read_store_with_plan(
        store: &HermesStore,
        incremental: bool,
    ) -> Result<(Vec<NormalizedConversation>, Option<serde_json::Value>)> {
        let conn = open_with_flags(
            store.database.to_string_lossy().as_ref(),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .with_context(|| format!("failed to open Hermes db: {}", store.database.display()))?;
        conn.execute("PRAGMA busy_timeout = 5000;")
            .with_context(|| format!("failed to set busy_timeout for {}", store.database.display()))?;

        let has_revision = conn
            .query_map_collect(
                "SELECT transcript_revision FROM sessions LIMIT 1",
                params![],
                |_| Ok(()),
            )
            .is_ok();
        let sessions_sql = if has_revision {
            "SELECT id, source, model, title, parent_session_id, \
                    started_at, ended_at, end_reason, \
                    message_count, tool_call_count, input_tokens, output_tokens, \
                    transcript_revision \
             FROM sessions"
        } else {
            "SELECT id, source, model, title, parent_session_id, \
                    started_at, ended_at, end_reason, \
                    message_count, tool_call_count, input_tokens, output_tokens \
             FROM sessions"
        };
        let sessions: Vec<HermesSession> = conn
            .query_map_collect(sessions_sql, params![], |row| {
                Ok(HermesSession {
                    id: row.get_typed(0)?,
                    source: row.get_typed(1)?,
                    model: row.get_typed(2)?,
                    title: row.get_typed(3)?,
                    parent_session_id: row.get_typed(4)?,
                    started_at: row.get_typed(5)?,
                    ended_at: row.get_typed(6)?,
                    end_reason: row.get_typed(7)?,
                    message_count: row.get_typed(8)?,
                    tool_call_count: row.get_typed(9)?,
                    input_tokens: row.get_typed(10)?,
                    output_tokens: row.get_typed(11)?,
                    transcript_revision: if has_revision {
                        row.get_typed(12)?
                    } else {
                        None
                    },
                })
            })
            .with_context(|| format!("failed to query Hermes sessions in {}", store.database.display()))?;

        let stats = if incremental && has_revision {
            Self::load_message_stats(&conn)
                .with_context(|| format!("failed to query Hermes message stats in {}", store.database.display()))?
        } else {
            HashMap::new()
        };
        let saved = if incremental && has_revision {
            saved_session_fingerprints(&store.physical_database)
        } else {
            None
        };
        let mut fingerprints = serde_json::Map::new();
        let mut conversations = Vec::new();
        let mut seen_ids = HashSet::new();
        for session in sessions {
            if !seen_ids.insert(session.id.clone()) {
                continue;
            }
            if has_revision {
                let value = session_fingerprint(&session, stats.get(&session.id));
                fingerprints.insert(
                    session.id.clone(),
                    serde_json::Value::String(value.clone()),
                );
                if incremental
                    && saved
                        .as_ref()
                        .is_some_and(|saved| saved.get(&session.id) == Some(&value))
                {
                    continue;
                }
            }

            let messages = Self::load_messages(&conn, &session.id)
                .with_context(|| format!("failed to load Hermes messages for session {}", session.id))?;
            if messages.is_empty() {
                continue;
            }

            let started_ms = session.started_at.and_then(real_to_millis);
            let ended_ms = session.ended_at.and_then(real_to_millis);
            let msg_started = messages.iter().filter_map(|m| m.created_at).min();
            let msg_ended = messages.iter().filter_map(|m| m.created_at).max();
            let started_at = started_ms.or(msg_started);
            let ended_at = ended_ms.or(msg_ended).or(started_at);
            let workspace = Self::infer_workspace(&messages);
            let title = session.title.or_else(|| {
                messages
                    .first()
                    .filter(|m| m.role == "user")
                    .and_then(|m| m.content.lines().next())
                    .map(|s| s.chars().take(100).collect())
            });

            let source_path = store
                .database
                .join(urlencoding::encode(&session.id).as_ref());
            let mut metadata = serde_json::json!({
                "session_id": session.id,
                "source": session.source,
                "model": session.model,
                "parent_session_id": session.parent_session_id,
                "end_reason": session.end_reason,
                "message_count": session.message_count,
                "tool_call_count": session.tool_call_count,
                "input_tokens": session.input_tokens,
                "output_tokens": session.output_tokens,
            });
            metadata["profile"] =
                serde_json::json!(store.profile.as_deref().unwrap_or("default"));
            let external_id = if store.profile.is_some() {
                // CASS keys by (source, agent, external_id), not by path.
                // A physical-store namespace also separates equal profile
                // names in separately configured homes. Keep the native ID
                // in metadata and in the logical database source handle.
                Some(qualified_profile_id(&store.physical_database, &session.id))
            } else {
                Some(session.id.clone())
            };
            conversations.push(NormalizedConversation {
                agent_slug: "hermes".into(),
                external_id,
                title,
                workspace,
                source_path,
                started_at,
                ended_at,
                metadata,
                messages,
            });
        }
        let computed = if has_revision {
            Some(serde_json::Value::Object(fingerprints))
        } else {
            None
        };
        Ok((conversations, computed))
    }

    fn load_message_stats(conn: &Connection) -> Result<HashMap<String, HermesMessageStats>> {
        let rows: Vec<(String, HermesMessageStats)> = conn.query_map_collect(
            "SELECT session_id, COUNT(*), MAX(id), MIN(timestamp), MAX(timestamp) \
             FROM messages GROUP BY session_id",
            params![],
            |row| {
                let max_id: Option<i64> = row.get_typed(2)?;
                Ok((
                    row.get_typed(0)?,
                    HermesMessageStats {
                        count: row.get_typed(1)?,
                        max_id: max_id.unwrap_or(0),
                        min_timestamp: row.get_typed(3)?,
                        max_timestamp: row.get_typed(4)?,
                    },
                ))
            },
        )?;
        Ok(rows.into_iter().collect())
    }

    /// Load and normalize messages for a session.
    fn load_messages(conn: &Connection, session_id: &str) -> Result<Vec<NormalizedMessage>> {
        let rows: Vec<HermesMessage> = conn.query_map_collect(
            "SELECT role, content, tool_calls, tool_name, tool_call_id, reasoning, timestamp \
             FROM messages WHERE session_id = ? ORDER BY timestamp ASC",
            params![session_id],
            |row| {
                Ok(HermesMessage {
                    role: row.get_typed(0)?,
                    content: row.get_typed(1)?,
                    tool_calls: row.get_typed(2)?,
                    tool_name: row.get_typed(3)?,
                    tool_call_id: row.get_typed(4)?,
                    reasoning: row.get_typed(5)?,
                    timestamp: row.get_typed(6)?,
                })
            },
        )?;

        let mut messages = Vec::new();
        for row in rows {
            let role = row.role.unwrap_or_else(|| "assistant".to_string());
            // Skip session_meta records — they contain metadata, not conversation content.
            if role == "session_meta" {
                continue;
            }
            let content = row.content.unwrap_or_default();
            let reasoning = row.reasoning.unwrap_or_default();
            let full_content = if reasoning.is_empty() {
                content.clone()
            } else if content.is_empty() {
                reasoning.clone()
            } else {
                format!("{content}\n\n[reasoning]\n{reasoning}")
            };
            if full_content.trim().is_empty() && row.tool_calls.is_none() {
                continue;
            }
            let created_at = row.timestamp.and_then(real_to_millis);
            let invocations = parse_tool_calls(row.tool_calls.as_deref());
            let author = if role == "assistant" {
                None
            } else if role == "tool" {
                row.tool_name.clone()
            } else {
                Some(role.clone())
            };
            let mut extra = serde_json::json!({});
            if let Some(ref name) = row.tool_name {
                extra["tool_name"] = serde_json::json!(name);
            }
            if let Some(ref call_id) = row.tool_call_id {
                extra["tool_call_id"] = serde_json::json!(call_id);
            }
            if !reasoning.is_empty() {
                extra["has_reasoning"] = serde_json::json!(true);
            }
            messages.push(NormalizedMessage {
                idx: 0,
                role,
                author,
                created_at,
                content: full_content,
                extra,
                invocations,
                snippets: Vec::new(),
            });
        }
        reindex_messages(&mut messages);
        Ok(messages)
    }

    /// Infer workspace directory from tool call content.
    fn infer_workspace(messages: &[NormalizedMessage]) -> Option<PathBuf> {
        for msg in messages {
            for inv in &msg.invocations {
                if let Some(args) = &inv.arguments {
                    if inv.name == "terminal" {
                        if let Some(wd) = args.get("workdir").and_then(|v| v.as_str()) {
                            return Some(PathBuf::from(wd));
                        }
                    }
                    if matches!(inv.name.as_str(), "read_file" | "write_file" | "patch") {
                        if let Some(path) = args
                            .get("path")
                            .or_else(|| args.get("file_path"))
                            .and_then(|v| v.as_str())
                        {
                            let p = Path::new(path);
                            if p.is_absolute() {
                                return p.parent().map(Path::to_path_buf);
                            }
                        }
                    }
                }
            }
        }
        None
    }
}

thread_local! {
    static HERMES_SAVED_SESSION_FINGERPRINTS: RefCell<HashMap<PathBuf, HashMap<String, String>>> =
        RefCell::new(HashMap::new());
    static HERMES_COMPUTED_SESSION_FINGERPRINTS: RefCell<HashMap<PathBuf, serde_json::Value>> =
        RefCell::new(HashMap::new());
}

pub(crate) fn clear_session_fingerprint_cache() {
    HERMES_SAVED_SESSION_FINGERPRINTS.with(|cache| cache.borrow_mut().clear());
    HERMES_COMPUTED_SESSION_FINGERPRINTS.with(|cache| cache.borrow_mut().clear());
}

pub(crate) fn register_saved_session_fingerprints(source_path: &Path, observation: &str) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(observation) else {
        return;
    };
    let Some(map) = value
        .get("hermes_session_fingerprints")
        .and_then(serde_json::Value::as_object)
    else {
        return;
    };
    let fingerprints = map
        .iter()
        .filter_map(|(session, fingerprint)| {
            fingerprint
                .as_str()
                .map(|fingerprint| (session.clone(), fingerprint.to_owned()))
        })
        .collect::<HashMap<_, _>>();
    HERMES_SAVED_SESSION_FINGERPRINTS.with(|cache| {
        cache
            .borrow_mut()
            .insert(source_path.to_path_buf(), fingerprints);
    });
}

pub(crate) fn computed_session_fingerprints(source_path: &Path) -> Option<serde_json::Value> {
    HERMES_COMPUTED_SESSION_FINGERPRINTS.with(|cache| cache.borrow().get(source_path).cloned())
}

fn saved_session_fingerprints(source_path: &Path) -> Option<HashMap<String, String>> {
    HERMES_SAVED_SESSION_FINGERPRINTS.with(|cache| cache.borrow().get(source_path).cloned())
}

fn record_session_fingerprints(source_path: &Path, fingerprints: serde_json::Value) {
    HERMES_COMPUTED_SESSION_FINGERPRINTS.with(|cache| {
        cache
            .borrow_mut()
            .insert(source_path.to_path_buf(), fingerprints);
    });
}

fn session_fingerprint(session: &HermesSession, stats: Option<&HermesMessageStats>) -> String {
    let payload = serde_json::json!({
        "version": 1,
        "session_id": &session.id,
        "source": session.source.as_deref(),
        "model": session.model.as_deref(),
        "title": session.title.as_deref(),
        "parent_session_id": session.parent_session_id.as_deref(),
        "started_at": session.started_at,
        "ended_at": session.ended_at,
        "end_reason": session.end_reason.as_deref(),
        "message_count": session.message_count,
        "tool_call_count": session.tool_call_count,
        "input_tokens": session.input_tokens,
        "output_tokens": session.output_tokens,
        "transcript_revision": session.transcript_revision,
        "message_count_actual": stats.map(|stats| stats.count),
        "max_message_id": stats.map(|stats| stats.max_id),
        "min_timestamp": stats.and_then(|stats| stats.min_timestamp),
        "max_timestamp": stats.and_then(|stats| stats.max_timestamp),
    });
    blake3::hash(payload.to_string().as_bytes())
        .to_hex()
        .to_string()
}

fn nonempty_env_path(name: &str) -> Option<PathBuf> {
    dotenvy::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn configured_root() -> Option<PathBuf> {
    // Keep the native single-file override's precedence and existing fallback
    // when that file is absent. HERMES_HOME is one literal directory, including
    // valid names containing commas or semicolons.
    nonempty_env_path("HERMES_SQLITE_DB")
        .filter(|path| path.is_file())
        .or_else(|| nonempty_env_path("HERMES_HOME").filter(|path| path.is_dir()))
        .or_else(|| dirs::home_dir().map(|home| home.join(".hermes")))
}

fn selected_roots(ctx: &ScanContext) -> Vec<ScanRoot> {
    if !ctx.use_default_detection() {
        return ctx.scan_roots.clone();
    }
    if selected_database(&ctx.data_dir).is_some() {
        return vec![ScanRoot::local(ctx.data_dir.clone())];
    }
    if nonempty_env_path("HERMES_SQLITE_DB").is_none()
        && !ctx.data_dir.as_os_str().is_empty()
        && [&ctx.data_dir, &ctx.data_dir.join(".hermes")]
            .into_iter()
            .any(|home| home.join("state.db").is_file() || home.join("profiles").is_dir())
    {
        return vec![ScanRoot::local(ctx.data_dir.clone())];
    }
    configured_root().map(ScanRoot::local).into_iter().collect()
}

/// Exact file selections stay exact, including a WAL that was just removed.
fn selected_database(path: &Path) -> Option<PathBuf> {
    if path.is_dir() {
        return None;
    }
    if path.extension().is_some_and(|extension| extension == "db") {
        return Some(path.to_path_buf());
    }
    // FAD's explicit environment override accepts arbitrary database names.
    // Do not reinterpret a selected history.sqlite file as a directory.
    if path.is_file() && nonempty_env_path("HERMES_SQLITE_DB").as_deref() == Some(path) {
        return Some(path.to_path_buf());
    }
    if let Some(database) = nonempty_env_path("HERMES_SQLITE_DB")
        && database.is_file()
        && ["-wal", "-shm", "-journal"]
            .into_iter()
            .any(|suffix| path == sidecar_path(&database, suffix))
    {
        return Some(database);
    }
    let name = path.file_name()?.to_str()?;
    ["-wal", "-shm", "-journal"]
        .into_iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .filter(|database| {
            Path::new(database)
                .extension()
                .is_some_and(|ext| ext == "db")
        })
        .map(|database| path.with_file_name(database))
}

fn collect_home_databases(
    home: &Path,
    exclusions: &ScanExclusions,
    candidates: &mut Vec<PathBuf>,
) -> Result<()> {
    if exclusions.excludes(home) {
        return Ok(());
    }
    candidates.push(home.join("state.db"));
    let profiles = home.join("profiles");
    if exclusions.excludes(&profiles) {
        return Ok(());
    }
    let entries = match fs::read_dir(&profiles) {
        Ok(entries) => entries,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(());
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to discover Hermes profiles in {}",
                    profiles.display()
                )
            });
        }
    };
    let mut profiles = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .context("failed to enumerate Hermes profiles")?;
    profiles.sort();
    for profile in profiles {
        // Exactly one profile level. Backups and nested arbitrary directories
        // are not additional stores, and symlink cycles cannot recurse.
        if !exclusions.excludes(&profile) && profile.is_dir() {
            candidates.push(profile.join("state.db"));
        }
    }
    Ok(())
}

pub(crate) fn profile_name(database: &Path) -> Option<String> {
    let directory = database.parent()?;
    if directory.parent()?.file_name()? != "profiles" {
        return None;
    }
    directory
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

/// Upgrade an archived profile's old bare ID without depending on scan order.
/// An offline archive can outlive its source DB; a later live scan reconciles
/// that row by its durable logical source path if its physical alias changed.
pub(crate) fn profile_external_id(database: &Path, session_id: &str) -> Option<String> {
    let physical = dunce::canonicalize(database).unwrap_or_else(|_| database.to_path_buf());
    profile_name(&physical).or_else(|| profile_name(database))?;
    Some(qualified_profile_id(&physical, session_id))
}

fn qualified_profile_id(physical_database: &Path, session_id: &str) -> String {
    let namespace = blake3::hash(physical_database.as_os_str().as_encoded_bytes());
    format!("hermes:profile:{namespace}/{session_id}")
}

fn sidecar_path(database: &Path, suffix: &str) -> PathBuf {
    let mut path = database.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

impl Connector for HermesConnector {
    fn detect(&self) -> DetectionResult {
        let Some(root) = configured_root().filter(|root| root.exists()) else {
            return DetectionResult::not_found();
        };
        DetectionResult {
            detected: true,
            evidence: vec![format!("Hermes session store: {}", root.display())],
            // Watch the home itself, even when it currently has only named
            // profiles, so a profile created after startup is also observed.
            root_paths: vec![root],
        }
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let exclusions = ScanExclusions::from_env();
        let mut sources = Vec::new();
        for store in Self::stores(ctx, &exclusions)? {
            let (primary, sidecars) = Self::store_sources(&store)?;
            sources.push(primary);
            sources.extend(sidecars);
        }
        Ok(sources)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn supports_source_boundaries(&self) -> bool {
        true
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        // Preserve the historical best-effort collector contract: healthy
        // stores still return conversations when a sibling is unreadable.
        // Source-boundary scans below report those failures and never certify
        // an unreadable store as complete.
        let exclusions = ScanExclusions::from_env();
        let mut conversations = Vec::new();
        for store in Self::stores(ctx, &exclusions)? {
            if let Some(tick) = &ctx.progress_tick {
                tick();
            }
            match Self::read_store(&store) {
                Ok(store_convs) => {
                    for conversation in store_convs {
                        if conversation.source_path.parent() == Some(store.database.as_path())
                            && !exclusions.excludes(&conversation.source_path)
                        {
                            conversations.push(conversation);
                        }
                    }
                }
                Err(error) => {
                    tracing::debug!(path = %store.database.display(), %error, "hermes sqlite read failed");
                }
            }
        }
        Ok(conversations)
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        self.scan_with_source_boundaries(ctx, &mut SourceScanHooks::default(), on_conversation)
    }

    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceScanHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let exclusions = ScanExclusions::from_env();
        let stores = Self::stores(ctx, &exclusions)?;
        let mut first_failure: Option<anyhow::Error> = None;
        for store in stores {
            if let Some(tick) = &ctx.progress_tick {
                tick();
            }
            let (primary, sidecars) = Self::store_sources(&store)?;
            if exclusions.excludes(&primary.source_path) || !hooks.should_scan(&primary) {
                // A skipped store emits no conversations and no completion.
                continue;
            }
            // Re-resolve the selected paths after the admission hook; a prior
            // callback could have retargeted aliases or changed exclusions.
            if exclusions.excludes(&store.database)
                || exclusions.excludes(&store.physical_database)
                || ["-wal", "-shm", "-journal"].into_iter().any(|suffix| {
                    exclusions.excludes(&sidecar_path(&store.database, suffix))
                        || exclusions.excludes(&sidecar_path(&store.physical_database, suffix))
                })
            {
                continue;
            }
            let required_sidecars = sidecars
                .iter()
                .filter(|sidecar| sidecar.required_for_reconstruction)
                .cloned()
                .collect::<Vec<_>>();
            // Parse into memory before delivery so a read error cannot leak a
            // partial store or reach the completion hook.
            let conversations = match Self::read_store_with_plan(&store, true) {
                Ok((conversations, computed)) => {
                    if let Some(fingerprints) = computed {
                        record_session_fingerprints(&store.physical_database, fingerprints);
                    }
                    conversations
                }
                Err(error) => {
                    tracing::debug!(
                        path = %store.database.display(),
                        %error,
                        "hermes store read failed; withholding completion"
                    );
                    if first_failure.is_none() {
                        first_failure = Some(error);
                    }
                    continue;
                }
            };
            let mut conversations_emitted = 0usize;
            for conversation in conversations {
                if conversation.source_path.parent() != Some(store.database.as_path()) {
                    continue;
                }
                if exclusions.excludes(&conversation.source_path) {
                    continue;
                }
                on_conversation(conversation)?;
                conversations_emitted += 1;
            }
            hooks.complete(&SourceCompletion {
                source: primary,
                required_sidecars,
                conversations_emitted,
            })?;
        }
        if let Some(error) = first_failure {
            return Err(error);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Private types and parser helpers (parity with FAD 0.3.10 HermesConnector)
// ---------------------------------------------------------------------------

struct HermesSession {
    id: String,
    source: Option<String>,
    model: Option<String>,
    title: Option<String>,
    parent_session_id: Option<String>,
    started_at: Option<f64>,
    ended_at: Option<f64>,
    end_reason: Option<String>,
    message_count: Option<i64>,
    tool_call_count: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    transcript_revision: Option<i64>,
}

#[derive(Clone, Copy, Default)]
struct HermesMessageStats {
    count: i64,
    max_id: i64,
    min_timestamp: Option<f64>,
    max_timestamp: Option<f64>,
}

struct HermesMessage {
    role: Option<String>,
    content: Option<String>,
    tool_calls: Option<String>,
    tool_name: Option<String>,
    tool_call_id: Option<String>,
    reasoning: Option<String>,
    timestamp: Option<f64>,
}

/// Convert a REAL unix timestamp (seconds, possibly fractional) to milliseconds.
fn real_to_millis(val: f64) -> Option<i64> {
    if val.is_nan() || val.is_infinite() || val <= 0.0 {
        return None;
    }
    if (1_000_000_000.0..10_000_000_000.0).contains(&val) {
        Some((val * 1000.0) as i64)
    } else if val >= 10_000_000_000.0 {
        Some(val as i64)
    } else {
        None
    }
}

/// Parse the `tool_calls` JSON column into normalized invocations.
fn parse_tool_calls(json_str: Option<&str>) -> Vec<NormalizedInvocation> {
    let Some(json_str) = json_str else {
        return Vec::new();
    };
    let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(json_str) else {
        return Vec::new();
    };
    arr.into_iter()
        .filter_map(|obj| {
            let name = obj.get("name")?.as_str()?.to_string();
            let arguments = obj.get("arguments").cloned();
            Some(NormalizedInvocation {
                kind: "tool".into(),
                name,
                raw_name: None,
                call_id: obj.get("id").and_then(|v| v.as_str()).map(String::from),
                arguments,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;

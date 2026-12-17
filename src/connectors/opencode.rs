//! Connector for OpenCode session logs.
//!
//! Implementation lives in `franken_agent_detection::connectors::opencode`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use franken_agent_detection::{
    Connector, DetectionResult, DiscoveredSourceFile, DiscoveredSourceRole, LOCAL_SOURCE_ID,
    NormalizedConversation, OpenCodeConnector as UpstreamOpenCode, ScanContext, ScanRoot,
    SourceKind,
};
use serde_json::Value;

use crate::franken_sync::compat::{ConnectionExt, OpenFlags, RowExt, open_with_flags};

const MAX_LEGACY_SESSION_JSON_BYTES: u64 = 1024 * 1024;

#[derive(Default)]
pub struct OpenCodeConnector;

impl OpenCodeConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

/// Cached read-only lookup of OpenCode session `parent_id` values.
///
/// Upstream `franken_agent_detection` preserves `session_message.type` in
/// `messages.extra_json` but does not currently select `parent_id` from
/// OpenCode's `session_v2` / `session` tables or legacy JSON session files.
/// This cache opens source stores strictly read-only without checkpointing so
/// provider databases and their WAL/SHM sidecars are never mutated.
#[derive(Default)]
pub(crate) struct OpenCodeParentCache {
    sqlite_parents: HashMap<PathBuf, Option<HashMap<String, Option<String>>>>,
    legacy_json_parents: HashMap<PathBuf, Option<Option<String>>>,
}

impl OpenCodeParentCache {
    /// Resolve the OpenCode `parent_id` for a conversation source path.
    ///
    /// Returns:
    /// - `Some(Some(parent_id))`: source store was read and session has a non-empty parent ID
    /// - `Some(None)`: source store was read and session is a root session (NULL/empty/absent column)
    /// - `None`: source store could not be located or read
    pub(crate) fn lookup_for_source(
        &mut self,
        source_path: &Path,
        external_id: Option<&str>,
        metadata: Option<&Value>,
    ) -> Option<Option<String>> {
        if source_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            && source_path.is_file()
        {
            return self
                .legacy_json_parents
                .entry(source_path.to_path_buf())
                .or_insert_with(|| load_legacy_json_parent_id(source_path))
                .clone();
        }

        let db_path = source_path
            .parent()
            .filter(|parent| parent.is_file())
            .or_else(|| {
                let is_sqlite_meta = metadata
                    .and_then(|meta| meta.get("source"))
                    .and_then(Value::as_str)
                    == Some("sqlite");
                (is_sqlite_meta && source_path.is_file()).then_some(source_path)
            })?;

        let session_id = metadata
            .and_then(|meta| meta.get("session_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .or_else(|| external_id.map(str::trim).filter(|id| !id.is_empty()))
            .or_else(|| {
                source_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
            })?;

        let parents = self
            .sqlite_parents
            .entry(db_path.to_path_buf())
            .or_insert_with(|| load_sqlite_parent_ids(db_path));

        parents
            .as_ref()
            .map(|map| map.get(session_id).cloned().flatten())
    }
}

/// Inspect persisted OpenCode conversation metadata for a captured `parent_id`.
///
/// Returns:
/// - `Some(Some(parent_id))`: explicitly recorded child session
/// - `Some(None)`: explicitly recorded root session (`"parent_id": null` or empty)
/// - `None`: metadata did not capture `parent_id` (e.g. archive indexed prior to `#613`)
pub(crate) fn metadata_parent_id_state(metadata: &Value) -> Option<Option<&str>> {
    let object = metadata.as_object()?;
    let value = object.get("parent_id").or_else(|| object.get("parentID"))?;
    Some(
        value
            .as_str()
            .map(str::trim)
            .filter(|parent| !parent.is_empty()),
    )
}

fn normalize_parent_id(raw: Option<String>) -> Option<String> {
    raw.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

fn load_legacy_json_parent_id(path: &Path) -> Option<Option<String>> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_LEGACY_SESSION_JSON_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let parsed: Value = serde_json::from_slice(&bytes).ok()?;
    let object = parsed.as_object()?;
    let parent = object
        .get("parentID")
        .or_else(|| object.get("parent_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    Some(parent)
}

fn table_has_id_and_parent_id(conn: &crate::franken_sync::Connection, table: &str) -> bool {
    let pragma = match table {
        "session" => "PRAGMA table_info(\"session\")",
        "session_v2" => "PRAGMA table_info(\"session_v2\")",
        _ => return false,
    };
    let Ok(columns) = conn.query_map_collect(pragma, &[], |row| row.get_typed::<String>(1)) else {
        return false;
    };
    let has_id = columns.iter().any(|col| col.eq_ignore_ascii_case("id"));
    let has_parent = columns
        .iter()
        .any(|col| col.eq_ignore_ascii_case("parent_id"));
    has_id && has_parent
}

fn load_sqlite_parent_ids(db_path: &Path) -> Option<HashMap<String, Option<String>>> {
    if !std::fs::metadata(db_path)
        .ok()
        .is_some_and(|meta| meta.is_file())
    {
        return None;
    }
    let path_str = db_path.to_str()?;
    let conn = open_with_flags(path_str, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;

    let mut parents = HashMap::new();
    for (table, query) in [
        ("session", "SELECT id, parent_id FROM session"),
        ("session_v2", "SELECT id, parent_id FROM session_v2"),
    ] {
        if !table_has_id_and_parent_id(&conn, table) {
            continue;
        }
        if let Ok(rows) = conn.query_map_collect(query, &[], |row| {
            Ok((
                row.get_typed::<String>(0)?,
                row.get_typed::<Option<String>>(1)?,
            ))
        }) {
            for (session_id, parent_id) in rows {
                parents.insert(session_id, normalize_parent_id(parent_id));
            }
        }
    }

    let _ = conn.close_without_checkpoint();
    Some(parents)
}

fn enrich_conversation_parent_id(
    conversation: &mut NormalizedConversation,
    cache: &mut OpenCodeParentCache,
) {
    if metadata_parent_id_state(&conversation.metadata).is_some() {
        return;
    }
    let Some(parent_id) = cache.lookup_for_source(
        &conversation.source_path,
        conversation.external_id.as_deref(),
        Some(&conversation.metadata),
    ) else {
        return;
    };
    if let Some(object) = conversation.metadata.as_object_mut() {
        object.insert(
            "parent_id".to_string(),
            parent_id.map_or(Value::Null, Value::String),
        );
    }
}

// FAD's OpenCode reader intentionally adds the machine's default databases
// for local roots (#174). A named local source owns only its configured paths:
// the indexer attributes the entire scan to that source (#578). The pinned
// reader exposes its explicit-roots-only mode through non-local origin kind.
// Adapt that input privately, and restore the declared origin on discovery.
// The reader only accesses local paths in both modes.
fn parser_context(ctx: &ScanContext) -> Cow<'_, ScanContext> {
    // An existing explicit database is itself the selected source, even for
    // the default local origin. Scanning ambient databases here can turn a
    // one-store watch retry into a full multi-store import. Nonmatching paths
    // and mixed default roots retain FAD's ordinary detection fallback.
    let one_database = matches!(ctx.scan_roots.as_slice(), [root]
        if root.path.extension().is_some_and(|extension| extension == "db")
            && root.path.is_file());
    let named_local_only = !ctx.scan_roots.is_empty()
        && ctx.scan_roots.iter().all(|root| {
            root.origin.kind == SourceKind::Local && root.origin.source_id != LOCAL_SOURCE_ID
        });
    if !one_database && !named_local_only {
        return Cow::Borrowed(ctx);
    }
    let mut scoped = ctx.clone();
    // Upstream probes data_dir ahead of the configured roots. Passing it
    // separately would rediscover an explicit DB with default provenance.
    scoped.data_dir.clear();
    for root in &mut scoped.scan_roots {
        root.origin.kind = SourceKind::Ssh;
    }
    Cow::Owned(scoped)
}

/// Whether a discovered file belongs to a configured root of the same source.
fn source_in_root(source: &DiscoveredSourceFile, root: &ScanRoot) -> bool {
    root.origin.source_id == source.origin.source_id
        && (source.source_path.starts_with(&root.path) || is_root_database_sidecar(source, root))
}

/// The reader reports a database's `-wal` and `-shm` files beside the
/// resolved database file, so a root reached through a symlink can put them
/// outside the configured path, and `Path::starts_with` never matches
/// `opencode.db-wal` against a root that names `opencode.db` itself. Accept
/// exactly the sidecars of a database under the root: the reader records
/// that database as the sidecar's scan root.
fn is_root_database_sidecar(source: &DiscoveredSourceFile, root: &ScanRoot) -> bool {
    let database = source.scan_root.as_path();
    if source.role != DiscoveredSourceRole::MetadataSidecar || !database.starts_with(&root.path) {
        return false;
    }
    let resolved = std::fs::canonicalize(database).ok();
    let sidecar_of = |base: &Path, suffix: &str| {
        let mut sidecar = base.as_os_str().to_os_string();
        sidecar.push(suffix);
        sidecar.as_os_str() == source.source_path.as_os_str()
    };
    ["-wal", "-shm"].into_iter().any(|suffix| {
        sidecar_of(database, suffix)
            || resolved
                .as_deref()
                .is_some_and(|resolved| sidecar_of(resolved, suffix))
    })
}

impl Connector for OpenCodeConnector {
    fn detect(&self) -> DetectionResult {
        UpstreamOpenCode::new().detect()
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let selected = parser_context(ctx);
        let mut sources = UpstreamOpenCode::new().discover_source_files(&selected)?;
        if matches!(selected, Cow::Owned(_)) {
            for source in &mut sources {
                let root = ctx
                    .scan_roots
                    .iter()
                    .find(|root| source_in_root(source, root))
                    .context("OpenCode discovered a source outside its configured roots")?;
                source.origin = root.origin.clone();
            }
        }
        Ok(sources)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = UpstreamOpenCode::new().scan(&parser_context(ctx))?;
        let mut parent_cache = OpenCodeParentCache::default();
        for conversation in &mut conversations {
            enrich_conversation_parent_id(conversation, &mut parent_cache);
        }
        Ok(conversations)
    }

    fn supports_streaming_scan(&self) -> bool {
        UpstreamOpenCode::new().supports_streaming_scan()
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        // Preserve healthy stores emitted before another store's read error.
        // The trait's Vec-based default would discard those conversations.
        let mut parent_cache = OpenCodeParentCache::default();
        let mut enriching = |mut conversation: NormalizedConversation| {
            enrich_conversation_parent_id(&mut conversation, &mut parent_cache);
            on_conversation(conversation)
        };
        UpstreamOpenCode::new().scan_with_callback(&parser_context(ctx), &mut enriching)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use anyhow::Context;
    use asupersync::runtime::{Runtime, RuntimeHandle};
    use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};

    use crate::franken_sync::compat::RowExt;

    fn connection_with_observed_runtime() -> anyhow::Result<(Connection, RuntimeHandle)> {
        let connection = Connection::open(":memory:")?;
        connection.execute_batch(
            "CREATE TABLE messages (body TEXT); INSERT INTO messages VALUES ('complete');",
        )?;
        // The row mapper runs inside FAD's actual bridge, so this is its
        // runtime, not a separate runtime constructed by the test.
        let (body, runtime) =
            connection.query_row_map("SELECT body FROM messages", &[], |row| {
                Ok((row.get_typed::<String>(0)?, Runtime::current_handle()))
            })?;
        assert_eq!(body, "complete");
        let runtime = runtime.context("FAD query must install its bridge runtime")?;
        Ok((connection, runtime))
    }

    fn weak_worker_runtime_handle(runtime: RuntimeHandle) -> anyhow::Result<RuntimeHandle> {
        let (sender, receiver) = mpsc::channel();
        // A handle captured inside block_on is strong. An Asupersync native
        // worker's ambient handle is weak, so it can witness runtime death
        // without itself keeping the runtime alive. Spawn after the DB call
        // has returned, when this task can only run on the background worker.
        let task = runtime.try_spawn(async move {
            let _sent = sender.send((std::thread::current().id(), Runtime::current_handle()));
        })?;
        drop(runtime);
        let (worker_id, runtime) = receiver.recv_timeout(Duration::from_secs(10))?;
        drop(task);
        assert_ne!(
            worker_id,
            std::thread::current().id(),
            "the lifecycle witness must come from the real scheduler worker"
        );
        runtime.context("FAD scheduler worker must install its runtime handle")
    }

    fn assert_fad_runtime_drained(runtime: &RuntimeHandle) {
        assert!(
            runtime.trace_snapshot().is_some(),
            "the FAD runtime must be alive before CASS cleanup"
        );
        assert!(crate::shutdown_thread_local_bridge_runtimes());
        assert!(
            runtime.trace_snapshot().is_none(),
            "CASS cleanup must destroy FAD's cached runtime before thread exit"
        );
        assert!(
            crate::shutdown_thread_local_bridge_runtimes(),
            "cleanup must be idempotent when the caches are empty"
        );
    }

    #[test]
    fn sqlite_export_cleanup_destroys_fad_runtime_and_allows_recreation() -> anyhow::Result<()> {
        let (connection, runtime) = connection_with_observed_runtime()?;
        drop(connection);
        let first_runtime = weak_worker_runtime_handle(runtime)?;
        assert_fad_runtime_drained(&first_runtime);

        // This real query must work after cleanup, with a fresh live runtime;
        // the previously retired runtime must remain unavailable.
        let (connection, runtime) = connection_with_observed_runtime()?;
        drop(connection);
        let second_runtime = weak_worker_runtime_handle(runtime)?;
        assert!(first_runtime.trace_snapshot().is_none());
        assert_fad_runtime_drained(&second_runtime);
        Ok(())
    }

    #[test]
    fn sqlite_export_cleanup_destroys_fad_runtime_after_failed_read() -> anyhow::Result<()> {
        let (connection, runtime) = connection_with_observed_runtime()?;
        let read = connection.query_row_map("SELECT body FROM missing_messages", &[], |row| {
            row.get_typed::<String>(0)
        });
        assert!(read.is_err(), "the database read must actually fail");
        drop(connection);
        let runtime = weak_worker_runtime_handle(runtime)?;
        assert_fad_runtime_drained(&runtime);
        Ok(())
    }

    #[test]
    fn parent_cache_reads_session_v2_and_preserves_wal_bytes() -> anyhow::Result<()> {
        use super::{OpenCodeParentCache, metadata_parent_id_state};
        use crate::franken_sync::Connection as FrankenConnection;
        use serde_json::json;

        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("opencode.db");
        let wal_path = dir.path().join("opencode.db-wal");
        let shm_path = dir.path().join("opencode.db-shm");

        let writer = FrankenConnection::open(db_path.to_string_lossy().as_ref())?;
        writer.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE session_v2 (
                 id TEXT PRIMARY KEY,
                 parent_id TEXT,
                 title TEXT
             );
             INSERT INTO session_v2 VALUES ('ses_root', NULL, 'Root');
             INSERT INTO session_v2 VALUES ('ses_child', 'ses_root', 'Child');
             INSERT INTO session_v2 VALUES ('ses_blank', '   ', 'Blank Parent');",
        )?;
        let db_before = std::fs::read(&db_path)?;
        let wal_before = std::fs::read(&wal_path)?;
        let shm_before = std::fs::read(&shm_path).ok();
        assert!(wal_before.len() > 32, "expected uncheckpointed WAL frames");

        let mut cache = OpenCodeParentCache::default();
        let root_path = db_path.join("ses_root");
        let child_path = db_path.join("ses_child");
        let blank_path = db_path.join("ses_blank");
        assert_eq!(
            cache.lookup_for_source(&root_path, Some("ses_root"), None),
            Some(None)
        );
        assert_eq!(
            cache.lookup_for_source(&child_path, Some("ses_child"), None),
            Some(Some("ses_root".to_string()))
        );
        assert_eq!(
            cache.lookup_for_source(&blank_path, Some("ses_blank"), None),
            Some(None)
        );

        assert_eq!(
            std::fs::read(&db_path)?,
            db_before,
            "read-only parent_id lookup must not mutate opencode.db"
        );
        assert_eq!(
            std::fs::read(&wal_path)?,
            wal_before,
            "read-only parent_id lookup must not checkpoint or mutate opencode.db-wal"
        );
        assert_eq!(
            std::fs::read(&shm_path).ok(),
            shm_before,
            "read-only parent_id lookup must not mutate opencode.db-shm"
        );

        assert_eq!(
            metadata_parent_id_state(&json!({"session_id": "ses_root"})),
            None
        );
        assert_eq!(
            metadata_parent_id_state(&json!({"session_id": "ses_root", "parent_id": null})),
            Some(None)
        );
        assert_eq!(
            metadata_parent_id_state(&json!({"session_id": "ses_child", "parent_id": "ses_root"})),
            Some(Some("ses_root"))
        );

        writer.close()?;
        Ok(())
    }

    #[test]
    fn parent_cache_reads_legacy_json_parent_id() -> anyhow::Result<()> {
        use super::OpenCodeParentCache;

        let dir = tempfile::tempdir()?;
        let root_file = dir.path().join("ses_root.json");
        let child_file = dir.path().join("ses_child.json");
        std::fs::write(&root_file, r#"{"id":"ses_root","projectID":"proj"}"#)?;
        std::fs::write(
            &child_file,
            r#"{"id":"ses_child","projectID":"proj","parentID":"ses_root"}"#,
        )?;

        let mut cache = OpenCodeParentCache::default();
        assert_eq!(
            cache.lookup_for_source(&root_file, Some("ses_root"), None),
            Some(None)
        );
        assert_eq!(
            cache.lookup_for_source(&child_file, Some("ses_child"), None),
            Some(Some("ses_root".to_string()))
        );
        Ok(())
    }
}

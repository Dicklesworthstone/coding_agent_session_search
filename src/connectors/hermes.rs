//! Hermes homes and their independent named-profile session stores.
//!
//! FAD owns SQLite parsing. CASS supplies the same bounded store discovery to
//! indexing, raw-source capture and watch/retry scans, and gives named profiles
//! store-qualified identities before they reach the archive's uniqueness key.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use base64::prelude::*;
use franken_agent_detection::HermesSessionDigest;
use franken_agent_detection::connectors::{SourceCompletion, SourceScanHooks};
use serde_json::Value;

use super::codex::path_policy::ScanExclusions;
use super::{
    Connector, DetectionResult, DiscoveredSourceFile, DiscoveredSourceRole, NormalizedConversation,
    ScanContext, ScanRoot,
};

#[derive(Default)]
pub struct HermesConnector;

struct HermesStore {
    root: ScanRoot,
    database: PathBuf,
    physical_database: PathBuf,
    profile: Option<String>,
}

/// The ingest record's field for the sessions it covers.
const SESSIONS_FIELD: &str = "hermes_sessions";

/// A record holds 22 bytes a session, and the watch ledger refuses one over
/// 256 KiB. A larger store is still skipped while unchanged, and read in full
/// when it changes.
const MAX_RECORDED_SESSIONS: usize = 8_192;

/// What the ingest ledger and one scan tell each other about the sessions in
/// the store being read (#618).
///
/// The scan's caller owns this. On admitting a store the ledger offers the
/// sessions its record covers; the scan reads only the others, and leaves
/// what it found here for the completion hook to record.
#[derive(Default)]
pub(crate) struct SessionReuse {
    known: HashSet<HermesSessionDigest>,
    found: Option<FoundSessions>,
}

struct FoundSessions {
    digests: Option<Vec<HermesSessionDigest>>,
    reused: usize,
    /// The store was written while it was read. Its sessions were delivered
    /// at least as new as their digests, so those stand; the store itself
    /// cannot be certified.
    store_moved: bool,
}

impl SessionReuse {
    /// Offer the sessions `record` covers, or none: every session is then
    /// read. A record made by another parser covers nothing, and one still
    /// owed a raw capture has its store read in full again.
    pub(crate) fn offer(&mut self, record: Option<&str>, producer_contract: &str) {
        self.found = None;
        self.known = record
            .and_then(|record| serde_json::from_str::<Value>(record).ok())
            .filter(|record| {
                record["producer_contract"].as_str() == Some(producer_contract)
                    && record["raw_capture_pending"] != true
            })
            .and_then(|record| decode_digests(record[SESSIONS_FIELD].as_str()?))
            .unwrap_or_default();
    }

    /// Whether the store just read holds sessions the ledger already covers.
    /// With nothing delivered, that is a complete read of an unchanged set of
    /// sessions; without any, it is an empty store and certifies nothing.
    pub(crate) fn reused_any(&self) -> bool {
        self.found.as_ref().is_some_and(|found| found.reused > 0)
    }

    pub(crate) fn store_moved(&self) -> bool {
        self.found.as_ref().is_some_and(|found| found.store_moved)
    }

    /// Add the sessions just read to their store's record.
    pub(crate) fn record_in(&self, record: &mut Value) {
        if let Some(digests) = self
            .found
            .as_ref()
            .and_then(|found| found.digests.as_ref())
            .filter(|digests| digests.len() <= MAX_RECORDED_SESSIONS)
        {
            record[SESSIONS_FIELD] = BASE64_STANDARD_NO_PAD.encode(digests.concat()).into();
        }
    }

    /// A record of the sessions just read, for when their store changed
    /// meanwhile and cannot be certified. No store ever matches it, but it
    /// names its own: `forget --reinclude` finds a source's records by path.
    pub(crate) fn uncertified_record(
        &self,
        database: &Path,
        producer_contract: &str,
    ) -> Option<Value> {
        let mut record = serde_json::json!({
            "primary": {"path": database.to_str()?, "changed": true},
            "dependencies": [],
            "producer_contract": producer_contract,
        });
        self.record_in(&mut record);
        record.get(SESSIONS_FIELD).is_some().then_some(record)
    }
}

fn decode_digests(encoded: &str) -> Option<HashSet<HermesSessionDigest>> {
    let bytes = BASE64_STANDARD_NO_PAD.decode(encoded).ok()?;
    let (digests, rest) = bytes.as_chunks::<{ size_of::<HermesSessionDigest>() }>();
    rest.is_empty().then(|| digests.iter().copied().collect())
}

/// Scan with source boundaries. A Hermes scan also gets the ledger's view of
/// the sessions in each store.
pub(crate) fn scan_with_session_reuse(
    connector: &dyn Connector,
    connector_name: &str,
    ctx: &ScanContext,
    sessions: &RefCell<SessionReuse>,
    hooks: &mut SourceScanHooks<'_>,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    if connector_name == "hermes" {
        HermesConnector::scan_stores(ctx, Some(sessions), hooks, on_conversation)
    } else {
        connector.scan_with_source_boundaries(ctx, hooks, on_conversation)
    }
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

    /// One source per store: the host's ledger can skip a store whose
    /// database, WAL and directory are unchanged before any query, and a store
    /// is certified complete only if none of them changed while it was read.
    /// Given `sessions`, a store that did change is read only for the sessions
    /// the ledger does not cover, and one written during its read completes
    /// too: `sessions` then says that only its sessions can be recorded.
    fn scan_stores(
        ctx: &ScanContext,
        sessions: Option<&RefCell<SessionReuse>>,
        hooks: &mut SourceScanHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let exclusions = ScanExclusions::from_env();
        for store in Self::stores(ctx, &exclusions)? {
            if let Some(tick) = &ctx.progress_tick {
                tick();
            }
            let (database, sidecars) = store_sources(&store)?;
            if !hooks.should_scan(&database) {
                continue;
            }
            let required_sidecars: Vec<_> = sidecars
                .into_iter()
                .filter(|sidecar| sidecar.required_for_reconstruction)
                .collect();
            let directory_before = directory_modified(&store.physical_database);
            let known = sessions
                .map(|sessions| std::mem::take(&mut sessions.borrow_mut().known))
                .unwrap_or_default();
            // This reads every session, whatever its age. A newly discovered
            // profile can hold history older than CASS's global watermark, and
            // session start/end times do not advance on every WAL commit.
            // A conversation dropped below means this read did not cover the
            // store as observed; never certify it.
            let mut dropped = false;
            let mut conversations_emitted = 0_usize;
            let mut delivery_failed = false;
            let mut emit = |mut conversation: NormalizedConversation| -> Result<()> {
                if exclusions.excludes(&conversation.source_path) {
                    dropped = true;
                    return Ok(());
                }
                conversation.metadata["profile"] =
                    serde_json::json!(store.profile.as_deref().unwrap_or("default"));
                if store.profile.is_some()
                    && let Some(session_id) = conversation.metadata["session_id"]
                        .as_str()
                        .map(str::to_owned)
                {
                    // CASS keys by (source, agent, external_id), not by path.
                    // A physical-store namespace also separates equal profile
                    // names in separately configured homes. FAD main now
                    // pre-qualifies external_id as profile/{name}/{id}, so the
                    // raw session id comes from metadata, not external_id.
                    conversation.external_id =
                        Some(qualified_profile_id(&store.physical_database, &session_id));
                }
                if let Err(error) = on_conversation(conversation) {
                    delivery_failed = true;
                    return Err(error);
                }
                conversations_emitted += 1;
                Ok(())
            };
            let read = match franken_agent_detection::HermesConnector::read_store(
                &store.database,
                &known,
                &mut emit,
            ) {
                Ok(read) => read,
                Err(error) => {
                    // FAD main propagates a refused delivery out of read_store
                    // (emit(conversation)?), so distinguish it from a store
                    // read failure: a refused delivery must fail the scan, as
                    // the pre-callback API did, while an unreadable store lets
                    // the other stores proceed and is retried next scan.
                    if delivery_failed {
                        return Err(error);
                    }
                    tracing::warn!(
                        database = %store.database.display(),
                        "could not read a Hermes store: {error:#}"
                    );
                    continue;
                }
            };
            // A session that failed to parse keeps its digest out of `read`,
            // so the next read retries it; the store was not fully covered.
            if let Some(failure) = read.failure {
                tracing::warn!(
                    database = %store.database.display(),
                    "hermes store read was partial: {failure:#}"
                );
                dropped = true;
            }
            tracing::info!(
                database = %store.database.display(),
                parsed = conversations_emitted,
                reused = read.reused,
                "hermes_store_read"
            );
            if hooks.on_source_complete.is_none() || dropped {
                continue;
            }
            let store_moved =
                !store_unchanged(&store, &database, &required_sidecars, directory_before)?;
            if let Some(sessions) = sessions {
                sessions.borrow_mut().found = Some(FoundSessions {
                    digests: read.digests,
                    reused: read.reused,
                    store_moved,
                });
            } else if store_moved {
                continue;
            }
            hooks.complete(&SourceCompletion {
                source: database,
                required_sidecars,
                conversations_emitted,
            })?;
        }
        Ok(())
    }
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

pub(crate) fn sidecar_path(database: &Path, suffix: &str) -> PathBuf {
    let mut path = database.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

/// One store's SQLite database and its present sidecars, observed now.
/// Discovery and the source-boundary scan describe a store identically.
fn store_sources(store: &HermesStore) -> Result<(DiscoveredSourceFile, Vec<DiscoveredSourceFile>)> {
    // Capture a physical SQLite bundle under its containing directory.
    // Exact DB/WAL selections are siblings, and a file or directory
    // alias can put the real WAL outside the selected lexical root.
    // Admission above still checks both spellings before this rewrite.
    let capture_root = store.root.with_path(
        store
            .physical_database
            .parent()
            .context("Hermes database has no containing directory")?
            .to_path_buf(),
    );
    let database = DiscoveredSourceFile::new(
        "hermes",
        &capture_root,
        store.physical_database.clone(),
        DiscoveredSourceRole::SqliteDatabase,
        true,
    )
    .with_fs_metadata();
    // Committed messages can live only in the WAL. SHM is useful
    // metadata, but is not required to reconstruct the conversation.
    let mut sidecars = Vec::new();
    for (suffix, required) in [("-wal", true), ("-shm", false)] {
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
    Ok((database, sidecars))
}

fn directory_modified(database: &Path) -> Option<SystemTime> {
    fs::metadata(database.parent()?).ok()?.modified().ok()
}

fn same_observation(left: &DiscoveredSourceFile, right: &DiscoveredSourceFile) -> bool {
    left.provider_slug == right.provider_slug
        && left.source_path == right.source_path
        && left.role == right.role
        && left.origin == right.origin
        && left.platform == right.platform
        && left.size_bytes == right.size_bytes
        && left.modified_at_ms == right.modified_at_ms
}

/// Whether a store read from these observations is still exactly them: the
/// database, the set of required sidecars (a WAL that appeared or vanished)
/// and each one's size and mtime, and the containing directory, which also
/// covers a rollback journal. Anything else leaves the store eligible for the
/// next scan rather than certifying a read of moving data.
fn store_unchanged(
    store: &HermesStore,
    database: &DiscoveredSourceFile,
    required_sidecars: &[DiscoveredSourceFile],
    directory_before: Option<SystemTime>,
) -> Result<bool> {
    let (database_after, sidecars_after) = store_sources(store)?;
    let required_after: Vec<_> = sidecars_after
        .iter()
        .filter(|sidecar| sidecar.required_for_reconstruction)
        .collect();
    let observed = |source: &DiscoveredSourceFile| {
        source.size_bytes.is_some() && source.modified_at_ms.is_some()
    };
    Ok(observed(database)
        && same_observation(database, &database_after)
        && !database.fs_metadata_changed()
        && required_after.len() == required_sidecars.len()
        && required_sidecars.iter().all(|before| {
            observed(before)
                && required_after
                    .iter()
                    .any(|after| same_observation(before, after))
                && !before.fs_metadata_changed()
        })
        && directory_before.is_some()
        && directory_modified(&store.physical_database) == directory_before)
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
            let (database, sidecars) = store_sources(&store)?;
            sources.push(database);
            sources.extend(sidecars);
        }
        Ok(sources)
    }

    fn supports_source_boundaries(&self) -> bool {
        true
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        self.scan_with_callback(ctx, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })?;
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
        Self::scan_stores(ctx, None, hooks, on_conversation)
    }
}

/// A store as current Hermes writes it: message rows have ids, and rewriting
/// one advances its session's revision. One user message per session.
#[cfg(test)]
pub(crate) fn write_test_store(database: &Path, sessions: &[&str]) -> Result<()> {
    fs::create_dir_all(database.parent().context("store directory")?)?;
    change_test_store(
        database,
        "CREATE TABLE sessions (
             id TEXT PRIMARY KEY, source TEXT, model TEXT, title TEXT,
             parent_session_id TEXT, started_at REAL, ended_at REAL, end_reason TEXT,
             message_count INTEGER, tool_call_count INTEGER,
             input_tokens INTEGER, output_tokens INTEGER,
             transcript_revision INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE messages (
             id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, role TEXT,
             content TEXT, tool_calls TEXT, tool_name TEXT, tool_call_id TEXT,
             reasoning TEXT, timestamp REAL
         );
         CREATE TRIGGER messages_transcript_revision_update
         AFTER UPDATE OF role, content, tool_calls, tool_call_id, tool_name, reasoning
         ON messages
         BEGIN
             UPDATE sessions SET transcript_revision = transcript_revision + 1
             WHERE id = new.session_id;
         END;",
    )?;
    for session in sessions {
        change_test_store(
            database,
            &format!(
                "INSERT INTO sessions (id, title, started_at) VALUES ('{session}', '{session}', 1700000000.0);
                 INSERT INTO messages (session_id, role, content, timestamp)
                 VALUES ('{session}', 'user', '{session} first', 1700000001.0);"
            ),
        )?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn change_test_store(database: &Path, sql: &str) -> Result<()> {
    let store = crate::franken_sync::Connection::open(database.to_string_lossy())?;
    store.execute_batch(sql)?;
    store.close()?;
    Ok(())
}

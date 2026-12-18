//! Hermes homes and their independent named-profile session stores.
//!
//! FAD owns SQLite parsing. CASS supplies the same bounded store discovery to
//! indexing, raw-source capture and watch/retry scans, and gives named profiles
//! store-qualified identities before they reach the archive's uniqueness key.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use franken_agent_detection::connectors::{SourceCompletion, SourceScanHooks};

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

    /// One source per store: the host's ledger can skip a store whose
    /// database, WAL and directory are unchanged before any query, and a store
    /// is certified complete only if none of them changed while it was read.
    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceScanHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let exclusions = ScanExclusions::from_env();
        let inner = franken_agent_detection::HermesConnector::new();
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
            let mut conversations_emitted = 0_usize;
            let mut selected = ctx.clone();
            selected.data_dir.clone_from(&store.database);
            selected.scan_roots = vec![store.root.with_path(store.database.clone())];
            if store
                .database
                .extension()
                .is_none_or(|extension| extension != "db")
            {
                // Only the matching, existing HERMES_SQLITE_DB override can
                // admit a non-.db file above. The pinned FAD parser exposes
                // that filename through its default resolver, not file roots.
                anyhow::ensure!(
                    nonempty_env_path("HERMES_SQLITE_DB").as_ref() == Some(&store.database),
                    "Hermes database override changed during discovery"
                );
                selected.data_dir = PathBuf::new();
                selected.scan_roots.clear();
            }
            // A newly discovered profile can hold history older than CASS's
            // global watermark. Session start/end times also do not advance on
            // every WAL commit. Reconcile complete selected stores; exact
            // DB/sidecar watch events still read only their owning store.
            selected.since_ts = None;
            // A conversation dropped below means this read did not cover the
            // store as observed; never certify it.
            let mut dropped = false;
            for mut conversation in inner.scan(&selected)? {
                // Retain exact scope if an environment-selected file vanishes
                // while FAD resolves its historical default fallback.
                if conversation.source_path.parent() != Some(store.database.as_path()) {
                    dropped = true;
                    continue;
                }
                if exclusions.excludes(&conversation.source_path) {
                    dropped = true;
                    continue;
                }
                conversation.metadata["profile"] =
                    serde_json::json!(store.profile.as_deref().unwrap_or("default"));
                if store.profile.is_some()
                    && let Some(session_id) = conversation.external_id.as_deref()
                {
                    // CASS keys by (source, agent, external_id), not by path.
                    // A physical-store namespace also separates equal profile
                    // names in separately configured homes. Keep the native ID
                    // in metadata and in the logical database source handle.
                    conversation.external_id =
                        Some(qualified_profile_id(&store.physical_database, session_id));
                }
                on_conversation(conversation)?;
                conversations_emitted += 1;
            }
            if hooks.on_source_complete.is_some()
                && !dropped
                && store_unchanged(&store, &database, &required_sidecars, directory_before)?
            {
                hooks.complete(&SourceCompletion {
                    source: database,
                    required_sidecars,
                    conversations_emitted,
                })?;
            }
        }
        Ok(())
    }
}

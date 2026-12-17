//! Opt-in, retained global vector retrieval using the production semantic path.
//!
//! Models, vectors and filter maps are loaded once per semantic epoch. Strict
//! archive reads and local model loaders never start writers or downloads. File
//! witnesses detect ordinary publication/replacement and same-size writes; they
//! are change detectors, not an immutable corpus-generation certificate.
//! Explicit external selection uses the same strict admission and consent as
//! one-shot search. Its HTTP provider is retained, not a local inference model.

use std::collections::BTreeMap;
use std::fs::{File, Metadata};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, ensure};
use coding_agent_search::search::embedder::Embedder;
use coding_agent_search::search::external_embedder::ExternalEmbeddingConfig;
use coding_agent_search::search::fastembed_embedder::FastEmbedder;
use coding_agent_search::search::hash_embedder::HashEmbedder;
use coding_agent_search::search::model_manager::{
    covered_semantic_record, load_hash_semantic_context_strict,
    load_semantic_context_for_embedder_strict,
};
use coding_agent_search::search::privacy::PrivacyError;
use coding_agent_search::search::query::{
    FieldMask, SearchClient, SearchClientOptions, SearchFilters, SearchHit, SemanticTierMode,
    rrf_fuse_hits_with_coverage,
};
use coding_agent_search::search::semantic_coverage::semantic_coverage_generation;
use coding_agent_search::search::semantic_manifest::{
    SemanticCurrentPointerV1, SemanticManifest, SemanticShardManifest,
};
use coding_agent_search::search::vector_index::{SemanticCoverageSnapshot, vector_index_path};
use coding_agent_search::sources::provenance::SourceFilter;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Session;
use super::protocol::{self, Filters};

#[path = "hybrid_completion.rs"]
mod completion;

const MAX_GUARDED_FILES: usize = 4096;
const MAX_SHARD_MANIFEST_BYTES: u64 = 1024 * 1024;
const NATIVE_ANN_UNAVAILABLE: &str = "persistent_native_ann_requires_reclaimable_owners";
const MAX_ADMISSION_BACKOFF_SECS: u64 = 30;

/// Bound repeated cold admission after missing/corrupt assets or failed public
/// endpoint preflight. This is a per-worker retry gate, not a result cache or a
/// background retry task. It retains no query, credentials or reader owners.
#[derive(Default)]
struct AdmissionRetry {
    failures: u32,
    failed_at: Option<Instant>,
}

impl AdmissionRetry {
    fn failed(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        self.failed_at = Some(now);
    }

    fn retry_after_ms(&self, now: Instant) -> u64 {
        let Some(failed_at) = self.failed_at else {
            return 0;
        };
        let seconds =
            (1_u64 << self.failures.saturating_sub(1).min(5)).min(MAX_ADMISSION_BACKOFF_SECS);
        let remaining =
            Duration::from_secs(seconds).saturating_sub(now.saturating_duration_since(failed_at));
        // Round up: a sub-millisecond remainder must not look ready. The
        // duration is at most 30 seconds, even for a saturated failure counter.
        u64::try_from(remaining.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX)
    }
}

fn ann_metadata(requested: bool) -> Value {
    json!({
        "requested": requested, "used": false, "attempted": false, "stats": null,
        "unavailable_reason": requested.then_some(NATIVE_ANN_UNAVAILABLE),
        "detail": requested.then_some(
            "native ANN is disabled in the persistent service until its owners can be reclaimed"
        ),
    })
}

#[derive(Debug, Clone, Copy, clap::ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum EmbedderChoice {
    Minilm,
    MultilingualMinilm,
    Hash,
    /// Send queries to a consented endpoint; requires CASS_EXTERNAL_EMBEDDINGS=1.
    External,
}

impl EmbedderChoice {
    fn name(self) -> &'static str {
        match self {
            Self::Minilm => "minilm",
            Self::MultilingualMinilm => "multilingual-minilm",
            Self::Hash => "hash",
            Self::External => "external",
        }
    }

    fn id(self) -> Result<String> {
        match self {
            Self::Hash => Ok(HashEmbedder::default().id().to_owned()),
            Self::External => ExternalEmbeddingConfig::from_env()?
                .map(|config| config.identity())
                .ok_or_else(|| {
                    Refusal::Unavailable(
                        "external_disabled: set CASS_EXTERNAL_EMBEDDINGS=1 to consent to sending queries outside the process".into(),
                    )
                    .into()
                }),
            _ => FastEmbedder::config_for(self.name())
                .map(|config| config.embedder_id)
                .context("unknown configured semantic embedder"),
        }
    }

    fn local_model(self) -> bool {
        matches!(self, Self::Minilm | Self::MultilingualMinilm)
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    Semantic,
    #[default]
    Hybrid,
}

#[derive(Debug, thiserror::Error)]
enum Refusal {
    #[error(
        "semantic assets or archive changed; call reload or unload before retrying semantic retrieval"
    )]
    Changed,
    #[error(
        "semantic_admission_backoff: retry in {retry_after_ms} ms or unload/reload after resolving the failure; no semantic work was started; last failure: {reason}"
    )]
    AdmissionBackoff { retry_after_ms: u64, reason: String },
    #[error("semantic retrieval is unavailable: {0}")]
    Unavailable(String),
}

pub(super) fn error_kind(error: &anyhow::Error) -> &'static str {
    match error.downcast_ref::<Refusal>() {
        Some(Refusal::Changed) => "semantic_reload_required",
        Some(Refusal::Unavailable(_) | Refusal::AdmissionBackoff { .. }) => "semantic_unavailable",
        None => "semantic_search_failed",
    }
}

// The service retains the last failure for status and admission backoff.
// Bound it before retention, including a backoff prefix on later replies.
fn bounded_reason(mut reason: String) -> String {
    const MAX_BYTES: usize = 1024;
    if reason.len() > MAX_BYTES {
        reason.truncate(reason.floor_char_boundary(MAX_BYTES - 3));
        reason.push_str("...");
    }
    reason
}

/// Keep a handle as well as metadata so same-size path replacement is visible.
/// On Unix ctime also detects in-place writes whose mtime was restored.
#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    handle: same_file::Handle,
    bytes: u64,
    modified: SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl FileStamp {
    fn read(path: &Path) -> Result<Option<Self>> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let file = open_witness_file(path, &metadata)?;
        let opened = file.metadata()?;
        ensure!(
            same_metadata(&metadata, &opened),
            "semantic asset changed while opening its witness"
        );
        Ok(Some(Self {
            handle: same_file::Handle::from_file(file)?,
            bytes: opened.len(),
            modified: opened.modified()?,
            #[cfg(unix)]
            changed: {
                use std::os::unix::fs::MetadataExt;
                (opened.ctime(), opened.ctime_nsec())
            },
        }))
    }
}

/// Open without waiting on a replacement FIFO or following a replacement
/// symlink. The pathname can change after the caller's metadata observation,
/// so both that observation and the opened descriptor must be regular files.
fn open_witness_file(path: &Path, metadata: &Metadata) -> Result<File> {
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "semantic service requires regular, non-symlink asset files: {}",
        path.display()
    );
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    ensure!(
        opened.is_file() && !opened.file_type().is_symlink(),
        "semantic service witness descriptor must be a regular, non-symlink file: {}",
        path.display()
    );
    Ok(file)
}

fn archive_identity(path: &Path) -> Result<same_file::Handle> {
    let metadata = std::fs::symlink_metadata(path)?;
    let file = open_witness_file(path, &metadata)?;
    Ok(same_file::Handle::from_file(file)?)
}

fn same_metadata(left: &Metadata, right: &Metadata) -> bool {
    let same_contents = left.len() == right.len() && left.modified().ok() == right.modified().ok();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        same_contents
            && (left.dev(), left.ino(), left.ctime(), left.ctime_nsec())
                == (right.dev(), right.ino(), right.ctime(), right.ctime_nsec())
    }
    #[cfg(not(unix))]
    {
        same_contents
    }
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

#[derive(Default)]
struct AssetGuard(
    BTreeMap<PathBuf, Option<FileStamp>>,
    Option<(PathBuf, same_file::Handle)>,
);

impl AssetGuard {
    fn add(&mut self, path: PathBuf) -> Result<()> {
        ensure!(
            self.0.len() < MAX_GUARDED_FILES,
            "semantic service asset witness limit exceeded"
        );
        let stamp = FileStamp::read(&path)?;
        self.0.insert(path, stamp);
        Ok(())
    }

    fn vector(&mut self, path: PathBuf) -> Result<()> {
        self.add(suffixed(&path, ".wal"))?;
        self.add(path)
    }

    fn capture(config: &Configuration, db: &Path, embedder_id: &str) -> Result<Self> {
        let data_dir = &config.data_dir;
        let mut guard = Self::default();
        // A coverage certificate proves vector ownership. It cannot authorize
        // another HTTP request after the external publication changed.
        let external = matches!(config.embedder, EmbedderChoice::External);
        if external {
            guard.add(SemanticManifest::path(data_dir))?;
        }
        if let Some((record, certificate)) =
            covered_semantic_record(data_dir, embedder_id).map_err(Refusal::Unavailable)?
        {
            guard.1 = Some((db.to_path_buf(), archive_identity(db)?));
            guard.add(SemanticCurrentPointerV1::path(data_dir))?;
            guard.vector(data_dir.join(record.index_path))?;
            guard.add(data_dir.join(certificate.parent_path))?;
            guard.check()?;
            return Ok(guard);
        }
        if !external {
            guard.add(SemanticManifest::path(data_dir))?;
        }
        for path in [
            db.to_path_buf(),
            suffixed(db, "-wal"),
            suffixed(db, "-journal"),
            SemanticShardManifest::path(data_dir),
            SemanticCurrentPointerV1::path(data_dir),
        ] {
            guard.add(path)?;
        }
        guard.vector(vector_index_path(data_dir, embedder_id))?;
        let shard_path = SemanticShardManifest::path(data_dir);
        if let Some(Some(stamp)) = guard.0.get(&shard_path) {
            ensure!(
                stamp.bytes <= MAX_SHARD_MANIFEST_BYTES,
                "semantic shard manifest exceeds 1 MiB"
            );
            if let Some(manifest) = SemanticShardManifest::load(data_dir)? {
                for shard in manifest
                    .shards
                    .iter()
                    .filter(|shard| shard.embedder_id == embedder_id)
                {
                    let resolve = |recorded: &str| -> Result<PathBuf> {
                        let path = Path::new(recorded);
                        ensure!(
                            !recorded.is_empty()
                                && path
                                    .components()
                                    .all(|component| matches!(component, Component::Normal(_))),
                            "semantic shard asset path must stay inside the configured data directory"
                        );
                        Ok(data_dir.join(path))
                    };
                    guard.vector(resolve(&shard.index_path)?)?;
                }
            }
        }
        guard.check()?;
        Ok(guard)
    }

    fn check(&self) -> Result<()> {
        if let Some((path, expected)) = &self.1
            && archive_identity(path).ok().as_ref() != Some(expected)
        {
            return Err(Refusal::Changed.into());
        }
        for (path, expected) in &self.0 {
            if FileStamp::read(path).ok().as_ref() != Some(expected) {
                return Err(Refusal::Changed.into());
            }
        }
        Ok(())
    }
}

struct Configuration {
    data_dir: PathBuf,
    embedder: EmbedderChoice,
}

#[derive(Default)]
pub(super) struct Semantic {
    config: Option<Configuration>,
    client: Option<SearchClient>,
    active_identity: Option<String>,
    guard: AssetGuard,
    requires_reload: bool,
    load_attempts: u64,
    successful_loads: u64,
    calls_completed: u64,
    queries_attempted: u64,
    last_failure: Option<String>,
    admission_retry: AdmissionRetry,
}

impl Semantic {
    pub(super) fn new(data_dir: PathBuf, embedder: EmbedderChoice) -> Self {
        Self {
            config: Some(Configuration { data_dir, embedder }),
            ..Self::default()
        }
    }

    pub(super) fn enabled(&self) -> bool {
        self.config.is_some()
    }

    /// Startup selection only, not a consent/configuration probe or HTTP call.
    pub(super) fn external_selected(&self) -> bool {
        self.config
            .as_ref()
            .is_some_and(|config| matches!(config.embedder, EmbedderChoice::External))
    }

    pub(super) fn loaded(&self) -> bool {
        self.client.is_some()
    }

    pub(super) fn model_loaded(&self) -> bool {
        self.loaded()
            && self
                .config
                .as_ref()
                .is_some_and(|config| config.embedder.local_model())
    }

    pub(super) fn archive_access_attempted(&self) -> bool {
        self.load_attempts != 0
    }

    pub(super) fn unload(&mut self) {
        drop(self.client.take());
        self.active_identity = None;
        self.guard = AssetGuard::default();
        self.requires_reload = false;
        self.last_failure = None;
        self.admission_retry = AdmissionRetry::default();
    }

    pub(super) fn status(&self) -> Value {
        let coverage = self
            .client
            .as_ref()
            .and_then(SearchClient::semantic_coverage);
        let mut status = json!({
            "enabled": self.enabled(), "loaded": self.client.is_some(),
            "embedder": self.config.as_ref().map(|config| config.embedder),
            "embedder_id": self.active_identity,
            "neural": self.config.as_ref().and_then(|config| match config.embedder {
                EmbedderChoice::External => None,
                local => Some(local.local_model()),
            }),
            "external_provider_selected": self.external_selected(),
            "local_model_loaded": self.model_loaded(),
            "context_epoch": self.client.as_ref().map(|_| self.successful_loads),
            "load_attempts": self.load_attempts, "successful_loads": self.successful_loads,
            "calls_completed": self.calls_completed, "requires_reload": self.requires_reload,
            "queries_attempted": self.queries_attempted,
            "admission_retry": {
                "consecutive_failures": self.admission_retry.failures,
                "retry_after_ms": self.admission_retry.retry_after_ms(Instant::now()),
                "max_delay_ms": MAX_ADMISSION_BACKOFF_SECS * 1000,
                "automatic_retries": false,
            },
            "last_failure": self.last_failure, "change_detection": "file_identity_size_mtime_and_unix_ctime",
            "snapshot_policy": if coverage.is_some() { "retained_generation_with_transaction_verified_candidates" }
                else { "retained_assets_with_archive_change_checks" },
            "immutable_generation_certified": coverage.is_some(),
            "canonical_database_access_enabled": self.enabled(), "maintenance_performed": false,
            "ann_supported": false, "ann_unavailable_reason": NATIVE_ANN_UNAVAILABLE,
        });
        if let Some(coverage) = coverage {
            status["semantic_coverage_at_admission"] = json!(coverage);
        }
        status
    }

    /// Passive request admission precedes the shared reader pool. Known-unready
    /// semantic work must neither reserve capacity nor mask lexical fallback.
    fn admit_request(&self, now: Instant) -> Result<()> {
        if self.requires_reload {
            return Err(Refusal::Changed.into());
        }
        if self.client.is_none() {
            let retry_after_ms = self.admission_retry.retry_after_ms(now);
            if retry_after_ms != 0 {
                return Err(Refusal::AdmissionBackoff {
                    retry_after_ms,
                    reason: self
                        .last_failure
                        .clone()
                        .unwrap_or_else(|| "semantic admission failed".into()),
                }
                .into());
            }
        }
        Ok(())
    }

    fn ensure_loaded(&mut self, db: &Path) -> Result<()> {
        self.admit_request(Instant::now())?;
        if self.client.is_some() {
            self.check()?;
            // Only local providers can refresh a certified generation in
            // place. External publication changes require explicit admission.
            if self.external_selected() {
                return Ok(());
            }
            let generation = self
                .client
                .as_ref()
                .and_then(SearchClient::semantic_coverage)
                .map(|coverage| coverage.generation);
            if let (Some(generation), Some(config), Some(embedder_id)) = (
                generation,
                self.config.as_ref(),
                self.active_identity.as_deref(),
            ) && self.admission_retry.retry_after_ms(Instant::now()) == 0
                && let Ok(Some((_, certificate))) =
                    covered_semantic_record(&config.data_dir, embedder_id)
                && semantic_coverage_generation(&certificate) != generation
            {
                // Failed replacement admission keeps the verified old owners.
                // Their candidates still pass canonical validation per request.
                match self.load(db) {
                    Ok(()) => self.admission_retry = AdmissionRetry::default(),
                    Err(error) if error.is::<PrivacyError>() => return Err(error),
                    Err(error) => {
                        self.last_failure =
                            Some(bounded_reason(format!("semantic refresh: {error:#}")));
                        self.admission_retry.failed(Instant::now());
                    }
                }
            }
            return Ok(());
        }
        let result = self.load(db);
        if result.is_ok() {
            self.admission_retry = AdmissionRetry::default();
        } else {
            // Backoff starts after teardown of the unsuccessful load, not at
            // its start: a slow preflight must not consume its own retry delay.
            self.admission_retry.failed(Instant::now());
        }
        result
    }

    fn load(&mut self, db: &Path) -> Result<()> {
        let config = self
            .config
            .as_ref()
            .context("semantic service is disabled")?;
        self.load_attempts = self.load_attempts.saturating_add(1);
        // Resolve the external identity only on a semantic request. Startup,
        // status and ordinary lexical search must not consult endpoint consent
        // or credentials, much less construct a client or send public probes.
        let expected_id = config.embedder.id()?;
        let guard = AssetGuard::capture(config, db, &expected_id)?;
        let setup = match config.embedder {
            EmbedderChoice::Hash => load_hash_semantic_context_strict(&config.data_dir, db),
            _ => load_semantic_context_for_embedder_strict(
                &config.data_dir,
                db,
                config.embedder.name(),
            ),
        };
        let context = setup
            .context
            .ok_or_else(|| Refusal::Unavailable(setup.availability.summary()))?;
        ensure!(
            context.embedder.id() == expected_id,
            "semantic provider identity changed during admission; retry with a fixed configuration"
        );
        // Every retained artifact must have been witnessed before model_manager
        // selected/opened it. Unrecognized future layouts fail closed.
        for artifact in context
            .artifacts
            .iter()
            .chain(context.quality_artifact.iter())
        {
            ensure!(
                guard
                    .0
                    .get(artifact.fsvi_path())
                    .is_some_and(Option::is_some),
                "semantic artifact lacks a pre-admission file witness"
            );
            if let Some(parent) = artifact.parent_path() {
                ensure!(
                    guard.0.get(parent).is_some_and(Option::is_some),
                    "semantic parent proof lacks a pre-admission file witness"
                );
            }
        }
        let client = SearchClient::open_semantic(
            db,
            SearchClientOptions {
                enable_reload: false,
                enable_warm: false,
                strict_read_only: true,
            },
        )?
        .context("canonical semantic archive is missing")?;
        client.set_semantic_artifacts_context(
            context.embedder,
            context.artifacts,
            context.quality_artifact,
            context.filter_maps,
            context.roles,
        )?;
        client.set_title_search_config(
            &config.data_dir,
            coding_agent_search::search::title_fusion::TitleSearchConfig::from_env()?,
        )?;
        guard.check()?;
        self.client = Some(client);
        self.active_identity = Some(expected_id);
        self.guard = guard;
        self.successful_loads = self.successful_loads.saturating_add(1);
        self.last_failure = None;
        Ok(())
    }

    fn check(&mut self) -> Result<()> {
        if self.requires_reload || self.guard.check().is_err() {
            drop(self.client.take());
            self.active_identity = None;
            self.guard = AssetGuard::default();
            self.requires_reload = true;
            return Err(Refusal::Changed.into());
        }
        Ok(())
    }
}

fn search_filters(filters: Filters) -> SearchFilters {
    SearchFilters {
        agents: filters.agents.into_iter().collect(),
        workspaces: filters.workspaces.into_iter().collect(),
        source_filter: filters
            .source_id
            .map_or(SourceFilter::All, SourceFilter::SourceId),
        created_from: filters.created_from,
        created_to: filters.created_to,
        session_paths: Default::default(),
        root_prompts_only: false,
    }
}

impl Session {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn semantic_search(
        &mut self,
        query: &str,
        mode: Mode,
        approximate: bool,
        filters: Filters,
        limit: usize,
        offset: usize,
    ) -> Result<Value> {
        let result =
            self.semantic_search_with_readers(query, mode, approximate, filters, limit, offset);
        // Invalidation destroys the semantic owners, not the Session. An idle
        // failed worker must not keep the pool full until an explicit unload.
        // Wait for the entire attempt (including lexical fallback and local
        // temporary owners) to finish before releasing the shared slot. A
        // surviving lexical reader, reranker or semantic provider still owns it.
        if self.semantic.client.is_none() && self.client.is_none() && !self.refiner.loaded() {
            drop(self.reader_lease.take());
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn semantic_search_with_readers(
        &mut self,
        query: &str,
        mode: Mode,
        approximate: bool,
        filters: Filters,
        limit: usize,
        offset: usize,
    ) -> Result<Value> {
        let started = Instant::now();
        let previous_epoch = self
            .semantic
            .client
            .as_ref()
            .map(|_| self.semantic.successful_loads);
        let setup = self.semantic.admit_request(Instant::now()).and_then(|()| {
            let lease = if self.reader_lease.is_none() {
                self.acquire_reader_lease()?
            } else {
                None
            };
            let archive = self
                .archive
                .as_deref()
                .context("semantic search requires an explicit --db")?;
            let setup = self.semantic.ensure_loaded(archive);
            if setup.is_ok() && lease.is_some() {
                self.reader_lease = lease;
            } else {
                drop(lease);
            }
            setup
        });
        let setup_ms = started.elapsed().as_millis();
        // A refresh can replace a retained reader during setup. A failed
        // admission never queried the reader, even if it was loaded on entry.
        let reused = setup.is_ok() && previous_epoch == Some(self.semantic.successful_loads);
        let request = completion::Request {
            mode,
            limit,
            offset,
            approximate,
            semantic_reused: reused,
            semantic_setup_ms: setup_ms,
        };
        let started = Instant::now();
        // Independent retrieval introduces semantic candidates absent from the
        // lexical shortlist. Both legs use a bounded page candidate window.
        let window = (offset + limit + 1)
            .saturating_mul(3)
            .min(protocol::MAX_WINDOW);
        type SemanticPage = (Vec<SearchHit>, Value, Option<SemanticCoverageSnapshot>);
        let mut title_search = None;
        let semantic = setup.and_then(|()| -> Result<SemanticPage> {
            let client = self
                .semantic
                .client
                .as_ref()
                .context("semantic reader is not loaded")?;
            self.semantic.queries_attempted = self.semantic.queries_attempted.saturating_add(1);
            // The pinned native ANN backend leaks a data mapping during
            // graph admission. A persistent worker cannot honor unload
            // after that allocation. Keep both paths on exact search.
            let mask = FieldMask::new(false, true, true, false);
            let filters = search_filters(filters.clone());
            let outcome = if mode == Mode::Hybrid {
                client.search_semantic_for_fusion(
                    query,
                    filters,
                    window,
                    mask,
                    false,
                    SemanticTierMode::Single,
                )
            } else {
                client.search_semantic_with_metadata(
                    query,
                    filters,
                    limit + 1,
                    offset,
                    mask,
                    false,
                    SemanticTierMode::Single,
                )
            }?;
            let coding_agent_search::search::query::SemanticSearchOutcome {
                hits,
                ann_stats: stats,
                coverage,
                titles,
            } = outcome;
            ensure!(
                stats.is_none(),
                "exact semantic service unexpectedly invoked native ANN"
            );
            let metadata = ann_metadata(approximate);
            self.semantic.check()?;
            title_search = titles;
            self.semantic.calls_completed = self.semantic.calls_completed.saturating_add(1);
            Ok((hits, metadata, coverage))
        });
        let mut lexical_fallback = None;
        // Request-local ownership only: keep the already-paid native page until
        // the final semantic witness check, without cloning or caching its hits.
        let mut native_lexical_page = None;
        let (mut hits, realized, ann, lexical_degrade, coverage) = match semantic {
            Ok((semantic_hits, ann, coverage)) if mode == Mode::Hybrid => {
                let lexical_reused = self.client.is_some();
                let lexical_started = Instant::now();
                let lexical_setup = self.ensure_loaded();
                let lexical_setup_ms = lexical_started.elapsed().as_millis();
                let lexical_started = Instant::now();
                let lexical = lexical_setup.and_then(|()| {
                    self.client
                        .as_ref()
                        .context("lexical reader is not loaded")?
                        .search(
                            query,
                            search_filters(filters.clone()),
                            window,
                            0,
                            FieldMask::new(false, true, true, false),
                        )
                });
                let lexical_search_ms = lexical_started.elapsed().as_millis();
                // A successful semantic leg must not bypass the caller's
                // explicit lexical recovery grant. Recover only a Quill fuel
                // refusal, using the SAME candidate window, exact filters,
                // reader admission and whole-request watchdog as this fusion.
                // A successful empty Quill page remains authoritative.
                let lexical = lexical.or_else(|error| {
                    let page = self.lexical_recovery.recover(
                        self.archive.as_deref(),
                        error,
                        super::lexical_fallback::Search {
                            query,
                            filters: search_filters(filters),
                            limit: window,
                            offset: 0,
                        },
                    )?;
                    // Recovery drops its temporary archive client before
                    // returning. Keep its changed-backend receipt, not a
                    // claim that these candidates came from the Quill epoch.
                    lexical_fallback = Some(page.metadata);
                    Ok::<_, anyhow::Error>(page.hits)
                });
                match lexical {
                    Ok(lexical_hits) => {
                        ensure!(
                            lexical_hits.len() <= window,
                            "lexical candidate budget exceeded"
                        );
                        let fused = rrf_fuse_hits_with_coverage(
                            &lexical_hits,
                            &semantic_hits,
                            query,
                            limit + 1,
                            offset,
                            coverage.as_ref(),
                        );
                        // Only the independent pinned Quill page is reusable if
                        // the archive/vector witness later changes. Archive
                        // fallback results have no such snapshot guarantee.
                        if lexical_fallback.is_none() {
                            native_lexical_page = Some(completion::NativePage {
                                hits: lexical_hits,
                                window,
                                reader_epoch: self.successful_opens,
                                reader_reused: lexical_reused,
                                setup_ms: lexical_setup_ms,
                                search_ms: lexical_search_ms,
                            });
                        }
                        (fused, "hybrid", ann, None, coverage)
                    }
                    Err(error) if error.is::<PrivacyError>() => return Err(error),
                    Err(error) => (
                        semantic_hits
                            .into_iter()
                            .skip(offset)
                            .take(limit + 1)
                            .collect(),
                        "semantic",
                        ann,
                        Some(bounded_reason(format!("{error:#}"))),
                        coverage,
                    ),
                }
            }
            Ok((hits, ann, coverage)) => (hits, "semantic", ann, None, coverage),
            Err(error) => {
                // Privacy refusals apply to the entire read, even when only
                // SQLite carries a pending repair marker. Do not convert a
                // title admission refusal into successful lexical fallback.
                if error.is::<PrivacyError>() {
                    return Err(error);
                }
                let reason = bounded_reason(format!("{error:#}"));
                // Keep the original failure actionable during backoff rather
                // than replacing it with the retry gate's synthetic refusal.
                if !matches!(
                    error.downcast_ref::<Refusal>(),
                    Some(Refusal::AdmissionBackoff { .. })
                ) {
                    self.semantic.last_failure = Some(reason.clone());
                }
                if mode == Mode::Semantic {
                    return Err(error);
                }
                let lexical = self.search(query, filters, limit, offset)?;
                return completion::lexical_fallback(lexical, request, &error, reason);
            }
        };
        // Check again after the lexical leg before returning any fused result.
        // A changed archive never turns stale semantic coordinates into success.
        if let Err(error) = self.semantic.check() {
            // A second search could burn another full fuel allowance and lose
            // a native page that already succeeded. Complete from that page,
            // or refuse without replaying a failed/uncertified archive leg.
            let lexical_failure = lexical_degrade
                .as_deref()
                .or_else(|| lexical_fallback.as_ref()?.get("primary_error")?.as_str());
            // Invalid semantic/fused candidates are not part of the response.
            drop(hits);
            return completion::after_invalidation(
                self,
                error,
                native_lexical_page,
                request,
                lexical_failure,
            );
        }
        // The independent prefix is no longer needed after successful validation.
        drop(native_lexical_page);
        ensure!(
            hits.len() <= limit + 1,
            "semantic backend exceeded the requested page"
        );
        let has_next = hits.len() > limit;
        let next_offset = offset.checked_add(limit).filter(|next| {
            has_next
                && next
                    .checked_add(limit)
                    .and_then(|n| n.checked_add(1))
                    .is_some_and(|n| n <= protocol::MAX_WINDOW)
        });
        hits.truncate(limit);
        let hits = super::summarize_hits(hits)?;
        self.queries_completed = self.queries_completed.saturating_add(1);
        let mut reply = json!({
            "hits": hits, "count": hits.len(), "limit": limit, "offset": offset,
            "has_more": if has_next { Some(true) } else { None }, "next_offset": next_offset,
            "page_window_exhausted": has_next && next_offset.is_none(), "preview_only": true,
            "requested_mode": mode, "realized_mode": realized,
            "semantic_fallback_kind": null, "semantic_fallback_reason": null,
            "lexical_degrade_reason": lexical_degrade,
            "degraded": lexical_degrade.is_some() || lexical_fallback.is_some(),
            "lexical_backend": if realized == "hybrid" {
                Some(if lexical_fallback.is_some() { "frankensqlite" } else { "quill" })
            } else { None },
            "lexical_result_reader_epoch": if realized == "hybrid" && lexical_fallback.is_none() {
                Some(self.successful_opens)
            } else { None },
            "lexical_fallback": lexical_fallback,
            "semantic_reused": reused, "semantic_setup_ms": setup_ms, "search_ms": started.elapsed().as_millis(),
            "candidate_window_per_leg": if mode == Mode::Hybrid { window } else { limit + offset + 1 },
            "ann": ann, "snapshot": self.status(),
        });
        if let Some(coverage) = coverage {
            reply["semantic_coverage"] = json!(coverage);
        }
        if let Some(titles) = title_search {
            reply["title_search"] = json!(titles);
        }
        Ok(reply)
    }
}

#[cfg(test)]
#[path = "semantic_admission_tests.rs"]
mod admission_tests;

#[cfg(test)]
mod witness_tests {
    use super::*;

    #[test]
    fn absent_witness_stays_absent_without_creating_a_file() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("missing.fsvi");
        assert!(FileStamp::read(&path)?.is_none());
        assert!(archive_identity(&path).is_err());
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn archive_witness_tracks_identity_while_asset_witness_tracks_writes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("archive.db");
        std::fs::write(&path, b"original")?;
        let identity = archive_identity(&path)?;
        let stamp = FileStamp::read(&path)?.context("initial asset witness")?;
        assert_eq!(FileStamp::read(&path)?.as_ref(), Some(&stamp));

        // A checkpoint can change the database bytes without replacing its
        // identity. Immutable vector/parent assets have the stricter contract.
        std::fs::write(&path, b"checkpointed archive contents")?;
        assert_eq!(archive_identity(&path)?, identity);
        assert_ne!(FileStamp::read(&path)?.as_ref(), Some(&stamp));

        std::fs::rename(&path, root.path().join("retained.db"))?;
        std::fs::write(&path, b"replacement archive contents")?;
        assert_ne!(archive_identity(&path)?, identity);
        Ok(())
    }

    #[test]
    fn witness_rejects_a_directory_replacing_a_regular_file() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("asset");
        std::fs::write(&path, b"original")?;
        let metadata = std::fs::symlink_metadata(&path)?;
        std::fs::rename(&path, root.path().join("retained"))?;
        std::fs::create_dir(&path)?;
        assert!(open_witness_file(&path, &metadata).is_err());
        assert!(FileStamp::read(&path).is_err());
        assert!(archive_identity(&path).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn witness_rejects_a_symlink_to_the_retained_file_after_metadata() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("asset");
        let retained = root.path().join("retained");
        std::fs::write(&path, b"original")?;
        let metadata = std::fs::symlink_metadata(&path)?;
        std::fs::rename(&path, &retained)?;
        std::os::unix::fs::symlink(&retained, &path)?;
        // Following this link would recover the same inode and make an
        // identity-only database guard accept a now-forbidden pathname.
        assert!(open_witness_file(&path, &metadata).is_err());
        assert!(FileStamp::read(&path).is_err());
        assert!(archive_identity(&path).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn witness_rejects_a_fifo_after_metadata_without_waiting_for_a_writer() -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::sync::mpsc::{RecvTimeoutError, sync_channel};

        let root = tempfile::tempdir()?;
        let path = root.path().join("asset");
        std::fs::write(&path, b"original")?;
        let metadata = std::fs::symlink_metadata(&path)?;
        std::fs::rename(&path, root.path().join("retained"))?;
        ensure!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()?
                .success(),
            "create real FIFO fixture"
        );

        let worker_path = path.clone();
        let (sender, receiver) = sync_channel(1);
        let worker = std::thread::spawn(move || {
            let result = open_witness_file(&worker_path, &metadata).map(|_| ());
            let _ = sender.send(result);
        });
        let response = receiver.recv_timeout(Duration::from_secs(2));
        // A regression must fail without hanging the test process. Release a
        // blocking open only AFTER its no-writer deadline has already failed.
        let rescue = if matches!(&response, Err(RecvTimeoutError::Timeout)) {
            Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&path)?,
            )
        } else {
            None
        };
        worker.join().expect("witness reader panicked");
        drop(rescue);
        let result = response.context("semantic witness waited for a FIFO writer")?;
        assert!(
            result.is_err(),
            "FIFO descriptor was admitted as a regular asset"
        );
        assert!(FileStamp::read(&path).is_err());
        assert!(archive_identity(&path).is_err());
        Ok(())
    }
}

#[cfg(test)]
mod external_selection_tests {
    use super::super::{ServiceCli, ServiceCommand};
    use super::*;
    use clap::Parser;

    #[test]
    fn external_service_selection_is_explicit_and_requires_archive_coordinates() {
        let base = ["cass", "serve", "--stdio", "--data-dir", "missing-data"];
        let cli = ServiceCli::try_parse_from(base).unwrap();
        let ServiceCommand::Serve {
            semantic_embedder, ..
        } = cli.command;
        assert!(semantic_embedder.is_none());

        assert!(
            ServiceCli::try_parse_from(base.into_iter().chain(["--semantic-embedder", "external"]))
                .is_err()
        );
        let cli = ServiceCli::try_parse_from(base.into_iter().chain([
            "--db",
            "missing-data/agent_search.db",
            "--semantic-embedder",
            "external",
        ]))
        .unwrap();
        let ServiceCommand::Serve {
            semantic_embedder, ..
        } = cli.command;
        assert!(matches!(semantic_embedder, Some(EmbedderChoice::External)));
        assert!(
            ServiceCli::try_parse_from([
                "cass",
                "serve",
                "--stdio",
                "--index",
                "missing-index",
                "--db",
                "missing.db",
                "--semantic-embedder",
                "external",
            ])
            .is_err()
        );
    }

    #[test]
    fn external_status_and_unload_are_passive_and_do_not_claim_a_local_model() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("never-created");
        let mut semantic = Semantic::new(missing.clone(), EmbedderChoice::External);
        for _ in 0..2 {
            let status = semantic.status();
            assert_eq!(status["enabled"], true);
            assert_eq!(status["embedder"], "external");
            assert_eq!(status["external_provider_selected"], true);
            assert_eq!(status["loaded"], false);
            assert_eq!(status["local_model_loaded"], false);
            assert!(status["neural"].is_null());
            assert!(status["embedder_id"].is_null());
            assert_eq!(status["load_attempts"], 0);
            assert!(!semantic.model_loaded());
            semantic.unload();
        }
        assert!(!missing.exists());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn local_provider_selection_keeps_local_identities_and_metadata() {
        for choice in [
            EmbedderChoice::Hash,
            EmbedderChoice::Minilm,
            EmbedderChoice::MultilingualMinilm,
        ] {
            assert_ne!(choice.name(), "external");
            assert!(!choice.id().unwrap().starts_with("external-"));
            let semantic = Semantic::new(PathBuf::from("unused"), choice);
            assert_eq!(semantic.status()["external_provider_selected"], false);
            assert_eq!(semantic.status()["neural"], choice.local_model());
            assert!(!semantic.model_loaded());
        }
    }
}

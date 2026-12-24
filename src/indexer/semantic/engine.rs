use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::franken_sync::{
    SqliteValue,
    compat::{ConnectionExt, ParamValue, RowExt},
};
use anyhow::{Context, Result, bail, ensure};
use frankensearch::index::{
    HNSW_DEFAULT_EF_CONSTRUCTION as FS_HNSW_DEFAULT_EF_CONSTRUCTION,
    HNSW_DEFAULT_M as FS_HNSW_DEFAULT_M, HnswConfig as FsHnswConfig, HnswIndex as FsHnswIndex,
    Quantization as FsQuantization, VectorIndex as FsVectorIndex,
    VectorIndexWriter as FsVectorIndexWriter, wal_path_for as fsvi_wal_path_for,
};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use rayon::prelude::*;

use crate::indexer::memoization::{
    ContentAddressedMemoCache, MemoCacheAuditRecord, MemoContentHash, MemoKey, MemoLookup,
};
use crate::indexer::responsiveness;
use crate::indexer::semantic_progress::{
    SemanticProgressEvent, SemanticProgressFields, SemanticProgressSink,
};
use crate::model::conversation_packet::{ConversationPacket, ConversationPacketProvenance};
use crate::model::types::{Conversation, Message};
use crate::search::canonicalize::{canonicalize_for_embedding, content_hash, embedding_passages};
use crate::search::embedder::Embedder;
use crate::search::fastembed_embedder::{
    FastEmbedder, MINILM_VECTOR_SPACE_REVISION, MULTILINGUAL_MINILM_VECTOR_SPACE_REVISION,
};
use crate::search::hash_embedder::HashEmbedder;
use crate::search::policy::{CHUNKING_STRATEGY_VERSION, SEMANTIC_SCHEMA_VERSION, SemanticPolicy};
use crate::search::semantic_manifest::{
    ArtifactRecord, BuildCheckpoint, SemanticManifest, SemanticShardManifest, SemanticShardRecord,
    TierKind,
};
use crate::search::tantivy::{
    normalized_index_origin_host, normalized_index_origin_kind, normalized_index_source_id,
};
use crate::search::vector_index::{
    ROLE_USER, SemanticDocId, VECTOR_INDEX_DIR, role_code_from_str, vector_index_path,
};
use crate::storage::sqlite::FrankenStorage;

mod archive_stability;
mod coverage;
mod replay_cache;
mod retained_rows;
mod reuse_ids;
pub(crate) use archive_stability::CanonicalDocumentDigestHasher;
pub(in crate::indexer::semantic) use archive_stability::wal_has_valid_frames;
use coverage::validated_semantic_index_digest;
pub(in crate::indexer::semantic) use retained_rows::RetainedRows;
use retained_rows::SnapshotDocuments;
pub(in crate::indexer::semantic) use reuse_ids::CandidateIds;

pub(crate) use coverage::{
    SemanticBuildSnapshot, semantic_index_document_digest,
    semantic_index_document_digest_for_canonical_ids,
};

#[cfg(all(test, unix))]
mod coverage_tests;
#[cfg(test)]
mod gh525_tests;
#[cfg(test)]
mod shard_publication_tests;
#[cfg(test)]
mod snapshot_tests;

/// Default embedder batch size — the **maximum row count** per embed batch.
/// 128 is a sweet spot for short messages: big enough to amortize dispatch
/// overhead and keep the tensor kernels saturated. It is no longer the sole
/// bound on a batch: [`DEFAULT_SEMANTIC_EMBED_BATCH_CHAR_BUDGET`] additionally
/// caps `row_count × max_canonical_len` so a batch that happens to contain a
/// long message holds proportionally fewer rows (cass #309).
const DEFAULT_SEMANTIC_BATCH_SIZE: usize = 128;
/// Default per-batch canonical-character budget for length-aware embed
/// batching (cass #309). A fixed-size batch (128) padded to its longest member
/// makes the ONNX embedder allocate a `batch × max_seq²` attention tensor, so a
/// single long message in the batch blows RSS to multiple GB (#309 observed
/// 4.7–9.9 GB on a 67 MB corpus, flat RSS + 1000–1200% CPU = ort inference, not
/// FSVI staging). Capping `row_count × max_canonical_len ≤ this` bounds that
/// padded working set; with `MAX_EMBED_CHARS`-capped (~2 KB) messages the worst
/// case is ≈8 rows — the regime that embeds cleanly (<1 GB) in practice. Set
/// `CASS_SEMANTIC_EMBED_BATCH_CHAR_BUDGET=0` to disable (fixed `batch_size`
/// chunks, pre-#309 behavior).
const DEFAULT_SEMANTIC_EMBED_BATCH_CHAR_BUDGET: usize = 16 * 1024;
const DEFAULT_SEMANTIC_PREP_MEMO_CAPACITY: usize = 4_096;
const DEFAULT_SEMANTIC_EMBED_BATCH_WARN_AFTER_MS: u64 = 30_000;
const DEFAULT_SEMANTIC_EMBED_BATCH_FAIL_AFTER_MS: u64 = 300_000;
const DEFAULT_SEMANTIC_MAX_MESSAGES_PER_CHECKPOINT: usize = 10_000;
const DEFAULT_SEMANTIC_MAX_BYTES_PER_CHECKPOINT: u64 = 8 * 1024 * 1024;
const DEFAULT_SEMANTIC_RECONCILIATION_SCAN_CONVERSATIONS: usize = 64;
const SEMANTIC_PREP_MEMO_ALGORITHM: &str = "semantic_prepare_window";
const SEMANTIC_PREP_MEMO_VERSION: &str = "canonicalize_for_embedding:v2:stable-content-hash";
pub const HASH_VECTOR_SPACE_REVISION: &str = "hash-fnv1a-modular-v1:passages-v2";

/// Return the exact vector-space revision that is safe for a current embedder.
/// ID and dimension alone are insufficient because inference-engine changes
/// can preserve both while changing vector values.
pub fn expected_vector_space_revision(embedder_id: &str) -> Option<&'static str> {
    match embedder_id {
        "minilm-384" => Some(MINILM_VECTOR_SPACE_REVISION),
        "multilingual-minilm-384" => Some(MULTILINGUAL_MINILM_VECTOR_SPACE_REVISION),
        "fnv1a-384" => Some(HASH_VECTOR_SPACE_REVISION),
        id if crate::search::external_embedder::is_external_identity(id) => {
            Some(crate::search::external_embedder::EXTERNAL_VECTOR_SPACE_REVISION)
        }
        _ => None,
    }
}

fn resolved_env_usize(key: &str, default: usize) -> usize {
    dotenvy::var(key)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(default)
}

fn resolved_env_u64(key: &str, default: u64) -> u64 {
    dotenvy::var(key)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
}

fn resolved_default_batch_size() -> usize {
    dotenvy::var("CASS_SEMANTIC_BATCH_SIZE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_SEMANTIC_BATCH_SIZE)
}

fn resolved_semantic_prep_memo_capacity() -> usize {
    dotenvy::var("CASS_SEMANTIC_PREP_MEMO_CAPACITY")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_SEMANTIC_PREP_MEMO_CAPACITY)
}

pub fn effective_semantic_embed_batch_char_budget_for_mode(is_external: bool) -> usize {
    if let Ok(raw) = dotenvy::var("CASS_SEMANTIC_EMBED_BATCH_CHAR_BUDGET")
        && let Ok(parsed) = raw.parse::<usize>()
    {
        return parsed;
    }
    if is_external {
        // External HTTP providers enforce their own CASS_EXTERNAL_EMBEDDING_BATCH_SIZE
        // and CASS_EXTERNAL_EMBEDDING_MAX_REQUEST_BYTES budgets. Applying the local
        // CPU-ONNX 16 KiB padded-attention cap (#309) chops mixed-length windows down
        // to ~8-item HTTP requests and starves remote GPU servers (GH #599).
        return 0;
    }
    DEFAULT_SEMANTIC_EMBED_BATCH_CHAR_BUDGET
}

fn resolved_semantic_embed_batch_char_budget_for_embedder(embedder_id: &str) -> usize {
    effective_semantic_embed_batch_char_budget_for_mode(
        crate::search::external_embedder::is_external_identity(embedder_id),
    )
}

fn resolved_semantic_embed_batch_warn_after_ms() -> u64 {
    resolved_env_u64(
        "CASS_SEMANTIC_EMBED_BATCH_WARN_AFTER_MS",
        DEFAULT_SEMANTIC_EMBED_BATCH_WARN_AFTER_MS,
    )
}

fn resolved_semantic_embed_batch_fail_after_ms() -> u64 {
    resolved_env_u64(
        "CASS_SEMANTIC_EMBED_BATCH_FAIL_AFTER_MS",
        DEFAULT_SEMANTIC_EMBED_BATCH_FAIL_AFTER_MS,
    )
}

/// Opt in to the rayon-parallel canonicalize+hash prep step. **Default: OFF.**
///
/// The parallel path is kept because canonicalize+hash CAN dominate the
/// embedding wall-clock on pathological inputs (very long messages, costly
/// Unicode normalization). But criterion baselines captured under
/// `tests/artifacts/perf/2026-04-21-profile-run/baselines.md` showed a
/// 1.2×–2.3× **regression** on the hash embedder across every batch size
/// tested (2 000 messages, mixed markdown/code/unicode): rayon's per-task
/// scheduling overhead is larger than the per-message canonicalize+hash cost
/// when the embedder itself is cheap. For the production ONNX (MiniLM)
/// embedder, per-batch inference already dwarfs prep, so parallel prep never
/// buys meaningful wall-clock — the prep step is ≤ 1% of total embed time.
///
/// Set `CASS_SEMANTIC_PREP_PARALLEL=1` / `true` / `yes` / `on` to opt in.
fn parallel_prep_enabled() -> bool {
    env_truthy("CASS_SEMANTIC_PREP_PARALLEL")
}

fn saturating_u64_from_usize(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

fn saturating_u64_from_millis(value: u128) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

#[derive(Debug, Clone)]
pub struct EmbeddingInput {
    pub message_id: u64,
    pub created_at_ms: i64,
    pub agent_id: u32,
    pub workspace_id: u32,
    pub source_id: u32,
    pub role: u8,
    pub chunk_idx: u8,
    pub content: String,
}

impl EmbeddingInput {
    pub fn new(message_id: u64, content: impl Into<String>) -> Self {
        Self {
            message_id,
            created_at_ms: 0,
            agent_id: 0,
            workspace_id: 0,
            source_id: 0,
            role: ROLE_USER,
            chunk_idx: 0,
            content: content.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EmbeddedMessage {
    pub message_id: u64,
    pub created_at_ms: i64,
    pub agent_id: u32,
    pub workspace_id: u32,
    pub source_id: u32,
    pub role: u8,
    pub chunk_idx: u8,
    pub content_hash: [u8; 32],
    pub embedding: Vec<f32>,
}

#[derive(Debug, Clone)]
pub struct SemanticBackfillBatchPlan {
    pub tier: TierKind,
    pub db_fingerprint: String,
    pub model_revision: String,
    pub total_conversations: u64,
    pub conversations_in_batch: u64,
    pub last_offset: i64,
    pub cursor_exhausted: bool,
}

#[derive(Debug, Clone)]
pub struct SemanticBackfillStoragePlan {
    pub tier: TierKind,
    pub db_fingerprint: String,
    pub model_revision: String,
    pub max_conversations: usize,
}

struct BackfillBatchProgress<'a> {
    prior_checkpoint: Option<BuildCheckpoint>,
    embedded_docs: u64,
    last_message_id: Option<i64>,
    coverage: Option<(&'a FrankenStorage, SemanticBuildSnapshot)>,
}

#[derive(Debug, Clone)]
pub struct SemanticBackfillBatchOutcome {
    pub tier: TierKind,
    pub embedder_id: String,
    pub embedded_docs: u64,
    pub conversations_processed: u64,
    pub total_conversations: u64,
    pub last_offset: i64,
    pub checkpoint_saved: bool,
    pub published: bool,
    /// The completed artifact was already current; no scan or publish ran.
    pub unchanged: bool,
    pub index_path: PathBuf,
    pub manifest_path: PathBuf,
}

/// Cache only completed coverage. File identities include ctime on Unix so
/// restoring an old mtime after an in-place edit cannot authorize a no-op.
/// Platforms without that change stamp keep the full reconciliation path.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct BackfillFileStamp {
    len: u64,
    modified: (u64, u32),
    changed: (i64, i64),
    identity: (u64, u64),
}

#[cfg(unix)]
fn backfill_file_stamp(path: &Path) -> Option<Option<BackfillFileStamp>> {
    use std::os::unix::fs::MetadataExt;
    let metadata = match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(None),
        _ => return None,
    };
    let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(Some(BackfillFileStamp {
        len: metadata.len(),
        modified: (modified.as_secs(), modified.subsec_nanos()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
        identity: (metadata.dev(), metadata.ino()),
    }))
}

#[cfg(not(unix))]
fn backfill_file_stamp(_path: &Path) -> Option<Option<BackfillFileStamp>> {
    None
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct BackfillFilePair {
    path: PathBuf,
    main: BackfillFileStamp,
    wal: Option<BackfillFileStamp>,
}

impl BackfillFilePair {
    fn capture(path: &Path, wal: &Path) -> Option<Self> {
        Some(Self {
            path: path.canonicalize().ok()?,
            main: backfill_file_stamp(path)??,
            wal: backfill_file_stamp(wal)?,
        })
    }

    #[cfg(unix)]
    fn archive(storage: &FrankenStorage) -> Option<Self> {
        if storage.raw().as_async().in_transaction() {
            return None;
        }
        // The VFS resolves symlinks before choosing its WAL. Bind this lookup
        // to the actual open main-file descriptor as well: a pathname can
        // have been replaced since the storage handle was opened.
        let path = storage.database_path().ok()?.canonicalize().ok()?;
        let file = fs::File::open(&path).ok()?;
        let descriptor = storage.raw().file_identity().ok()??;
        if crate::franken_sync::FileIdentity::from_file(&file).ok()? != Some(descriptor) {
            return None;
        }
        let pair = Self::capture(
            &path,
            &crate::storage::sqlite::database_sidecar_path(&path, "-wal"),
        )?;
        let current_file = fs::File::open(&path).ok()?;
        (crate::franken_sync::FileIdentity::from_file(&current_file).ok()? == Some(descriptor))
            .then_some(pair)
    }

    #[cfg(not(unix))]
    fn archive(_storage: &FrankenStorage) -> Option<Self> {
        None
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CompletedBackfillCache {
    version: u32,
    archive: BackfillFilePair,
    #[serde(default)]
    archive_wal_empty: Option<bool>,
    vectors: BackfillFilePair,
    artifact: ArtifactRecord,
    vector_space_revision: String,
    last_offset: i64,
    #[serde(default)]
    coverage: Option<crate::search::semantic_manifest::SemanticCoverageCertificate>,
    #[serde(default)]
    coverage_files: Option<(BackfillFileStamp, BackfillFileStamp)>,
}

fn completed_backfill_archive_matches(
    cache: &CompletedBackfillCache,
    current: &BackfillFilePair,
) -> bool {
    cache.archive == *current
        || (cache.archive_wal_empty == Some(true)
            && archive_stability::main_unchanged_and_wal_empty(
                &cache.archive,
                Some(false),
                current,
            ))
}

/// Completed backfill skip caches that already matched the physical archive
/// BEFORE a `cass index` run wrote non-canonical `meta` timestamps
/// (`last_scan_ts`, `last_indexed_at`). Rebinding them after a verified
/// zero-canonical-mutation index run keeps subsequent no-op backfills O(1)
/// (GH #595) while preserving raw-SQL edit detection (any raw SQL edit before
/// `cass index` fails pre-capture; any raw SQL edit after `cass index` moves
/// the archive past the rebound stamp).
#[derive(Default)]
pub(crate) struct CompletedBackfillRebindCandidates {
    initial_state: Option<crate::storage::sqlite::SemanticArchiveState>,
    initial_max_message_id: i64,
    initial_main_identity: Option<(u64, u64)>,
    entries: Vec<(PathBuf, CompletedBackfillCache)>,
}

impl CompletedBackfillRebindCandidates {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

pub(crate) fn capture_completed_backfill_rebind_candidates(
    storage: &FrankenStorage,
    data_dir: &Path,
) -> CompletedBackfillRebindCandidates {
    let mut candidates = CompletedBackfillRebindCandidates::default();
    let Ok(Some(state)) = storage.semantic_archive_state() else {
        return candidates;
    };
    let Ok(max_message_id) = storage.max_message_id().map(|m| m.unwrap_or(0)) else {
        return candidates;
    };
    let Some(archive_before) = BackfillFilePair::archive(storage) else {
        return candidates;
    };
    let vector_dir = data_dir.join(VECTOR_INDEX_DIR);
    let Ok(read_dir) = fs::read_dir(&vector_dir) else {
        return candidates;
    };
    let mut entries = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(".completed-backfill-") || !name.ends_with(".json") {
            continue;
        }
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
        let Ok(cache) = serde_json::from_reader::<_, CompletedBackfillCache>(std::io::Read::take(
            file,
            64 * 1024,
        )) else {
            continue;
        };
        if cache.version != 2 || !completed_backfill_archive_matches(&cache, &archive_before) {
            continue;
        }
        let coverage_ok = match &cache.coverage {
            Some(certificate) => {
                certificate.archive_id == state.archive_id
                    && certificate.mutation_seq == state.mutation_seq
                    && certificate.max_message_id == max_message_id
            }
            None => false,
        };
        if coverage_ok {
            entries.push((path, cache));
        }
    }
    if !entries.is_empty() {
        candidates.initial_state = Some(state);
        candidates.initial_max_message_id = max_message_id;
        candidates.initial_main_identity = Some(archive_before.main.identity);
        candidates.entries = entries;
    }
    candidates
}

pub(crate) fn rebind_completed_backfill_caches_after_noop_index(
    db_path: &Path,
    data_dir: &Path,
    candidates: CompletedBackfillRebindCandidates,
) {
    if candidates.entries.is_empty() {
        return;
    }
    let (Some(expected_state), Some(expected_identity)) =
        (candidates.initial_state, candidates.initial_main_identity)
    else {
        return;
    };
    let Ok(observer) = FrankenStorage::open_readonly_observer(db_path) else {
        return;
    };
    let rebound = (|| -> Result<()> {
        let Some(archive_after) = BackfillFilePair::archive(&observer) else {
            return Ok(());
        };
        if archive_after.main.identity != expected_identity {
            return Ok(());
        }
        if observer.semantic_archive_state()?.as_ref() != Some(&expected_state)
            || observer.max_message_id()?.unwrap_or(0) != candidates.initial_max_message_id
        {
            return Ok(());
        }
        let wal_empty = archive_stability::wal_has_valid_frames(
            &crate::storage::sqlite::database_sidecar_path(&archive_after.path, "-wal"),
        )
        .map(|has_frames| !has_frames);
        if BackfillFilePair::archive(&observer).as_ref() != Some(&archive_after) {
            return Ok(());
        }
        for (cache_path, mut cache) in candidates.entries {
            if !cache_path.is_file() {
                continue;
            }
            cache.archive = archive_after.clone();
            cache.archive_wal_empty = wal_empty;
            persist_completed_backfill_cache(data_dir, &cache_path, &cache);
        }
        Ok(())
    })();
    let _ = observer.close_without_checkpoint();
    if let Err(error) = rebound {
        tracing::debug!(%error, "could not rebind completed semantic backfill caches after no-op index");
    }
}

fn completed_coverage_file_stamps(
    data_dir: &Path,
    certificate: &crate::search::semantic_manifest::SemanticCoverageCertificate,
) -> Option<(BackfillFileStamp, BackfillFileStamp)> {
    crate::search::semantic_coverage::open_semantic_proof_file(
        data_dir,
        &certificate.artifact_path,
    )
    .ok()?;
    crate::search::semantic_coverage::open_semantic_proof_file(data_dir, &certificate.parent_path)
        .ok()?;
    Some((
        backfill_file_stamp(&data_dir.join(&certificate.artifact_path))??,
        backfill_file_stamp(&data_dir.join(&certificate.parent_path))??,
    ))
}

fn completed_coverage_boundary_matches(
    storage: &FrankenStorage,
    certificate: &crate::search::semantic_manifest::SemanticCoverageCertificate,
) -> Result<bool> {
    Ok(storage.semantic_archive_state()?.is_some_and(|state| {
        state.archive_id == certificate.archive_id && state.mutation_seq == certificate.mutation_seq
    }) && storage.max_message_id()?.unwrap_or(0) == certificate.max_message_id)
}

/// The cache is a skip hint, so failing to save it only costs the next run a
/// reconcile.
fn persist_completed_backfill_cache(
    data_dir: &Path,
    cache_path: &Path,
    cache: &CompletedBackfillCache,
) {
    let saved = (|| -> Result<()> {
        let mut staged = tempfile::NamedTempFile::new_in(data_dir.join(VECTOR_INDEX_DIR))?;
        serde_json::to_writer(staged.as_file_mut(), cache)?;
        staged.as_file().sync_all()?;
        staged.persist(cache_path)?;
        Ok(())
    })();
    if let Err(error) = saved {
        tracing::debug!(%error, "completed backfill cache unavailable; next run will reconcile");
    }
}

impl SemanticBackfillBatchOutcome {
    pub fn progress_pct(&self) -> f64 {
        if self.total_conversations == 0 {
            return if self.published { 100.0 } else { 0.0 };
        }

        let pct = (self.conversations_processed as f64 / self.total_conversations as f64) * 100.0;
        let pct = pct.min(100.0);
        if pct >= 100.0 && !self.published {
            99.0
        } else {
            pct
        }
    }
}

#[derive(Debug, Clone)]
pub struct SemanticShardBuildPlan {
    pub tier: TierKind,
    pub db_fingerprint: String,
    pub model_revision: String,
    pub total_conversations: u64,
    pub max_records_per_shard: usize,
    pub build_ann: bool,
}

#[derive(Debug, Clone)]
pub struct SemanticShardBuildOutcome {
    pub tier: TierKind,
    pub embedder_id: String,
    pub shard_count: u32,
    pub doc_count: u64,
    pub total_conversations: u64,
    pub index_paths: Vec<PathBuf>,
    pub ann_index_paths: Vec<PathBuf>,
    pub shard_manifest_path: PathBuf,
    pub complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SemanticBackfillSchedulerState {
    Running,
    Paused,
    Disabled,
}

impl SemanticBackfillSchedulerState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Disabled => "disabled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SemanticBackfillSchedulerReason {
    IdleBudgetAvailable,
    OperatorDisabled,
    PolicyDisabled,
    ForegroundPressure,
    LexicalRepairActive,
    CapacityBelowFloor,
    ThreadBudgetZero,
    BatchBudgetZero,
    /// The console user is active and the operator asked scheduled work to
    /// wait for `CASS_RESPONSIVENESS_MIN_USER_IDLE_SECS` of idle time.
    UserActive,
}

impl SemanticBackfillSchedulerReason {
    pub(crate) fn next_step(self) -> &'static str {
        match self {
            Self::IdleBudgetAvailable => "background semantic backfill is within idle budgets",
            Self::OperatorDisabled => {
                "background semantic backfill is disabled by CASS_SEMANTIC_BACKFILL_DISABLE"
            }
            Self::PolicyDisabled => "semantic policy disables background semantic backfill",
            Self::ForegroundPressure => {
                "foreground pressure is present; retry after the idle delay"
            }
            Self::LexicalRepairActive => "lexical repair is active; semantic backfill is yielding",
            Self::CapacityBelowFloor => {
                "machine responsiveness capacity is below the semantic backfill floor"
            }
            Self::ThreadBudgetZero => "semantic backfill thread budget is zero",
            Self::BatchBudgetZero => "semantic backfill batch budget is zero",
            Self::UserActive => {
                "console user is active (CASS_RESPONSIVENESS_MIN_USER_IDLE_SECS); retry after the idle delay"
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SemanticBackfillSchedulerSignals {
    pub foreground_pressure: bool,
    pub lexical_repair_active: bool,
    pub force: bool,
    pub operator_disabled: bool,
    /// Console user is active and `CASS_RESPONSIVENESS_MIN_USER_IDLE_SECS`
    /// asks scheduled work to wait. Always `false` when the gate is disabled
    /// or the platform cannot report idle time (fail open).
    pub user_active: bool,
}

impl SemanticBackfillSchedulerSignals {
    pub(crate) fn from_env() -> Self {
        Self {
            foreground_pressure: env_truthy("CASS_SEMANTIC_BACKFILL_FOREGROUND_ACTIVE"),
            lexical_repair_active: env_truthy("CASS_SEMANTIC_BACKFILL_LEXICAL_REPAIR_ACTIVE"),
            force: env_truthy("CASS_SEMANTIC_BACKFILL_FORCE"),
            operator_disabled: env_truthy("CASS_SEMANTIC_BACKFILL_DISABLE"),
            user_active: !responsiveness::user_idle_gate().satisfied,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct SemanticBackfillSchedulerDecision {
    pub state: SemanticBackfillSchedulerState,
    pub reason: SemanticBackfillSchedulerReason,
    pub requested_batch_conversations: usize,
    pub scheduled_batch_conversations: usize,
    pub current_capacity_pct: u32,
    pub min_capacity_pct: u32,
    pub max_backfill_threads: usize,
    pub idle_delay_seconds: u64,
    pub chunk_timeout_seconds: u64,
    pub foreground_pressure: bool,
    pub lexical_repair_active: bool,
    pub forced: bool,
    pub next_eligible_after_ms: u64,
}

impl SemanticBackfillSchedulerDecision {
    pub(crate) fn should_run(&self) -> bool {
        matches!(self.state, SemanticBackfillSchedulerState::Running)
    }
}

fn env_truthy(key: &str) -> bool {
    dotenvy::var(key)
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn env_backfill_min_capacity_pct() -> u32 {
    dotenvy::var("CASS_SEMANTIC_BACKFILL_MIN_CAPACITY_PCT")
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .map(|value| value.clamp(1, 100))
        .unwrap_or(75)
}

pub(crate) fn semantic_backfill_scheduler_decision(
    policy: &SemanticPolicy,
    requested_batch_conversations: usize,
    signals: &SemanticBackfillSchedulerSignals,
) -> SemanticBackfillSchedulerDecision {
    semantic_backfill_scheduler_decision_for_capacity(
        policy,
        requested_batch_conversations,
        signals,
        responsiveness::current_capacity_pct(),
    )
}

pub(crate) fn semantic_backfill_scheduler_decision_for_capacity(
    policy: &SemanticPolicy,
    requested_batch_conversations: usize,
    signals: &SemanticBackfillSchedulerSignals,
    current_capacity_pct: u32,
) -> SemanticBackfillSchedulerDecision {
    let min_capacity_pct = env_backfill_min_capacity_pct();
    let paused_delay_ms = policy.idle_delay_seconds.saturating_mul(1000);
    let mut decision = SemanticBackfillSchedulerDecision {
        state: SemanticBackfillSchedulerState::Running,
        reason: SemanticBackfillSchedulerReason::IdleBudgetAvailable,
        requested_batch_conversations,
        scheduled_batch_conversations: requested_batch_conversations,
        current_capacity_pct: current_capacity_pct.clamp(0, 100),
        min_capacity_pct,
        max_backfill_threads: policy.max_backfill_threads,
        idle_delay_seconds: policy.idle_delay_seconds,
        chunk_timeout_seconds: policy.chunk_timeout_seconds,
        foreground_pressure: signals.foreground_pressure,
        lexical_repair_active: signals.lexical_repair_active,
        forced: signals.force,
        next_eligible_after_ms: 0,
    };

    if requested_batch_conversations == 0 {
        return stopped_scheduler_decision(
            decision,
            SemanticBackfillSchedulerState::Disabled,
            SemanticBackfillSchedulerReason::BatchBudgetZero,
            paused_delay_ms,
        );
    }
    if policy.max_backfill_threads == 0 && !signals.force {
        return stopped_scheduler_decision(
            decision,
            SemanticBackfillSchedulerState::Disabled,
            SemanticBackfillSchedulerReason::ThreadBudgetZero,
            paused_delay_ms,
        );
    }
    if signals.operator_disabled && !signals.force {
        return stopped_scheduler_decision(
            decision,
            SemanticBackfillSchedulerState::Disabled,
            SemanticBackfillSchedulerReason::OperatorDisabled,
            paused_delay_ms,
        );
    }
    if !policy.mode.should_build_semantic() && !signals.force {
        return stopped_scheduler_decision(
            decision,
            SemanticBackfillSchedulerState::Disabled,
            SemanticBackfillSchedulerReason::PolicyDisabled,
            paused_delay_ms,
        );
    }
    if signals.lexical_repair_active && !signals.force {
        return stopped_scheduler_decision(
            decision,
            SemanticBackfillSchedulerState::Paused,
            SemanticBackfillSchedulerReason::LexicalRepairActive,
            paused_delay_ms,
        );
    }
    if signals.foreground_pressure && !signals.force {
        return stopped_scheduler_decision(
            decision,
            SemanticBackfillSchedulerState::Paused,
            SemanticBackfillSchedulerReason::ForegroundPressure,
            paused_delay_ms,
        );
    }
    if current_capacity_pct < min_capacity_pct && !signals.force {
        return stopped_scheduler_decision(
            decision,
            SemanticBackfillSchedulerState::Paused,
            SemanticBackfillSchedulerReason::CapacityBelowFloor,
            paused_delay_ms,
        );
    }
    if signals.user_active && !signals.force {
        return stopped_scheduler_decision(
            decision,
            SemanticBackfillSchedulerState::Paused,
            SemanticBackfillSchedulerReason::UserActive,
            paused_delay_ms,
        );
    }

    let capacity = current_capacity_pct.clamp(1, 100) as usize;
    let scaled = requested_batch_conversations.saturating_mul(capacity) / 100;
    decision.scheduled_batch_conversations = scaled.max(1).min(requested_batch_conversations);
    decision
}

fn stopped_scheduler_decision(
    mut decision: SemanticBackfillSchedulerDecision,
    state: SemanticBackfillSchedulerState,
    reason: SemanticBackfillSchedulerReason,
    next_eligible_after_ms: u64,
) -> SemanticBackfillSchedulerDecision {
    decision.state = state;
    decision.reason = reason;
    decision.scheduled_batch_conversations = 0;
    decision.next_eligible_after_ms = next_eligible_after_ms;
    decision
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn hnsw_index_path(data_dir: &Path, embedder_id: &str) -> PathBuf {
    data_dir
        .join(VECTOR_INDEX_DIR)
        .join(format!("hnsw-{embedder_id}.chsw"))
}

fn safe_path_component(raw: &str) -> String {
    raw.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn semantic_staging_index_path(
    data_dir: &Path,
    tier: TierKind,
    embedder_id: &str,
    db_fingerprint: &str,
) -> PathBuf {
    let fingerprint_hash = crc32fast::hash(db_fingerprint.as_bytes());
    data_dir.join(VECTOR_INDEX_DIR).join(format!(
        ".staging-{}-{}-{fingerprint_hash:08x}.fsvi",
        tier.as_str(),
        safe_path_component(embedder_id)
    ))
}

/// The identity generation of a canonical fingerprint, empty for the first one.
fn semantic_backfill_identity(fingerprint: &str) -> Option<&str> {
    if fingerprint.starts_with("content-v1:") {
        Some("")
    } else {
        let rest = fingerprint.strip_prefix("identity-v1:")?;
        let (generation, content) = rest.split_once(':')?;
        (!generation.is_empty() && content.starts_with("content-v1:")).then_some(generation)
    }
}

/// Content growth may reuse a selection, but identity migrations belong to a
/// different archive identity generation even when row counts are unchanged.
fn semantic_backfill_identity_matches(saved: &str, current: &str) -> bool {
    saved == current
        || matches!(
            (semantic_backfill_identity(saved), semantic_backfill_identity(current)),
            (Some(a), Some(b)) if a == b
        )
}

/// Whether an index built for `saved` may offer its vectors for `current`. An
/// edited message or a moved conversation starts a new identity generation, and
/// so ends every cursor and selection. It does not spoil the other vectors:
/// message, agent, workspace, source, role, time and text hash are all part of
/// a document's identity, and reconciliation keeps a vector only if that whole
/// identity is still canonical. One edit must not re-embed an archive (GH #622).
fn semantic_backfill_vectors_are_comparable(saved: &str, current: &str) -> bool {
    saved == current
        || (semantic_backfill_identity(saved).is_some()
            && semantic_backfill_identity(current).is_some())
}

/// The staged vectors that the next batch after `checkpoint` reconciles.
///
/// No batch continues from a checkpoint's cursor. With these vectors it walks
/// the whole archive, keeps every row that already has a vector and embeds the
/// conversations that still lack one, wherever they are; without them it
/// starts over (GH #622). A dry run, which does not fingerprint the archive,
/// asks this question without the current fingerprint. The archive's own
/// fingerprints are always well formed, so for it only the saved one decides
/// whether the vectors are offered.
pub(crate) fn semantic_checkpoint_preview_staged_index(
    data_dir: &Path,
    checkpoint: &BuildCheckpoint,
) -> Option<PathBuf> {
    semantic_backfill_identity(&checkpoint.db_fingerprint)?;
    semantic_checkpoint_staged_index(data_dir, checkpoint)
}

/// The staged vectors file a batch for `checkpoint` reconciles, if it exists.
fn semantic_checkpoint_staged_index(
    data_dir: &Path,
    checkpoint: &BuildCheckpoint,
) -> Option<PathBuf> {
    let path = semantic_staging_index_path(
        data_dir,
        checkpoint.tier,
        &checkpoint.embedder_id,
        &checkpoint.db_fingerprint,
    );
    path.is_file().then_some(path)
}

/// Revoke shard-sidecar serving authority after a canonical identity rebuild.
///
/// Query loading prefers a complete current-fingerprint shard generation over
/// the monolithic FSVI. Agent/source rewrites do not change that content
/// fingerprint, so leaving old shard records published would resurrect Pi-era
/// filter ids as soon as the durable identity marker was cleared. The shard
/// files themselves remain untouched for explicit quarantine/GC policy.
pub(crate) fn invalidate_identity_stale_semantic_shards(
    data_dir: &Path,
    embedder_id: &str,
) -> Result<usize> {
    let Some(mut manifest) = SemanticShardManifest::load(data_dir).map_err(|err| {
        anyhow::anyhow!("loading semantic shard manifest for identity rebuild: {err}")
    })?
    else {
        return Ok(0);
    };
    let invalidated = manifest.mark_shards_stale_for_embedder(embedder_id);
    if invalidated > 0 {
        manifest.save(data_dir).map_err(|err| {
            anyhow::anyhow!("saving semantic shard manifest after identity rebuild: {err}")
        })?;
        tracing::info!(
            embedder = embedder_id,
            invalidated_shard_records = invalidated,
            "revoked identity-stale semantic shard generations"
        );
    }
    Ok(invalidated)
}

fn semantic_generation_fingerprint_component(db_fingerprint: &str) -> String {
    blake3::hash(db_fingerprint.as_bytes())
        .to_hex()
        .chars()
        .take(16)
        .collect()
}

fn create_semantic_shard_generation_dir(
    data_dir: &Path,
    tier: TierKind,
    embedder_id: &str,
    db_fingerprint: &str,
) -> Result<PathBuf> {
    let fingerprint_hash = semantic_generation_fingerprint_component(db_fingerprint);
    let root = data_dir.join(VECTOR_INDEX_DIR).join("shards");
    fs::create_dir_all(&root).context("create semantic shard generation root")?;
    let prefix = format!(
        "{}-{}-{fingerprint_hash}-",
        tier.as_str(),
        safe_path_component(embedder_id),
    );
    // A source fingerprint is not a build identity. Allocate exclusively so
    // repeated/concurrent builds cannot overwrite an installed shard set.
    let generation = tempfile::Builder::new()
        .prefix(&prefix)
        .tempdir_in(&root)
        .context("allocate private semantic shard generation")?
        .keep();
    // Retain failed builds for explicit inspection/GC. Directory existence is
    // not authority: only the atomically installed manifest selects a build.
    sync_parent_directory(&generation)?;
    sync_parent_directory(&root)?;
    sync_parent_directory(&data_dir.join(VECTOR_INDEX_DIR))?;
    Ok(generation)
}

fn semantic_shard_index_path(generation_dir: &Path, shard_index: u32) -> PathBuf {
    generation_dir.join(format!("shard-{shard_index:05}.fsvi"))
}

fn semantic_shard_ann_index_path(generation_dir: &Path, shard_index: u32) -> PathBuf {
    generation_dir.join(format!("shard-{shard_index:05}.chsw"))
}

#[cfg(not(windows))]
fn sync_parent_directory(path: &Path) -> Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let directory = fs::File::open(parent)
        .with_context(|| format!("opening parent directory {}", parent.display()))?;
    directory
        .sync_all()
        .with_context(|| format!("syncing parent directory {}", parent.display()))
}

#[cfg(windows)]
fn sync_parent_directory(_path: &Path) -> Result<()> {
    Ok(())
}

fn semantic_doc_id_for_embedded(embedded: &EmbeddedMessage) -> String {
    SemanticDocId {
        message_id: embedded.message_id,
        chunk_idx: embedded.chunk_idx,
        agent_id: embedded.agent_id,
        workspace_id: embedded.workspace_id,
        source_id: embedded.source_id,
        role: embedded.role,
        created_at_ms: embedded.created_at_ms,
        content_hash: Some(embedded.content_hash),
    }
    .to_doc_id_string()
}

fn visit_compact_semantic_vectors(
    index: &FsVectorIndex,
    mut visit_id: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    if index.wal_record_count() != 0 || index.tombstone_count() != 0 {
        bail!("semantic publication requires a compact index without WAL records or tombstones");
    }
    for record in 0..index.record_count() {
        visit_id(index.doc_id_at(record)?)?;
        validate_finite_semantic_vector(index, record)?;
    }
    Ok(())
}

fn validate_finite_semantic_vector(index: &FsVectorIndex, row: usize) -> Result<()> {
    ensure!(
        index
            .vector_at_f32(row)?
            .iter()
            .all(|value| value.is_finite()),
        "semantic publication contains a non-finite vector"
    );
    Ok(())
}

#[cfg(test)]
fn validated_semantic_index_ids(index: &FsVectorIndex) -> Result<HashSet<String>> {
    let mut ids = HashSet::with_capacity(index.record_count());
    visit_compact_semantic_vectors(index, |id| {
        anyhow::ensure!(
            ids.insert(id.to_owned()),
            "semantic publication contains duplicate document {id}"
        );
        Ok(())
    })?;
    Ok(ids)
}

/// Consume the expected IDs so a duplicate, unexpected or missing record fails
/// without allocating another inventory while the published index is open.
#[cfg(test)]
fn verify_semantic_index_ids(index: &FsVectorIndex, mut expected: HashSet<String>) -> Result<()> {
    anyhow::ensure!(
        index.record_count() == expected.len(),
        "semantic publication document count differs from the validated candidate"
    );
    visit_compact_semantic_vectors(index, |id| {
        anyhow::ensure!(
            expected.remove(id),
            "semantic publication has a duplicate or unexpected document {id}"
        );
        Ok(())
    })
}

/// The destination WAL belongs to the prior live main file, not the staged
/// candidate. Retain it outside the canonical path before the main-file swap
/// rather than relying on unrelated source/destination generations differing.
fn park_semantic_destination_wal(index_path: &Path) -> Result<Option<PathBuf>> {
    let wal_path = fsvi_wal_path_for(index_path);
    match fs::metadata(&wal_path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("inspect semantic destination WAL"),
    }
    let parent = index_path
        .parent()
        .context("semantic index has no parent")?;
    let retained_dir = tempfile::Builder::new()
        .prefix(".quarantined-destination-wal-")
        .tempdir_in(parent)?
        .keep();
    let retained_wal = retained_dir.join("destination.wal");
    fs::rename(&wal_path, &retained_wal).context("retain prior semantic destination WAL")?;
    sync_parent_directory(&wal_path)?;
    sync_parent_directory(&retained_wal)?;
    tracing::info!(wal = %wal_path.display(), retained = %retained_wal.display(),
        "retained prior semantic destination WAL before publication");
    Ok(Some(retained_wal))
}

pub(crate) fn semantic_doc_id_for_input(input: &EmbeddingInput) -> Option<String> {
    let canonical = canonicalize_for_embedding(&input.content);
    if canonical.is_empty() {
        return None;
    }
    Some(
        SemanticDocId {
            message_id: input.message_id,
            chunk_idx: input.chunk_idx,
            agent_id: input.agent_id,
            workspace_id: input.workspace_id,
            source_id: input.source_id,
            role: input.role,
            created_at_ms: input.created_at_ms,
            content_hash: Some(content_hash(&canonical)),
        }
        .to_doc_id_string(),
    )
}

#[cfg(not(windows))]
fn publish_reconciled_semantic_index(staging_path: &Path, final_path: &Path) -> Result<()> {
    fs::rename(staging_path, final_path).with_context(|| {
        format!(
            "publishing reconciled semantic index {} to {}",
            staging_path.display(),
            final_path.display()
        )
    })?;
    sync_parent_directory(final_path)
}

#[cfg(windows)]
fn publish_reconciled_semantic_index(staging_path: &Path, final_path: &Path) -> Result<()> {
    if !final_path.exists() {
        fs::rename(staging_path, final_path).with_context(|| {
            format!(
                "publishing reconciled semantic index {} to {}",
                staging_path.display(),
                final_path.display()
            )
        })?;
        return sync_parent_directory(final_path);
    }

    let extension = final_path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("fsvi");
    let backup_path = final_path.with_extension(format!(
        "{extension}.reconcile-backup-{}-{}",
        std::process::id(),
        now_ms()
    ));
    fs::rename(final_path, &backup_path).with_context(|| {
        format!(
            "staging existing semantic index {} at {} before replacement",
            final_path.display(),
            backup_path.display()
        )
    })?;
    match fs::rename(staging_path, final_path) {
        Ok(()) => {
            if let Err(err) = fs::remove_file(&backup_path) {
                tracing::warn!(
                    backup_path = %backup_path.display(),
                    error = %err,
                    "reconciled semantic publish left a recoverable prior-live backup"
                );
            }
            sync_parent_directory(final_path)
        }
        Err(publish_err) => match fs::rename(&backup_path, final_path) {
            Ok(()) => {
                sync_parent_directory(final_path)?;
                Err(publish_err).with_context(|| {
                    format!(
                        "failed publishing reconciled semantic index {}; restored prior live artifact",
                        final_path.display()
                    )
                })
            }
            Err(restore_err) => bail!(
                "failed publishing reconciled semantic index {}; also failed to restore prior live artifact from {}: {}; staged candidate remains at {}",
                final_path.display(),
                backup_path.display(),
                restore_err,
                staging_path.display()
            ),
        },
    }
}

struct CanonicalEmbeddingConversationRow {
    conversation_id: i64,
    agent_slug: String,
    agent_id: i64,
    workspace: Option<PathBuf>,
    workspace_id: Option<i64>,
    external_id: Option<String>,
    title: Option<String>,
    source_path: PathBuf,
    started_at: Option<i64>,
    ended_at: Option<i64>,
    source_id: Option<String>,
    origin_host: Option<String>,
}

type ConversationInputSpan = (i64, usize, usize);

struct CanonicalEmbeddingBatch {
    inputs: Vec<EmbeddingInput>,
    conversation_input_spans: Vec<ConversationInputSpan>,
    conversations_in_batch: u64,
    last_conversation_id: i64,
    total_conversations: u64,
    cursor_exhausted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SemanticCheckpointCaps {
    max_messages: usize,
    max_bytes: u64,
}

impl SemanticCheckpointCaps {
    fn unlimited() -> Self {
        Self {
            max_messages: 0,
            max_bytes: 0,
        }
    }

    fn from_env() -> Self {
        Self {
            max_messages: resolved_env_usize(
                "CASS_SEMANTIC_MAX_MESSAGES_PER_CHECKPOINT",
                DEFAULT_SEMANTIC_MAX_MESSAGES_PER_CHECKPOINT,
            ),
            max_bytes: resolved_env_u64(
                "CASS_SEMANTIC_MAX_BYTES_PER_CHECKPOINT",
                DEFAULT_SEMANTIC_MAX_BYTES_PER_CHECKPOINT,
            ),
        }
    }

    fn message_limited(self) -> bool {
        self.max_messages > 0
    }

    fn byte_limited(self) -> bool {
        self.max_bytes > 0
    }
}

pub(crate) struct CanonicalIncrementalEmbeddingBatch {
    pub inputs: Vec<EmbeddingInput>,
    pub conversations_in_batch: u64,
    pub raw_max_message_id: Option<i64>,
}

fn semantic_hot_tail_ids(storage: &FrankenStorage) -> Result<HashSet<i64>> {
    storage
        .raw()
        .query_map_collect(
            "SELECT conversation_id
             FROM conversation_tail_state
             WHERE last_message_idx IS NOT NULL
             ORDER BY conversation_id ASC",
            &[] as &[ParamValue],
            |row| row.get_typed(0),
        )
        .with_context(|| "listing semantic conversations from hot tail metadata")
        .map(|ids: Vec<i64>| ids.into_iter().collect())
}

/// #383 fast path: answer "does this conversation have a message past the
/// global cursor" from the conversation's tail instead of walking its history.
///
/// The range probe `conversation_id = ? AND id > ?` degrades to a full
/// per-conversation history walk under the `(conversation_id, idx)` autoindex,
/// which on multi-thousand-message conversations costs minutes per resume
/// checkpoint. The tail message is sufficient: `conversation_tail_state` is
/// written in the same transaction as the message rows it describes, and both
/// the append and rewrite ingest paths assign fresh, ascending rowids, so the
/// message at `last_message_idx` carries the conversation's maximum message
/// id. If the tail row or its message is missing (legacy/empty conversation,
/// interrupted migration), return `None` so the caller falls back to the
/// exhaustive probe.
fn semantic_tail_state_has_message_after(
    storage: &FrankenStorage,
    conversation_id: i64,
    after_message_id: i64,
) -> Result<Option<bool>> {
    let mut tail_idx: Option<i64> = None;
    storage
        .raw()
        .query_with_params_for_each(
            "SELECT last_message_idx FROM conversation_tail_state WHERE conversation_id = ?1",
            &[SqliteValue::from(conversation_id)],
            |row| {
                tail_idx = row.get_typed(0)?;
                Ok(())
            },
        )
        .with_context(|| {
            format!("reading conversation_tail_state for conversation {conversation_id}")
        })?;
    let Some(tail_idx) = tail_idx else {
        return Ok(None);
    };
    let mut tail_message_id: Option<i64> = None;
    storage
        .raw()
        .query_with_params_for_each(
            "SELECT id FROM messages WHERE conversation_id = ?1 AND idx = ?2",
            &[
                SqliteValue::from(conversation_id),
                SqliteValue::from(tail_idx),
            ],
            |row| {
                tail_message_id = Some(row.get_typed(0)?);
                Ok(())
            },
        )
        .with_context(|| {
            format!("reading tail message id for conversation {conversation_id} at idx {tail_idx}")
        })?;
    Ok(tail_message_id.map(|tail_id| tail_id > after_message_id))
}

fn semantic_conversation_has_message_after(
    storage: &FrankenStorage,
    conversation_id: i64,
    after_message_id: Option<i64>,
) -> Result<bool> {
    if let Some(cursor) = after_message_id
        && let Some(verdict) =
            semantic_tail_state_has_message_after(storage, conversation_id, cursor)?
    {
        return Ok(verdict);
    }
    let mut params = vec![SqliteValue::from(conversation_id)];
    let message_cursor_predicate = if let Some(after_message_id) = after_message_id {
        params.push(SqliteValue::from(after_message_id));
        " AND id > ?2"
    } else {
        ""
    };
    let hinted_probe = format!(
        "SELECT 1
         FROM messages INDEXED BY sqlite_autoindex_messages_1
         WHERE conversation_id = ?1{message_cursor_predicate}
         LIMIT 1"
    );
    let fallback_probe = format!(
        "SELECT 1
         FROM messages
         WHERE conversation_id = ?1{message_cursor_predicate}
         LIMIT 1"
    );
    let mut has_message = false;
    storage
        .raw()
        .query_with_params_for_each(&hinted_probe, &params, |_| {
            has_message = true;
            Ok(())
        })
        .or_else(|err| {
            if !err
                .to_string()
                .contains("no such index: sqlite_autoindex_messages_1")
            {
                return Err(err);
            }
            storage
                .raw()
                .query_with_params_for_each(&fallback_probe, &params, |_| {
                    has_message = true;
                    Ok(())
                })
        })
        .with_context(|| {
            let cursor = after_message_id.map_or_else(|| "none".to_string(), |id| id.to_string());
            format!(
                "probing messages for conversation {conversation_id} after message cursor {cursor}"
            )
        })?;
    Ok(has_message)
}

fn total_semantic_conversations(storage: &FrankenStorage) -> Result<u64> {
    total_semantic_conversations_with_cancel(storage, None)
}

fn check_semantic_scan_cancelled(
    cancelled: Option<&crate::search::external_embedder::CancelCheck>,
) -> Result<()> {
    if cancelled.is_some_and(|check| check()) {
        bail!("external_cancelled: canonical scan interrupted; resume the last durable checkpoint");
    }
    Ok(())
}

fn total_semantic_conversations_with_cancel(
    storage: &FrankenStorage,
    cancelled: Option<&crate::search::external_embedder::CancelCheck>,
) -> Result<u64> {
    // `conversation_tail_state.last_message_idx` is the maintained, schema-v18
    // hot cache for every normal non-empty conversation. Merge that compact
    // table with the legacy parent-row cache in Rust, then resolve only the
    // residual legacy/empty rows through point probes on the canonical
    // `(conversation_id, idx)` autoindex. Keeping the conversation id set in
    // memory is cheap (roughly one integer per conversation) and, critically,
    // never materializes message rows or bodies.
    //
    // This avoids all three hostile FrankenSQLite 0.1.13 paths found while
    // reproducing #343: correlated EXISTS under COUNT(*) misses the join-loop
    // memo; COUNT(DISTINCT ...) uses a linear seen-set; and GROUP BY retains
    // every source row in per-group vectors.
    check_semantic_scan_cancelled(cancelled)?;
    let hot_tail_ids = if cancelled.is_none() {
        semantic_hot_tail_ids(storage)?
    } else {
        let mut ids = HashSet::new();
        storage.raw().query_with_params_for_each(
            "SELECT conversation_id FROM conversation_tail_state WHERE last_message_idx IS NOT NULL ORDER BY conversation_id ASC",
            &[] as &[SqliteValue],
            |row| {
                check_semantic_scan_cancelled(cancelled)
                    .map_err(|error| crate::franken_sync::FrankenError::Internal(error.to_string()))?;
                ids.insert(row.get_typed::<i64>(0)?);
                Ok(())
            },
        )?;
        ids
    };
    let mut count = 0_u64;
    let mut missing_tail_ids = Vec::new();
    storage
        .raw()
        .query_with_params_for_each(
            "SELECT id, last_message_idx
             FROM conversations
             ORDER BY id ASC",
            &[] as &[SqliteValue],
            |row| {
                check_semantic_scan_cancelled(cancelled).map_err(|error| {
                    crate::franken_sync::FrankenError::Internal(error.to_string())
                })?;
                let conversation_id: i64 = row.get_typed(0)?;
                let legacy_last_message_idx: Option<i64> = row.get_typed(1)?;
                if legacy_last_message_idx.is_some() || hot_tail_ids.contains(&conversation_id) {
                    count = count.saturating_add(1);
                } else {
                    missing_tail_ids.push(conversation_id);
                }
                Ok(())
            },
        )
        .with_context(|| "listing conversations and legacy tail metadata")?;

    for conversation_id in missing_tail_ids {
        check_semantic_scan_cancelled(cancelled)?;
        if semantic_conversation_has_message_after(storage, conversation_id, None)? {
            count = count.saturating_add(1);
        }
    }
    Ok(count)
}

fn fetch_bounded_semantic_candidate_conversation_ids(
    storage: &FrankenStorage,
    after_conversation_id: i64,
    after_message_id: Option<i64>,
    max_candidates: usize,
) -> Result<(Vec<i64>, usize)> {
    let max_candidates = max_candidates.max(1);
    if let Some(after_message_id) = after_message_id {
        // Resume from the canonical global message cursor, not from the much
        // wider parent-table gap.  The previous implementation paged
        // `conversations` and executed one prepared message probe for every
        // parent.  A legitimate sparse checkpoint in #348 crossed 6,668
        // ineligible parents and retained more than 2 GiB before finding two
        // candidates.
        //
        // `messages.id` is the canonical INTEGER PRIMARY KEY cursor.  Force a
        // table/rowid traversal so FrankenSQLite can stream every eligible
        // post-cursor message through one statement.  A bounded BTreeSet keeps
        // only the smallest `max_candidates` conversation IDs.  This final
        // reconciliation is essential: messages may be appended to older
        // conversations, so global message-id order is not necessarily
        // conversation-id order, while the durable conversation checkpoint
        // must advance in ascending order without skipping an older candidate.
        let mut selected = BTreeSet::new();
        let mut rows_scanned = 0_usize;
        storage
            .raw()
            .query_with_params_for_each(
                "SELECT conversation_id
                 FROM messages NOT INDEXED
                 WHERE id > ?1 AND conversation_id > ?2",
                &[
                    SqliteValue::from(after_message_id),
                    SqliteValue::from(after_conversation_id),
                ],
                |row| {
                    let conversation_id: i64 = row.get_typed(0)?;
                    rows_scanned = rows_scanned.saturating_add(1);
                    if selected.contains(&conversation_id) {
                        return Ok(());
                    }
                    if selected.len() < max_candidates {
                        selected.insert(conversation_id);
                        return Ok(());
                    }
                    if selected
                        .last()
                        .is_some_and(|largest| conversation_id < *largest)
                    {
                        selected.insert(conversation_id);
                        if let Some(largest) = selected.last().copied() {
                            selected.remove(&largest);
                        }
                    }
                    Ok(())
                },
            )
            .with_context(|| {
                format!(
                    "streaming semantic candidates after conversation {after_conversation_id} and message {after_message_id}"
                )
            })?;
        return Ok((selected.into_iter().collect(), rows_scanned));
    }

    // Scan the narrow parent table in bounded pages, then issue an indexed
    // point probe for the message predicate. A correlated EXISTS looks tidy,
    // but FrankenSQLite 0.1.13's file-backed path clone/substitutes and executes
    // that subquery per outer row; on #343's 432k-message corpus it consumed
    // minutes and GiBs. Explicit probes make both bounds visible: at most one
    // small parent page resident and at most `max_candidates` selected IDs.
    let page_size = max_candidates.saturating_mul(4).clamp(256, 4_096);
    let page_size_i64 = i64::try_from(page_size).unwrap_or(i64::MAX);
    let hot_tail_ids = if after_message_id.is_none() {
        Some(semantic_hot_tail_ids(storage)?)
    } else {
        None
    };
    let mut selected = Vec::with_capacity(max_candidates.min(4_096));
    let mut rows_scanned = 0_usize;
    let mut page_cursor = after_conversation_id;

    loop {
        let page: Vec<(i64, Option<i64>)> = storage
            .raw()
            .query_map_collect(
                "SELECT id, last_message_idx
                 FROM conversations
                 WHERE id > ?1
                 ORDER BY id ASC
                 LIMIT ?2",
                &[
                    ParamValue::from(page_cursor),
                    ParamValue::from(page_size_i64),
                ],
                |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
            )
            .with_context(|| {
                format!("listing bounded semantic candidate page after conversation {page_cursor}")
            })?;
        if page.is_empty() {
            break;
        }
        let page_len = page.len();
        page_cursor = page
            .last()
            .map_or(page_cursor, |(conversation_id, _)| *conversation_id);

        for (conversation_id, legacy_last_message_idx) in page {
            rows_scanned = rows_scanned.saturating_add(1);
            let has_message = if let Some(hot_tail_ids) = hot_tail_ids.as_ref() {
                if legacy_last_message_idx.is_some() || hot_tail_ids.contains(&conversation_id) {
                    true
                } else {
                    semantic_conversation_has_message_after(storage, conversation_id, None)?
                }
            } else {
                semantic_conversation_has_message_after(storage, conversation_id, after_message_id)?
            };
            if has_message {
                selected.push(conversation_id);
                if selected.len() >= max_candidates {
                    return Ok((selected, rows_scanned));
                }
            }
        }

        if page_len < page_size {
            break;
        }
    }

    Ok((selected, rows_scanned))
}

fn cached_semantic_total_conversations(
    manifest: &SemanticManifest,
    tier: TierKind,
    embedder_id: &str,
    db_fingerprint: &str,
) -> Option<(u64, &'static str)> {
    manifest
        .checkpoint
        .as_ref()
        .filter(|checkpoint| {
            checkpoint.tier == tier
                && checkpoint.embedder_id == embedder_id
                && checkpoint.is_valid(db_fingerprint)
        })
        .map(|checkpoint| (checkpoint.total_conversations, "checkpoint"))
}

pub(crate) fn message_id_from_db(raw: i64) -> Option<u64> {
    u64::try_from(raw).ok()
}

pub(crate) fn saturating_u32_from_i64(raw: i64) -> u32 {
    match u32::try_from(raw) {
        Ok(value) => value,
        Err(_) if raw.is_negative() => 0,
        Err(_) => u32::MAX,
    }
}

fn canonical_embedding_created_at_ms(message_id: u64, created_at: Option<i64>) -> i64 {
    // `created_at_ms` feeds time-range filters in the vector index
    // (src/search/vector_index.rs range predicates) and contributes to
    // `stable_hit_hash`. Defaulting a NULL created_at to 0 silently
    // masquerades the message as Unix-epoch (1970), which is indistinguishable
    // from a legitimately-ancient row in downstream filters. Emit a warn
    // so operators see NULL-created_at rows in the logs instead of only
    // finding them by puzzling over 1970 timestamps in semantic hits.
    created_at.unwrap_or_else(|| {
        tracing::warn!(
            message_id,
            "semantic backfill: row has NULL created_at; defaulting to 0 (Unix epoch). \
             Downstream time-range filters will treat this message as 1970-01-01."
        );
        0
    })
}

fn canonical_embedding_packet_provenance(
    row: &CanonicalEmbeddingConversationRow,
) -> ConversationPacketProvenance {
    let source_id =
        normalized_index_source_id(row.source_id.as_deref(), None, row.origin_host.as_deref());
    ConversationPacketProvenance {
        origin_kind: normalized_index_origin_kind(&source_id, None),
        origin_host: normalized_index_origin_host(row.origin_host.as_deref()),
        source_id,
    }
}

fn canonical_embedding_conversation(
    row: &CanonicalEmbeddingConversationRow,
    provenance: &ConversationPacketProvenance,
    messages: Vec<Message>,
) -> Conversation {
    Conversation {
        id: Some(row.conversation_id),
        agent_slug: row.agent_slug.clone(),
        workspace: row.workspace.clone(),
        external_id: row.external_id.clone(),
        title: row.title.clone(),
        source_path: row.source_path.clone(),
        started_at: row.started_at,
        ended_at: row.ended_at,
        approx_tokens: None,
        metadata_json: serde_json::Value::Null,
        messages,
        source_id: provenance.source_id.clone(),
        origin_host: provenance.origin_host.clone(),
    }
}

fn embedding_inputs_from_packet_message(
    conversation_id: i64,
    agent_id: u32,
    workspace_id: u32,
    source_id_hash: u32,
    message: &crate::model::conversation_packet::ConversationPacketMessage,
) -> Vec<EmbeddingInput> {
    let Some(raw_message_id) = message.message_id else {
        tracing::warn!(
            conversation_id,
            message_idx = message.idx,
            "skipping semantic backfill message without canonical id in ConversationPacket replay"
        );
        return Vec::new();
    };
    let Some(message_id) = message_id_from_db(raw_message_id) else {
        tracing::warn!(
            conversation_id,
            raw_message_id,
            "skipping out-of-range id during semantic backfill"
        );
        return Vec::new();
    };
    let created_at_ms = canonical_embedding_created_at_ms(message_id, message.created_at);
    embedding_passages(&message.content)
        .into_iter()
        .enumerate()
        .map(|(ordinal, content)| EmbeddingInput {
            message_id,
            created_at_ms,
            agent_id,
            workspace_id,
            source_id: source_id_hash,
            role: role_code_from_str(&message.role).unwrap_or(ROLE_USER),
            chunk_idx: ordinal as u8,
            content: content.to_owned(),
        })
        .collect()
}

fn embedding_inputs_from_conversation_packet(
    row: &CanonicalEmbeddingConversationRow,
    packet: &ConversationPacket,
) -> Vec<EmbeddingInput> {
    let agent_id = saturating_u32_from_i64(row.agent_id);
    let workspace_id = saturating_u32_from_i64(row.workspace_id.unwrap_or(0));
    let source_id_hash = crc32fast::hash(packet.payload.provenance.source_id.as_bytes());
    packet
        .projections
        .semantic
        .message_indices
        .iter()
        .flat_map(|message_index| {
            packet
                .payload
                .messages
                .get(*message_index)
                .map(|message| {
                    embedding_inputs_from_packet_message(
                        row.conversation_id,
                        agent_id,
                        workspace_id,
                        source_id_hash,
                        message,
                    )
                })
                .unwrap_or_default()
        })
        .collect()
}

fn fetch_canonical_embedding_conversations(
    storage: &FrankenStorage,
    conversation_ids: &[i64],
) -> Result<Vec<CanonicalEmbeddingConversationRow>> {
    use crate::franken_sync::compat::OptionalExtension;
    if conversation_ids.is_empty() {
        return Ok(Vec::new());
    }
    // FrankenSQLite's generic two-LEFT-JOIN evaluator materializes the entire
    // conversations table before applying an `IN (...)` predicate. Hydrate
    // requested rows by primary key inside a single read snapshot with cached
    // dimension lookups so memory and I/O scale strictly with the batch size.
    let mut sorted_ids = conversation_ids.to_vec();
    sorted_ids.sort_unstable();
    sorted_ids.dedup();
    let conn = storage.raw();
    let own_snapshot = !conn.as_async().in_transaction();
    if own_snapshot {
        conn.execute("BEGIN DEFERRED")
            .context("begin semantic backfill conversation envelope snapshot")?;
    }
    let result = (|| -> Result<Vec<CanonicalEmbeddingConversationRow>> {
        let mut agents: HashMap<i64, String> = HashMap::new();
        let mut workspaces: HashMap<i64, Option<PathBuf>> = HashMap::new();
        let mut rows = Vec::with_capacity(sorted_ids.len());
        for conversation_id in sorted_ids {
            let Some((
                id,
                agent_id_opt,
                workspace_id,
                external_id,
                title,
                source_path,
                started_at,
                ended_at,
                source_id,
                origin_host,
            )) = conn
                .query_row_map(
                    "SELECT id, agent_id, workspace_id, external_id, title, source_path,
                            started_at, ended_at, source_id, origin_host
                     FROM conversations WHERE id = ?1",
                    &[ParamValue::from(conversation_id)],
                    |row| {
                        Ok((
                            row.get_typed::<i64>(0)?,
                            row.get_typed::<Option<i64>>(1)?,
                            row.get_typed::<Option<i64>>(2)?,
                            row.get_typed::<Option<String>>(3)?,
                            row.get_typed::<Option<String>>(4)?,
                            row.get_typed::<String>(5)?,
                            row.get_typed::<Option<i64>>(6)?,
                            row.get_typed::<Option<i64>>(7)?,
                            row.get_typed::<Option<String>>(8)?,
                            row.get_typed::<Option<String>>(9)?,
                        ))
                    },
                )
                .optional()
                .with_context(|| {
                    format!("fetching semantic backfill conversation envelope {conversation_id}")
                })?
            else {
                continue;
            };
            let agent_slug = if let Some(agent_id) = agent_id_opt {
                if let Some(slug) = agents.get(&agent_id) {
                    slug.clone()
                } else {
                    let slug = conn
                        .query_row_map(
                            "SELECT slug FROM agents WHERE id = ?1",
                            &[ParamValue::from(agent_id)],
                            |row| row.get_typed::<String>(0),
                        )
                        .optional()
                        .context("fetching semantic backfill agent slug")?
                        .unwrap_or_else(|| "unknown".to_string());
                    agents.insert(agent_id, slug.clone());
                    slug
                }
            } else {
                "unknown".to_string()
            };
            let workspace = if let Some(ws_id) = workspace_id {
                if let Some(cached) = workspaces.get(&ws_id) {
                    cached.clone()
                } else {
                    let path = conn
                        .query_row_map(
                            "SELECT path FROM workspaces WHERE id = ?1",
                            &[ParamValue::from(ws_id)],
                            |row| row.get_typed::<String>(0),
                        )
                        .optional()
                        .context("fetching semantic backfill workspace path")?
                        .map(PathBuf::from);
                    workspaces.insert(ws_id, path.clone());
                    path
                }
            } else {
                None
            };
            rows.push(CanonicalEmbeddingConversationRow {
                conversation_id: id,
                agent_slug,
                agent_id: agent_id_opt.unwrap_or(0),
                workspace_id,
                workspace,
                external_id,
                title,
                source_path: PathBuf::from(source_path),
                started_at,
                ended_at,
                source_id,
                origin_host,
            });
        }
        Ok(rows)
    })();
    if own_snapshot {
        let _ = conn.execute("ROLLBACK");
    }
    result
}

/// Per-packet semantic context that supplies the database-internal
/// agent / workspace ids the canonical embedding row carries but the
/// `ConversationPacket` does not (those ids are storage-internal,
/// not part of the packet contract).
///
/// `coding_agent_session_search-ibuuh.32` (sink #3): when a caller
/// already holds packets (rebuild pipeline, salvage replay, repair
/// flows, etc.) it can pair them with their canonical
/// agent_id/workspace_id and drive the semantic preparation consumer
/// without a second storage round-trip.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct SemanticPacketContext {
    pub conversation_id: i64,
    pub agent_id: u32,
    pub workspace_id: u32,
}

/// Packet-driven counterpart to
/// [`packet_embedding_inputs_from_storage_with_progress`]: derives the same
/// `EmbeddingInput` list a fresh storage replay would produce, but
/// without re-querying canonical conversation rows.
///
/// Invariants:
/// - The `i`th element of `contexts` describes the `i`th packet.
/// - Returns `Err` if the lengths disagree, so a callsite cannot
///   silently mis-correlate ids.
/// - `source_id_hash` is derived from `packet.payload.provenance.source_id`
///   the same way `embedding_inputs_from_conversation_packet` derives
///   it from the canonical row, so the produced `EmbeddingInput.source_id`
///   matches both paths byte-for-byte.
///
/// The `semantic_inputs_from_packets_matches_storage_replay`
/// equivalence test pins every produced `EmbeddingInput` field is
/// identical to what the legacy storage-side replay returns for the
/// same canonical corpus, so callers that already hold packets can
/// switch to this helper without changing semantic-index output.
#[allow(dead_code)]
pub(crate) fn semantic_inputs_from_packets(
    packets: &[ConversationPacket],
    contexts: &[SemanticPacketContext],
) -> Result<Vec<EmbeddingInput>> {
    if packets.len() != contexts.len() {
        anyhow::bail!(
            "semantic_inputs_from_packets length mismatch: {} packets vs {} contexts",
            packets.len(),
            contexts.len()
        );
    }
    let mut inputs = Vec::new();
    for (packet, context) in packets.iter().zip(contexts.iter()) {
        let source_id_hash = crc32fast::hash(packet.payload.provenance.source_id.as_bytes());
        for &message_index in &packet.projections.semantic.message_indices {
            let Some(message) = packet.payload.messages.get(message_index) else {
                anyhow::bail!(
                    "packet semantic projection references missing message index {} \
                     (packet has {} messages)",
                    message_index,
                    packet.payload.messages.len()
                );
            };
            inputs.extend(embedding_inputs_from_packet_message(
                context.conversation_id,
                context.agent_id,
                context.workspace_id,
                source_id_hash,
                message,
            ));
        }
    }
    tracing::debug!(
        packets = packets.len(),
        packet_driven = true,
        semantic_inputs = inputs.len(),
        "built semantic inputs from in-memory ConversationPacket batch"
    );
    Ok(inputs)
}

#[cfg(test)]
fn fetch_canonical_embedding_batch(
    storage: &FrankenStorage,
    after_conversation_id: i64,
    max_conversations: usize,
) -> Result<CanonicalEmbeddingBatch> {
    fetch_canonical_embedding_batch_inner(storage, after_conversation_id, max_conversations, None)
}

/// Variant of [`fetch_canonical_embedding_batch`] that additionally
/// filters out canonical messages with `message_id <= after_message_id`
/// when set. This is how sub-fix 2 (`last_message_id` cursor) enforces
/// the "resume MUST advance past `last_message_id`" rule on a partially
/// embedded conversation.
#[cfg(test)]
fn fetch_canonical_embedding_batch_inner(
    storage: &FrankenStorage,
    after_conversation_id: i64,
    max_conversations: usize,
    after_message_id: Option<i64>,
) -> Result<CanonicalEmbeddingBatch> {
    fetch_canonical_embedding_batch_inner_with_caps(
        storage,
        after_conversation_id,
        max_conversations,
        after_message_id,
        SemanticCheckpointCaps::unlimited(),
    )
}

#[cfg(test)]
fn fetch_canonical_embedding_batch_inner_with_caps(
    storage: &FrankenStorage,
    after_conversation_id: i64,
    max_conversations: usize,
    after_message_id: Option<i64>,
    caps: SemanticCheckpointCaps,
) -> Result<CanonicalEmbeddingBatch> {
    let total_conversations = total_semantic_conversations(storage)?;
    fetch_canonical_embedding_batch_inner_with_caps_and_total(
        storage,
        after_conversation_id,
        max_conversations,
        after_message_id,
        caps,
        total_conversations,
        None,
    )
}

fn fetch_canonical_embedding_batch_inner_with_caps_and_total(
    storage: &FrankenStorage,
    after_conversation_id: i64,
    max_conversations: usize,
    after_message_id: Option<i64>,
    caps: SemanticCheckpointCaps,
    total_conversations: u64,
    sink: Option<&SemanticProgressSink>,
) -> Result<CanonicalEmbeddingBatch> {
    let max_conversations = max_conversations.max(1);
    let query_limit = max_conversations.saturating_add(1);
    if let Some(sink) = sink
        && sink.is_active()
    {
        sink.emit(
            SemanticProgressEvent::SelectionCandidatesStart,
            SemanticProgressFields {
                batch_rows: Some(saturating_u64_from_usize(query_limit)),
                rows_total: Some(saturating_u64_from_usize(max_conversations)),
                last_conversation_id: Some(after_conversation_id),
                last_message_id: after_message_id,
                ..Default::default()
            },
        );
    }

    let (mut conversation_ids, candidate_rows_scanned) =
        fetch_bounded_semantic_candidate_conversation_ids(
            storage,
            after_conversation_id,
            after_message_id,
            query_limit,
        )?;

    let candidate_rows_returned = conversation_ids.len();
    let has_more_from_candidate_limit = conversation_ids.len() > max_conversations;
    if has_more_from_candidate_limit {
        conversation_ids.truncate(max_conversations);
    }
    if let Some(sink) = sink
        && sink.is_active()
    {
        sink.emit(
            SemanticProgressEvent::SelectionCandidatesDone,
            SemanticProgressFields {
                batch_rows: Some(saturating_u64_from_usize(conversation_ids.len())),
                rows_processed: Some(saturating_u64_from_usize(candidate_rows_scanned)),
                rows_total: Some(saturating_u64_from_usize(max_conversations)),
                last_conversation_id: Some(
                    conversation_ids
                        .last()
                        .copied()
                        .unwrap_or(after_conversation_id),
                ),
                last_message_id: after_message_id,
                note: Some(format!(
                    "has_more={has_more_from_candidate_limit};eligible_rows={candidate_rows_returned}"
                )),
                ..Default::default()
            },
        );
    }

    if conversation_ids.is_empty() {
        return Ok(CanonicalEmbeddingBatch {
            inputs: Vec::new(),
            conversation_input_spans: Vec::new(),
            conversations_in_batch: 0,
            last_conversation_id: after_conversation_id,
            total_conversations,
            cursor_exhausted: true,
        });
    }

    let conversations = fetch_canonical_embedding_conversations(storage, &conversation_ids)?;

    let (selection, mut grouped_messages) = select_checkpoint_capped_conversations_lazily(
        conversations,
        after_message_id,
        caps,
        |conversation_id| {
            if let Some(after_message_id) = after_message_id {
                storage
                    .fetch_messages_for_lexical_rebuild_after_id(conversation_id, after_message_id)
            } else {
                storage.fetch_messages_for_lexical_rebuild(conversation_id)
            }
        },
    )?;
    let CheckpointCappedSelection {
        conversations,
        last_conversation_id,
        stopped_before_candidate,
    } = selection;
    let (inputs, conversation_input_spans, _) =
        packet_embedding_inputs_with_spans_from_materialized_canonical_messages(
            &conversations,
            &mut grouped_messages,
            |_| true,
        );

    let conversations_in_batch = u64::try_from(conversations.len()).unwrap_or(u64::MAX);
    let cursor_exhausted = !has_more_from_candidate_limit && !stopped_before_candidate;
    tracing::debug!(
        conversations_in_batch,
        cursor_exhausted,
        packet_driven = true,
        semantic_inputs = inputs.len(),
        max_messages_per_checkpoint = caps.max_messages,
        max_bytes_per_checkpoint = caps.max_bytes,
        ?after_message_id,
        "built semantic backfill batch from ConversationPacket canonical replay"
    );

    Ok(CanonicalEmbeddingBatch {
        inputs,
        conversation_input_spans,
        conversations_in_batch,
        last_conversation_id: last_conversation_id.unwrap_or(after_conversation_id),
        total_conversations,
        cursor_exhausted,
    })
}

struct CheckpointCappedSelection {
    conversations: Vec<CanonicalEmbeddingConversationRow>,
    last_conversation_id: Option<i64>,
    stopped_before_candidate: bool,
}

fn select_checkpoint_capped_conversations_lazily<F>(
    conversations: Vec<CanonicalEmbeddingConversationRow>,
    after_message_id: Option<i64>,
    caps: SemanticCheckpointCaps,
    mut load_messages: F,
) -> Result<(CheckpointCappedSelection, HashMap<i64, Vec<Message>>)>
where
    F: FnMut(i64) -> Result<Vec<Message>>,
{
    let mut selected = Vec::new();
    let mut grouped_messages = HashMap::new();
    let mut selected_messages = 0usize;
    let mut selected_bytes = 0u64;
    let mut last_conversation_id = None;
    let mut stopped_before_candidate = false;

    for conversation in conversations {
        let message_cap_full = caps.message_limited()
            && !selected.is_empty()
            && selected_messages >= caps.max_messages;
        let byte_cap_full =
            caps.byte_limited() && !selected.is_empty() && selected_bytes >= caps.max_bytes;
        if message_cap_full || byte_cap_full {
            stopped_before_candidate = true;
            break;
        }

        let mut messages = load_messages(conversation.conversation_id)?;
        if let Some(min_exclusive) = after_message_id {
            messages.retain(|message| message.id.is_some_and(|id| id > min_exclusive));
        }
        if messages.is_empty() {
            // This candidate was actually inspected. Advancing past it avoids
            // replaying an all-empty page selected through stale tail metadata.
            // Unread and over-budget nonempty candidates never reach this arm.
            last_conversation_id = Some(conversation.conversation_id);
            continue;
        }

        let message_count = messages.len();
        let byte_count = messages
            .iter()
            .map(|message| saturating_u64_from_usize(message.content.len()))
            .fold(0u64, u64::saturating_add);
        let would_exceed_messages = caps.message_limited()
            && !selected.is_empty()
            && selected_messages.saturating_add(message_count) > caps.max_messages;
        let would_exceed_bytes = caps.byte_limited()
            && !selected.is_empty()
            && selected_bytes.saturating_add(byte_count) > caps.max_bytes;
        if would_exceed_messages || would_exceed_bytes {
            stopped_before_candidate = true;
            tracing::debug!(
                conversation_id = conversation.conversation_id,
                selected_conversations = selected.len(),
                selected_messages,
                selected_bytes,
                candidate_messages = message_count,
                candidate_bytes = byte_count,
                max_messages_per_checkpoint = caps.max_messages,
                max_bytes_per_checkpoint = caps.max_bytes,
                "semantic checkpoint cap stopped this batch before the next full conversation"
            );
            break;
        }

        selected_messages = selected_messages.saturating_add(message_count);
        selected_bytes = selected_bytes.saturating_add(byte_count);
        last_conversation_id = Some(conversation.conversation_id);
        grouped_messages.insert(conversation.conversation_id, messages);
        selected.push(conversation);
    }

    Ok((
        CheckpointCappedSelection {
            conversations: selected,
            last_conversation_id,
            stopped_before_candidate,
        },
        grouped_messages,
    ))
}

#[cfg(test)]
pub(crate) fn packet_embedding_inputs_from_storage(
    storage: &FrankenStorage,
) -> Result<Vec<EmbeddingInput>> {
    Ok(fetch_canonical_embedding_batch(storage, 0, usize::MAX)?.inputs)
}

/// Collect every canonical semantic input while reporting bounded replay
/// progress in conversation units.
///
/// The direct `cass index --semantic` path ultimately needs the complete input
/// vector for embedding, but replaying the canonical database can itself take
/// long enough to deserve an honest phase counter. Reuse the same bounded
/// visitor as reconciliation so callers see progress after each fully
/// materialized conversation batch rather than one synthetic jump after an
/// unbounded query.
pub(crate) fn packet_embedding_inputs_from_storage_with_progress<F>(
    storage: &FrankenStorage,
    on_progress: F,
) -> Result<Vec<EmbeddingInput>>
where
    F: FnMut(usize, usize),
{
    let mut inputs = Vec::new();
    visit_packet_embedding_inputs_from_storage_with_limits_and_progress(
        storage,
        DEFAULT_SEMANTIC_RECONCILIATION_SCAN_CONVERSATIONS,
        SemanticCheckpointCaps {
            max_messages: DEFAULT_SEMANTIC_MAX_MESSAGES_PER_CHECKPOINT,
            max_bytes: DEFAULT_SEMANTIC_MAX_BYTES_PER_CHECKPOINT,
        },
        |input| {
            inputs.push(input);
            Ok(())
        },
        on_progress,
    )?;
    Ok(inputs)
}

/// Replay canonical semantic inputs in bounded conversation batches.
///
/// Reconciliation needs to inspect every canonical document identity, but it
/// must not retain every message body merely to discover a small repair delta.
/// The callback therefore receives each input by value while this helper keeps
/// only one bounded replay batch resident at a time.
pub(crate) fn visit_packet_embedding_inputs_from_storage<F>(
    storage: &FrankenStorage,
    visit: F,
) -> Result<()>
where
    F: FnMut(EmbeddingInput) -> Result<()>,
{
    visit_packet_embedding_inputs_from_storage_with_limits(
        storage,
        DEFAULT_SEMANTIC_RECONCILIATION_SCAN_CONVERSATIONS,
        SemanticCheckpointCaps {
            max_messages: DEFAULT_SEMANTIC_MAX_MESSAGES_PER_CHECKPOINT,
            max_bytes: DEFAULT_SEMANTIC_MAX_BYTES_PER_CHECKPOINT,
        },
        visit,
    )
}

fn visit_packet_embedding_inputs_from_storage_with_limits<F>(
    storage: &FrankenStorage,
    max_conversations: usize,
    caps: SemanticCheckpointCaps,
    visit: F,
) -> Result<()>
where
    F: FnMut(EmbeddingInput) -> Result<()>,
{
    visit_packet_embedding_inputs_from_storage_with_limits_and_progress(
        storage,
        max_conversations,
        caps,
        visit,
        |_, _| {},
    )
}

fn visit_packet_embedding_inputs_from_storage_with_limits_and_progress<F, P>(
    storage: &FrankenStorage,
    max_conversations: usize,
    caps: SemanticCheckpointCaps,
    mut visit: F,
    mut on_progress: P,
) -> Result<()>
where
    F: FnMut(EmbeddingInput) -> Result<()>,
    P: FnMut(usize, usize),
{
    let mut after_conversation_id = 0i64;
    let total_conversations = total_semantic_conversations(storage)?;
    let total_conversations_usize = usize::try_from(total_conversations).unwrap_or(usize::MAX);
    let mut processed_conversations = 0_u64;
    loop {
        let batch = fetch_canonical_embedding_batch_inner_with_caps_and_total(
            storage,
            after_conversation_id,
            max_conversations,
            None,
            caps,
            total_conversations,
            None,
        )?;
        for input in batch.inputs {
            visit(input)?;
        }
        processed_conversations =
            processed_conversations.saturating_add(batch.conversations_in_batch);
        on_progress(
            usize::try_from(processed_conversations).unwrap_or(usize::MAX),
            total_conversations_usize,
        );
        if batch.cursor_exhausted {
            return Ok(());
        }
        if batch.last_conversation_id <= after_conversation_id {
            bail!(
                "canonical semantic reconciliation scan did not advance beyond conversation \
                 {after_conversation_id}"
            );
        }
        after_conversation_id = batch.last_conversation_id;
    }
}

fn packet_embedding_inputs_from_selected_canonical_messages<F>(
    storage: &FrankenStorage,
    conversation_ids: &[i64],
    include_message: F,
) -> Result<(Vec<EmbeddingInput>, Option<i64>)>
where
    F: FnMut(&Message) -> bool,
{
    if conversation_ids.is_empty() {
        return Ok((Vec::new(), None));
    }

    let conversations = fetch_canonical_embedding_conversations(storage, conversation_ids)?;
    let mut grouped_messages =
        storage.fetch_messages_for_lexical_rebuild_batch(conversation_ids, None, None)?;
    Ok(
        packet_embedding_inputs_from_materialized_canonical_messages(
            &conversations,
            &mut grouped_messages,
            include_message,
        ),
    )
}

fn packet_embedding_inputs_from_materialized_canonical_messages<F>(
    conversations: &[CanonicalEmbeddingConversationRow],
    grouped_messages: &mut HashMap<i64, Vec<Message>>,
    include_message: F,
) -> (Vec<EmbeddingInput>, Option<i64>)
where
    F: FnMut(&Message) -> bool,
{
    let (inputs, _, raw_max_message_id) =
        packet_embedding_inputs_with_spans_from_materialized_canonical_messages(
            conversations,
            grouped_messages,
            include_message,
        );
    (inputs, raw_max_message_id)
}

fn packet_embedding_inputs_with_spans_from_materialized_canonical_messages<F>(
    conversations: &[CanonicalEmbeddingConversationRow],
    grouped_messages: &mut HashMap<i64, Vec<Message>>,
    mut include_message: F,
) -> (Vec<EmbeddingInput>, Vec<ConversationInputSpan>, Option<i64>)
where
    F: FnMut(&Message) -> bool,
{
    let mut inputs = Vec::new();
    let mut spans = Vec::with_capacity(conversations.len());
    let mut raw_max_message_id: Option<i64> = None;

    for conversation in conversations {
        let mut messages = grouped_messages
            .remove(&conversation.conversation_id)
            .unwrap_or_default();
        messages.retain(|message| {
            let keep = include_message(message);
            if keep && let Some(message_id) = message.id {
                raw_max_message_id =
                    Some(raw_max_message_id.map_or(message_id, |current| current.max(message_id)));
            }
            keep
        });
        if messages.is_empty() {
            continue;
        }

        let start = inputs.len();
        let provenance = canonical_embedding_packet_provenance(conversation);
        let canonical = canonical_embedding_conversation(conversation, &provenance, messages);
        let packet = ConversationPacket::from_canonical_replay(&canonical, provenance);
        inputs.extend(embedding_inputs_from_conversation_packet(
            conversation,
            &packet,
        ));
        let end = inputs.len();
        if end > start {
            spans.push((conversation.conversation_id, start, end));
        }
    }

    (inputs, spans, raw_max_message_id)
}

// Keep discovery in message primary-key order. FrankenSQLite's DISTINCT +
// conversation ordering plan rewinds the messages table even with an id bound,
// making a small semantic catch-up walk historical messages. Deduplicate while
// streaming the tail so both the scan and retained IDs follow the actual delta.
#[cfg(test)]
const SEMANTIC_CATCH_UP_CONVERSATION_IDS_SQL: &str =
    "SELECT conversation_id FROM messages WHERE id > ?1 ORDER BY id ASC";

#[cfg(test)]
fn semantic_catch_up_conversation_ids(
    storage: &FrankenStorage,
    since_message_id: i64,
) -> Result<Vec<i64>> {
    let mut conversation_ids = BTreeSet::new();
    storage
        .raw()
        .query_with_params_for_each(
            SEMANTIC_CATCH_UP_CONVERSATION_IDS_SQL,
            &[SqliteValue::Integer(since_message_id)],
            |row| {
                conversation_ids.insert(row.get_typed::<i64>(0)?);
                Ok(())
            },
        )
        .with_context(|| {
            format!(
                "fetching canonical semantic catch-up conversation ids after message {since_message_id}"
            )
        })?;
    Ok(conversation_ids.into_iter().collect())
}

#[cfg(test)]
pub(crate) fn packet_embedding_inputs_from_storage_since(
    storage: &FrankenStorage,
    since_message_id: i64,
) -> Result<CanonicalIncrementalEmbeddingBatch> {
    let conversation_ids = semantic_catch_up_conversation_ids(storage, since_message_id)?;

    if conversation_ids.is_empty() {
        return Ok(CanonicalIncrementalEmbeddingBatch {
            inputs: Vec::new(),
            conversations_in_batch: 0,
            raw_max_message_id: None,
        });
    }

    let (inputs, raw_max_message_id) = packet_embedding_inputs_from_selected_canonical_messages(
        storage,
        &conversation_ids,
        |message| message.id.is_some_and(|id| id > since_message_id),
    )?;

    let conversations_in_batch = u64::try_from(conversation_ids.len()).unwrap_or(u64::MAX);
    tracing::debug!(
        since_message_id,
        conversations_in_batch,
        packet_driven = true,
        semantic_inputs = inputs.len(),
        "built semantic catch-up batch from ConversationPacket canonical replay"
    );

    Ok(CanonicalIncrementalEmbeddingBatch {
        inputs,
        conversations_in_batch,
        raw_max_message_id,
    })
}

pub(crate) fn packet_embedding_inputs_from_storage_for_message_ids(
    storage: &FrankenStorage,
    conversation_ids: &[i64],
    message_ids: &HashSet<i64>,
) -> Result<Vec<EmbeddingInput>> {
    if conversation_ids.is_empty() || message_ids.is_empty() {
        return Ok(Vec::new());
    }

    let (inputs, raw_max_message_id) = packet_embedding_inputs_from_selected_canonical_messages(
        storage,
        conversation_ids,
        |message| message.id.is_some_and(|id| message_ids.contains(&id)),
    )?;
    tracing::debug!(
        conversations_in_batch = conversation_ids.len(),
        selected_message_ids = message_ids.len(),
        semantic_inputs = inputs.len(),
        raw_max_message_id,
        packet_driven = true,
        "built selected semantic batch from ConversationPacket canonical replay"
    );

    Ok(inputs)
}

struct Prepared<'a> {
    msg: &'a EmbeddingInput,
    canonical: String,
    hash: [u8; 32],
}

/// An invocation owns its reuse table. Vectors stay in the required output
/// records; entries borrow the original input text and retain an output index.
/// A content hash selects a bucket, never establishes text equality.
#[derive(Default)]
struct ExactEmbeddingReuse<'a> {
    by_hash: HashMap<[u8; 32], Vec<(&'a str, usize)>>,
}

impl<'a> ExactEmbeddingReuse<'a> {
    fn lookup(&self, prepared: &Prepared<'_>) -> Option<usize> {
        self.by_hash
            .get(&prepared.hash)?
            .iter()
            .find_map(|(raw, output_index)| {
                // Recheck exact canonical equality only on a hash hit. Borrowing
                // the input avoids retaining a second corpus of canonical text
                // when a full index passes the entire archive in one invocation.
                (canonicalize_for_embedding(raw) == prepared.canonical).then_some(*output_index)
            })
    }

    fn insert(&mut self, prepared: &Prepared<'a>, output_index: usize) {
        self.by_hash
            .entry(prepared.hash)
            .or_default()
            .push((prepared.msg.content.as_str(), output_index));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MemoizedPreparedMessage {
    canonical: String,
    hash: [u8; 32],
}

fn semantic_prep_memo_key(content: &str) -> MemoKey {
    MemoKey::new(
        MemoContentHash::from_bytes(content_hash(content).to_vec()),
        SEMANTIC_PREP_MEMO_ALGORITHM,
        SEMANTIC_PREP_MEMO_VERSION,
    )
}

fn memo_counter_delta(after: u64, before: u64) -> u64 {
    after.saturating_sub(before)
}

fn trace_semantic_prep_memo_window(
    window_index: usize,
    window_len: usize,
    prepared_len: usize,
    entry_capacity: usize,
    before: &crate::indexer::memoization::MemoCacheStats,
    after: &crate::indexer::memoization::MemoCacheStats,
) {
    tracing::trace!(
        algorithm = SEMANTIC_PREP_MEMO_ALGORITHM,
        algorithm_version = SEMANTIC_PREP_MEMO_VERSION,
        window_index,
        window_len,
        prepared_messages = prepared_len,
        skipped_messages = window_len.saturating_sub(prepared_len),
        hit_delta = memo_counter_delta(after.hits, before.hits),
        miss_delta = memo_counter_delta(after.misses, before.misses),
        insert_delta = memo_counter_delta(after.inserts, before.inserts),
        evictions_capacity_delta =
            memo_counter_delta(after.evictions_capacity, before.evictions_capacity),
        quarantined_delta = memo_counter_delta(after.quarantined, before.quarantined),
        live_entries = after.live_entries,
        entry_capacity,
        "semantic prep memo cache window"
    );
}

fn trace_semantic_prep_memo_audit(audit: &MemoCacheAuditRecord) {
    tracing::trace!(?audit, "semantic prep memo cache audit");
}

fn prepare_window_with_memo<'a>(
    window: &'a [EmbeddingInput],
    cache: &mut ContentAddressedMemoCache<MemoizedPreparedMessage>,
) -> Vec<Prepared<'a>> {
    window
        .iter()
        .filter_map(|msg| {
            let key = semantic_prep_memo_key(&msg.content);
            let (lookup, lookup_audit) = cache.get_with_audit(&key);
            trace_semantic_prep_memo_audit(&lookup_audit);
            match lookup {
                MemoLookup::Hit { value } => Some(Prepared {
                    msg,
                    canonical: value.canonical,
                    hash: value.hash,
                }),
                MemoLookup::Miss | MemoLookup::Quarantined { .. } => {
                    let canonical = canonicalize_for_embedding(&msg.content);
                    if canonical.is_empty() {
                        return None;
                    }
                    let hash = content_hash(&canonical);
                    let insert_audit = cache.insert_with_audit(
                        key,
                        MemoizedPreparedMessage {
                            canonical: canonical.clone(),
                            hash,
                        },
                    );
                    trace_semantic_prep_memo_audit(&insert_audit);
                    Some(Prepared {
                        msg,
                        canonical,
                        hash,
                    })
                }
            }
        })
        .collect()
}

/// Canonicalize + hash a window of messages. Default is serial; opt in to
/// the rayon-parallel path via `CASS_SEMANTIC_PREP_PARALLEL=1` (see the
/// `parallel_prep_enabled` docstring for why it is not the default).
/// Parallel results preserve input order via `par_iter().filter_map().collect()`.
/// Messages whose canonical form is empty are filtered out so the embedder
/// batch is never polluted with useless inputs.
fn prepare_window<'a>(window: &'a [EmbeddingInput], serial: bool) -> Vec<Prepared<'a>> {
    let prep = |msg: &'a EmbeddingInput| -> Option<Prepared<'a>> {
        let canonical = canonicalize_for_embedding(&msg.content);
        if canonical.is_empty() {
            return None;
        }
        let hash = content_hash(&canonical);
        Some(Prepared {
            msg,
            canonical,
            hash,
        })
    };

    if serial {
        window.iter().filter_map(prep).collect()
    } else {
        window.par_iter().filter_map(prep).collect()
    }
}

/// Split a prepared window into contiguous, length-aware embed batches (cass
/// #309).
///
/// Each returned batch holds at most `max_count` rows AND keeps
/// `row_count × max_canonical_len ≤ char_budget`, so a batch that contains a
/// long message stays small and the embedder's padded `batch × max_seq²`
/// working set stays bounded regardless of corpus content. A single message
/// longer than `char_budget` becomes its own one-row batch (never dropped).
/// Order is preserved — callers still zip results back to inputs positionally.
/// `char_budget == 0` disables the byte bound (fixed `max_count` chunks,
/// pre-#309 behavior).
fn length_aware_batches<'p, 'a>(
    prepared: &'p [Prepared<'a>],
    max_count: usize,
    char_budget: usize,
) -> Vec<&'p [Prepared<'a>]> {
    let max_count = max_count.max(1);
    let mut batches: Vec<&'p [Prepared<'a>]> = Vec::new();
    if prepared.is_empty() {
        return batches;
    }
    let mut start = 0usize;
    let mut max_len = 0usize;
    for (i, item) in prepared.iter().enumerate() {
        let len = item.canonical.len();
        let count = i - start + 1;
        let prospective_max = max_len.max(len);
        // Keep at least one row per batch: only split on the budget once the
        // in-progress batch already holds a row (`count > 1`), so a lone
        // over-budget message still forms its own batch rather than looping.
        let over_budget =
            char_budget > 0 && count > 1 && count.saturating_mul(prospective_max) > char_budget;
        if count > max_count || over_budget {
            batches.push(&prepared[start..i]);
            start = i;
            max_len = len;
        } else {
            max_len = prospective_max;
        }
    }
    batches.push(&prepared[start..]);
    batches
}

fn flush_prepared_batch<'a>(
    batch: &[Prepared<'a>],
    embeddings: &mut Vec<EmbeddedMessage>,
    pb: &ProgressBar,
    embedder: &dyn Embedder,
    mut reuse: Option<&mut ExactEmbeddingReuse<'a>>,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }

    enum VectorSource {
        PriorOutput(usize),
        Fresh(usize),
    }

    let mut plan = Vec::with_capacity(batch.len());
    let mut fresh: Vec<&Prepared<'_>> = Vec::new();
    let mut fresh_by_text: HashMap<&str, usize> = HashMap::new();
    for prepared in batch {
        if let Some(output_index) = reuse.as_ref().and_then(|cache| cache.lookup(prepared)) {
            plan.push(VectorSource::PriorOutput(output_index));
        } else if let Some(fresh_index) = reuse
            .as_ref()
            .and_then(|_| fresh_by_text.get(prepared.canonical.as_str()))
        {
            plan.push(VectorSource::Fresh(*fresh_index));
        } else {
            let fresh_index = fresh.len();
            if reuse.is_some() {
                fresh_by_text.insert(prepared.canonical.as_str(), fresh_index);
            }
            fresh.push(prepared);
            plan.push(VectorSource::Fresh(fresh_index));
        }
    }
    let texts: Vec<&str> = fresh.iter().map(|p| p.canonical.as_str()).collect();
    let vectors = if texts.is_empty() {
        Vec::new()
    } else {
        embedder
            .embed_batch_sync(&texts)
            .map_err(|e| anyhow::anyhow!("embedding failed: {e}"))?
    };

    if vectors.len() != fresh.len() {
        bail!(
            "embedder returned {} embeddings for {} inputs",
            vectors.len(),
            fresh.len()
        );
    }

    // Admit every fresh vector before extending either the outputs or reuse
    // table. A malformed batch cannot supply a cached result to a later row.
    for (prepared, vector) in fresh.iter().zip(&vectors) {
        validate_embedding_vector(vector, embedder.dimension(), prepared.msg.message_id)?;
    }
    let mut vectors: Vec<_> = vectors.into_iter().map(Some).collect();
    let mut fresh_outputs = vec![0usize; fresh.len()];
    for (prepared, source) in batch.iter().zip(plan) {
        let (vector, first_occurrence) = match source {
            VectorSource::PriorOutput(output_index) => {
                (embeddings[output_index].embedding.clone(), false)
            }
            VectorSource::Fresh(fresh_index) => match vectors[fresh_index].take() {
                Some(vector) => {
                    fresh_outputs[fresh_index] = embeddings.len();
                    (vector, true)
                }
                None => (
                    embeddings[fresh_outputs[fresh_index]].embedding.clone(),
                    false,
                ),
            },
        };
        if let Some(cache) = reuse.as_mut()
            && first_occurrence
        {
            cache.insert(prepared, embeddings.len());
        }
        embeddings.push(EmbeddedMessage {
            message_id: prepared.msg.message_id,
            created_at_ms: prepared.msg.created_at_ms,
            agent_id: prepared.msg.agent_id,
            workspace_id: prepared.msg.workspace_id,
            source_id: prepared.msg.source_id,
            role: prepared.msg.role,
            chunk_idx: prepared.msg.chunk_idx,
            content_hash: prepared.hash,
            embedding: vector,
        });
    }

    pb.inc(saturating_u64_from_usize(batch.len()));
    Ok(())
}

fn validate_embedding_vector(
    vector: &[f32],
    expected_dimension: usize,
    message_id: u64,
) -> Result<()> {
    if vector.len() != expected_dimension {
        bail!(
            "embedding dimension mismatch: expected {}, got {}",
            expected_dimension,
            vector.len()
        );
    }
    if vector.iter().any(|value| !value.is_finite()) {
        bail!("embedding for message {message_id} contains a non-finite value");
    }
    Ok(())
}

pub struct SemanticIndexer {
    embedder: Box<dyn Embedder>,
    batch_size: usize,
    // Only the concrete CASS factory admits the hash and English native
    // MiniLM producers. Multilingual retains uncached batches until qualified.
    exact_reuse: bool,
    external_cancelled: Option<crate::search::external_embedder::CancelCheck>,
    replay_cache: replay_cache::CanonicalReplayCache,
}

impl SemanticIndexer {
    pub fn new(embedder_type: &str, data_dir: Option<&Path>) -> Result<Self> {
        Self::new_with_cancel(embedder_type, data_dir, std::sync::Arc::new(|| false))
    }

    /// A job owner can share its cancellation flag with endpoint requests.
    /// Defaults/local choices do not consult external configuration at all.
    pub fn new_with_cancel(
        embedder_type: &str,
        data_dir: Option<&Path>,
        cancelled: crate::search::external_embedder::CancelCheck,
    ) -> Result<Self> {
        use crate::search::external_embedder::{EXTERNAL_EMBEDDER, ExternalEmbedder};

        if embedder_type.trim().eq_ignore_ascii_case(EXTERNAL_EMBEDDER) {
            let embedder =
                ExternalEmbedder::from_env_with_cancel(std::sync::Arc::clone(&cancelled))
                    .context("external embedding preflight failed; archive text was not sent")?;
            return Ok(Self {
                embedder: Box::new(embedder),
                batch_size: resolved_default_batch_size(),
                // Endpoint probes do not qualify the local exact-reuse contract.
                exact_reuse: false,
                external_cancelled: Some(cancelled),
                replay_cache: replay_cache::CanonicalReplayCache::default(),
            });
        }
        let exact_reuse = embedder_type == "hash"
            || FastEmbedder::canonical_name(embedder_type) == Some("minilm");
        let embedder: Box<dyn Embedder> = match embedder_type {
            "hash" => Box::new(HashEmbedder::default()),
            other => {
                let embedder_name = FastEmbedder::canonical_name(other)
                    .ok_or_else(|| anyhow::anyhow!("unknown embedder: {other}"))?;
                let dir = data_dir
                    .ok_or_else(|| anyhow::anyhow!("data_dir required for native embedder"))?;
                Box::new(
                    FastEmbedder::load_by_name(dir, embedder_name)
                        .map_err(|e| anyhow::anyhow!("native embedder unavailable: {e}"))?,
                )
            }
        };

        Ok(Self {
            embedder,
            batch_size: resolved_default_batch_size(),
            exact_reuse,
            external_cancelled: None,
            replay_cache: replay_cache::CanonicalReplayCache::default(),
        })
    }

    /// Construct a consented provider without global environment mutation.
    /// Preflight completes before the indexer can read or persist archive rows.
    pub fn with_external_config(
        config: crate::search::external_embedder::ExternalEmbeddingConfig,
        cancelled: crate::search::external_embedder::CancelCheck,
    ) -> Result<Self> {
        let embedder = crate::search::external_embedder::ExternalEmbedder::connect(
            config,
            std::sync::Arc::clone(&cancelled),
        )
        .context("external embedding preflight failed; archive text was not sent")?;
        Ok(Self {
            embedder: Box::new(embedder),
            batch_size: resolved_default_batch_size(),
            exact_reuse: false,
            external_cancelled: Some(cancelled),
            replay_cache: replay_cache::CanonicalReplayCache::default(),
        })
    }

    pub(super) fn check_external_cancelled(&self) -> Result<()> {
        if self
            .external_cancelled
            .as_ref()
            .is_some_and(|cancelled| cancelled())
        {
            bail!(
                "external_cancelled: incomplete batch was not committed; resume the last durable checkpoint"
            );
        }
        Ok(())
    }

    pub fn with_batch_size(mut self, batch_size: usize) -> Result<Self> {
        if batch_size == 0 {
            bail!("batch_size must be > 0");
        }
        self.batch_size = batch_size;
        Ok(self)
    }

    pub fn batch_size(&self) -> usize {
        self.batch_size
    }

    pub fn embedder_id(&self) -> &str {
        self.embedder.id()
    }

    pub fn embedder_dimension(&self) -> usize {
        self.embedder.dimension()
    }

    /// Embed the separately versioned, already bounded title representation.
    /// Titles never enter message passage splitting or acquire message IDs.
    pub(crate) fn embed_title_texts(&self, titles: &[&str]) -> Result<Vec<Vec<f32>>> {
        use crate::search::title_index::{TITLE_MAX_INPUT_CHARS, title_model_revision};

        ensure!(
            title_model_revision(self.embedder_id()).is_some(),
            "independent title indexing requires a native or hash embedder"
        );
        let mut vectors = Vec::with_capacity(titles.len());
        for batch in titles.chunks(self.batch_size) {
            self.check_external_cancelled()?;
            ensure!(
                batch.iter().all(|text| !text.is_empty()
                    && text.chars().take(TITLE_MAX_INPUT_CHARS + 1).count()
                        <= TITLE_MAX_INPUT_CHARS),
                "title embedding input violates the bounded representation"
            );
            let embedded = self.embedder.embed_batch_sync(batch)?;
            ensure!(
                embedded.len() == batch.len(),
                "title embedding count mismatch"
            );
            for vector in &embedded {
                ensure!(
                    vector.len() == self.embedder_dimension()
                        && vector.iter().all(|value| value.is_finite()),
                    "invalid title embedding dimension or values"
                );
            }
            vectors.extend(embedded);
        }
        Ok(vectors)
    }

    fn vector_space_revision(&self) -> Result<&'static str> {
        expected_vector_space_revision(self.embedder_id()).ok_or_else(|| {
            anyhow::anyhow!(
                "no vector-space revision registered for embedder {}",
                self.embedder_id()
            )
        })
    }

    pub fn embed_messages(&self, messages: &[EmbeddingInput]) -> Result<Vec<EmbeddedMessage>> {
        self.embed_messages_with_sink(messages, &SemanticProgressSink::disabled())
    }

    /// Embed messages while reporting how many input rows have been fully
    /// handled. Rows rejected during canonical preparation count as handled so
    /// the caller's phase counter always reaches its declared total.
    pub(crate) fn embed_messages_with_progress<F>(
        &self,
        messages: &[EmbeddingInput],
        on_progress: F,
    ) -> Result<Vec<EmbeddedMessage>>
    where
        F: FnMut(usize, usize),
    {
        self.embed_messages_with_sink_and_progress(
            messages,
            &SemanticProgressSink::disabled(),
            on_progress,
        )
    }

    /// Variant of [`embed_messages`] that emits `embed_batch_*` events
    /// into the given JSONL sink. The sink is silent unless
    /// `CASS_SEMANTIC_PROGRESS_JSONL` is set, so this path is safe to
    /// take in production.
    pub fn embed_messages_with_sink(
        &self,
        messages: &[EmbeddingInput],
        sink: &SemanticProgressSink,
    ) -> Result<Vec<EmbeddedMessage>> {
        self.embed_messages_with_sink_and_progress(messages, sink, |_, _| {})
    }

    fn embed_messages_with_sink_and_progress<F>(
        &self,
        messages: &[EmbeddingInput],
        sink: &SemanticProgressSink,
        mut on_progress: F,
    ) -> Result<Vec<EmbeddedMessage>>
    where
        F: FnMut(usize, usize),
    {
        self.check_external_cancelled()?;
        if messages.is_empty() {
            on_progress(0, 0);
            return Ok(Vec::new());
        }

        let show_progress = std::io::stderr().is_terminal();
        let pb = ProgressBar::new(saturating_u64_from_usize(messages.len()));
        if show_progress {
            let style = ProgressStyle::default_bar()
                .template("{spinner:.green} [{bar:40.cyan/blue}] {pos}/{len} passages embedded")
                .unwrap_or_else(|_| ProgressStyle::default_bar());
            pb.set_style(style);
        } else {
            pb.set_draw_target(ProgressDrawTarget::hidden());
        }

        let mut embeddings = Vec::with_capacity(messages.len());
        let mut exact_reuse = self.exact_reuse.then(ExactEmbeddingReuse::default);

        // Process the corpus in windows of ~4 batches. Within each window,
        // rayon parallelizes the canonicalize + hash prep across cores; the
        // ONNX embedder is then fed serially in `batch_size` chunks so its
        // internal thread pool stays saturated without being starved by the
        // single-threaded prep loop we had before. `with_batch_size` and
        // `resolved_default_batch_size` both guarantee `batch_size >= 1`,
        // so saturating_mul(4) is always >= batch_size — no further clamp.
        let window = self.batch_size.saturating_mul(4);
        let serial_prep = !parallel_prep_enabled();
        let prep_memo_capacity = resolved_semantic_prep_memo_capacity();
        let mut prep_memo =
            serial_prep.then(|| ContentAddressedMemoCache::with_capacity(prep_memo_capacity));
        let mut batch_index: u64 = 0;
        let mut rows_processed: u64 = 0;
        let rows_total = u64::try_from(messages.len()).ok();
        let warn_after_ms = resolved_semantic_embed_batch_warn_after_ms();
        let fail_after_ms = resolved_semantic_embed_batch_fail_after_ms();
        // cass #309: bound `row_count × max_canonical_len` per embed batch for
        // local ONNX embedders so a long message can't inflate a fixed-128
        // batch's padded tensor to multiple GB. External HTTP providers use
        // their own request batch/byte limits unless explicitly overridden
        // via CASS_SEMANTIC_EMBED_BATCH_CHAR_BUDGET (GH #599).
        let embed_char_budget =
            resolved_semantic_embed_batch_char_budget_for_embedder(self.embedder.id());
        for (window_index, window_slice) in messages.chunks(window).enumerate() {
            self.check_external_cancelled()?;
            let prepared_window = match prep_memo.as_mut() {
                Some(cache) => {
                    let stats_before = cache.stats().clone();
                    let prepared_window = prepare_window_with_memo(window_slice, cache);
                    trace_semantic_prep_memo_window(
                        window_index,
                        window_slice.len(),
                        prepared_window.len(),
                        prep_memo_capacity,
                        &stats_before,
                        cache.stats(),
                    );
                    prepared_window
                }
                None => prepare_window(window_slice, false),
            };
            let skipped_in_window = window_slice.len() - prepared_window.len();
            if skipped_in_window > 0 {
                pb.inc(saturating_u64_from_usize(skipped_in_window));
                rows_processed =
                    rows_processed.saturating_add(saturating_u64_from_usize(skipped_in_window));
                on_progress(
                    usize::try_from(rows_processed).unwrap_or(usize::MAX),
                    messages.len(),
                );
            }

            for batch in length_aware_batches(&prepared_window, self.batch_size, embed_char_budget)
            {
                let batch_rows = u64::try_from(batch.len()).unwrap_or(u64::MAX);
                // Sum the canonicalized byte count so an operator can
                // distinguish a stalled inference from a stalled query —
                // a tiny `bytes` value paired with a long batch wall-time
                // points at the model; a huge `bytes` paired with a short
                // wall-time points at the storage side.
                let batch_bytes: u64 = batch
                    .iter()
                    .map(|p| saturating_u64_from_usize(p.canonical.len()))
                    .sum();
                if sink.is_active() {
                    sink.emit(
                        SemanticProgressEvent::EmbedBatchStart,
                        SemanticProgressFields {
                            batch_index: Some(batch_index),
                            batch_rows: Some(batch_rows),
                            rows_processed: Some(rows_processed),
                            rows_total,
                            bytes: Some(batch_bytes),
                            ..Default::default()
                        },
                    );
                }
                let batch_started = Instant::now();
                flush_prepared_batch(
                    batch,
                    &mut embeddings,
                    &pb,
                    self.embedder.as_ref(),
                    exact_reuse.as_mut(),
                )?;
                let elapsed_ms = saturating_u64_from_millis(batch_started.elapsed().as_millis());
                rows_processed = rows_processed.saturating_add(batch_rows);
                on_progress(
                    usize::try_from(rows_processed).unwrap_or(usize::MAX),
                    messages.len(),
                );
                if warn_after_ms > 0 && elapsed_ms > warn_after_ms {
                    tracing::warn!(
                        batch_index,
                        elapsed_ms,
                        warn_after_ms,
                        batch_rows,
                        batch_bytes,
                        embedder = self.embedder_id(),
                        "semantic embed batch exceeded watchdog warning threshold"
                    );
                }
                if fail_after_ms > 0 && elapsed_ms > fail_after_ms {
                    bail!(
                        "semantic embed batch {batch_index} took {elapsed_ms}ms, exceeding \
                         CASS_SEMANTIC_EMBED_BATCH_FAIL_AFTER_MS={fail_after_ms}"
                    );
                }
                if sink.is_active() {
                    sink.emit(
                        SemanticProgressEvent::EmbedBatchDone,
                        SemanticProgressFields {
                            batch_index: Some(batch_index),
                            batch_rows: Some(batch_rows),
                            rows_processed: Some(rows_processed),
                            rows_total,
                            bytes: Some(batch_bytes),
                            ..Default::default()
                        },
                    );
                }
                batch_index = batch_index.saturating_add(1);
            }
        }

        if let Some(cache) = prep_memo.as_ref() {
            let stats = cache.stats();
            tracing::debug!(
                algorithm = SEMANTIC_PREP_MEMO_ALGORITHM,
                algorithm_version = SEMANTIC_PREP_MEMO_VERSION,
                hits = stats.hits,
                misses = stats.misses,
                inserts = stats.inserts,
                quarantined = stats.quarantined,
                live_entries = stats.live_entries,
                entry_capacity = prep_memo_capacity,
                "semantic prep memo cache summary"
            );
        }

        self.check_external_cancelled()?;
        pb.finish_with_message("Embedding complete");
        Ok(embeddings)
    }

    pub fn build_and_save_index<I>(
        &self,
        embedded_messages: I,
        data_dir: &Path,
    ) -> Result<FsVectorIndex>
    where
        I: IntoIterator<Item = EmbeddedMessage>,
    {
        let index_path = vector_index_path(data_dir, self.embedder_id());
        self.build_and_save_index_at_path(embedded_messages, &index_path)
    }

    /// Build the direct vector index and report each record only after its
    /// validated write succeeds.
    pub(crate) fn build_and_save_index_with_progress<I, F>(
        &self,
        embedded_messages: I,
        data_dir: &Path,
        on_progress: F,
    ) -> Result<FsVectorIndex>
    where
        I: IntoIterator<Item = EmbeddedMessage>,
        F: FnMut(usize),
    {
        let index_path = vector_index_path(data_dir, self.embedder_id());
        self.build_and_save_index_at_path_with_progress(embedded_messages, &index_path, on_progress)
    }

    pub fn build_and_save_index_shards<I>(
        &self,
        embedded_messages: I,
        data_dir: &Path,
        plan: SemanticShardBuildPlan,
    ) -> Result<SemanticShardBuildOutcome>
    where
        I: IntoIterator<Item = EmbeddedMessage>,
    {
        if plan.db_fingerprint.trim().is_empty() {
            bail!("semantic shard build requires a non-empty DB fingerprint");
        }
        if plan.max_records_per_shard == 0 {
            bail!("semantic shard build requires max_records_per_shard > 0");
        }

        // Corrupt/newer metadata is not an empty archive. Refuse before
        // consuming input, rather than erasing other tiers via load_or_default.
        SemanticShardManifest::load(data_dir).map_err(|err| {
            anyhow::anyhow!("loading semantic shard manifest before build: {err}")
        })?;
        let generation_dir = create_semantic_shard_generation_dir(
            data_dir,
            plan.tier,
            self.embedder_id(),
            &plan.db_fingerprint,
        )?;
        let mut shard_records = Vec::new();
        let mut index_paths = Vec::new();
        let mut ann_index_paths = Vec::new();
        // A limit is not a request for an archive-sized up-front allocation.
        let mut current_records = Vec::new();
        let mut shard_index = 0u32;
        let mut total_docs = 0u64;

        for embedded in embedded_messages {
            current_records.push(embedded);
            if current_records.len() >= plan.max_records_per_shard {
                let records = std::mem::take(&mut current_records);
                let (record, path, ann_path) = self.write_semantic_shard(
                    records,
                    data_dir,
                    &generation_dir,
                    &plan,
                    shard_index,
                )?;
                total_docs = total_docs.saturating_add(record.doc_count);
                shard_records.push(record);
                index_paths.push(path);
                if let Some(path) = ann_path {
                    ann_index_paths.push(path);
                }
                shard_index = shard_index
                    .checked_add(1)
                    .context("semantic shard index overflow")?;
            }
        }

        if !current_records.is_empty() {
            let records = std::mem::take(&mut current_records);
            let (record, path, ann_path) =
                self.write_semantic_shard(records, data_dir, &generation_dir, &plan, shard_index)?;
            total_docs = total_docs.saturating_add(record.doc_count);
            shard_records.push(record);
            index_paths.push(path);
            if let Some(path) = ann_path {
                ann_index_paths.push(path);
            }
        }

        let shard_count = u32::try_from(shard_records.len())
            .context("semantic shard generation exceeded u32 shard count")?;
        for record in &mut shard_records {
            record.shard_count = shard_count;
        }

        // Finish shard directory entries before their first public reference.
        sync_parent_directory(&generation_dir.join("shard-00000.fsvi"))?;
        let mut shard_manifest = SemanticShardManifest::load(data_dir)
            .map_err(|err| anyhow::anyhow!("loading semantic shard manifest for publish: {err}"))?
            .unwrap_or_default();
        shard_manifest.replace_shards_for_generation(
            plan.tier,
            self.embedder_id(),
            &plan.db_fingerprint,
            shard_records,
        );
        shard_manifest
            .save(data_dir)
            .map_err(|err| anyhow::anyhow!("saving semantic shard manifest: {err}"))?;
        let summary = shard_manifest.summary(plan.tier, self.embedder_id(), &plan.db_fingerprint);

        tracing::info!(
            tier = plan.tier.as_str(),
            embedder = self.embedder_id(),
            shard_count,
            doc_count = total_docs,
            total_conversations = plan.total_conversations,
            "published semantic shard generation sidecar"
        );

        Ok(SemanticShardBuildOutcome {
            tier: plan.tier,
            embedder_id: self.embedder_id().to_string(),
            shard_count,
            doc_count: total_docs,
            total_conversations: plan.total_conversations,
            index_paths,
            ann_index_paths,
            shard_manifest_path: SemanticShardManifest::path(data_dir),
            complete: summary.complete,
        })
    }

    fn write_semantic_shard(
        &self,
        embedded_messages: Vec<EmbeddedMessage>,
        data_dir: &Path,
        generation_dir: &Path,
        plan: &SemanticShardBuildPlan,
        shard_index: u32,
    ) -> Result<(SemanticShardRecord, PathBuf, Option<PathBuf>)> {
        let started_at_ms = now_ms();
        let shard_path = semantic_shard_index_path(generation_dir, shard_index);
        let shard_index_file = self.build_and_save_index_at_path(embedded_messages, &shard_path)?;
        let size_bytes = fs::metadata(&shard_path)
            .with_context(|| format!("stat semantic shard {}", shard_path.display()))?
            .len();
        let (ann_index_path, ann_size_bytes, ann_ready, ann_absolute_path) = if plan.build_ann {
            let ann_path = semantic_shard_ann_index_path(generation_dir, shard_index);
            let config = FsHnswConfig {
                m: FS_HNSW_DEFAULT_M,
                ef_construction: FS_HNSW_DEFAULT_EF_CONSTRUCTION,
                ..FsHnswConfig::default()
            };
            let hnsw = FsHnswIndex::build_from_vector_index(&shard_index_file, config)
                .map_err(|err| anyhow::anyhow!("build shard HNSW index failed: {err}"))?;
            hnsw.save(&ann_path)
                .map_err(|err| anyhow::anyhow!("save shard HNSW index failed: {err}"))?;
            let ann_size_bytes = fs::metadata(&ann_path)
                .with_context(|| format!("stat semantic shard ANN {}", ann_path.display()))?
                .len();
            let relative_ann_path = ann_path
                .strip_prefix(data_dir)
                .context("semantic ANN shard escaped its data directory")?
                .to_string_lossy()
                .to_string();
            (
                Some(relative_ann_path),
                ann_size_bytes,
                true,
                Some(ann_path),
            )
        } else {
            (None, 0, false, None)
        };
        let relative_index_path = shard_path
            .strip_prefix(data_dir)
            .context("semantic vector shard escaped its data directory")?
            .to_string_lossy()
            .to_string();
        let record = SemanticShardRecord {
            tier: plan.tier,
            embedder_id: self.embedder_id().to_string(),
            model_revision: plan.model_revision.clone(),
            schema_version: SEMANTIC_SCHEMA_VERSION,
            chunking_version: CHUNKING_STRATEGY_VERSION,
            dimension: self.embedder_dimension(),
            shard_index,
            shard_count: 0,
            doc_count: u64::try_from(shard_index_file.record_count()).unwrap_or(u64::MAX),
            total_conversations: plan.total_conversations,
            db_fingerprint: plan.db_fingerprint.clone(),
            index_path: relative_index_path,
            quantization: "f16".to_string(),
            mmap_ready: true,
            ann_index_path,
            ann_size_bytes,
            ann_ready,
            size_bytes,
            started_at_ms,
            completed_at_ms: now_ms(),
            ready: true,
        };
        Ok((record, shard_path, ann_absolute_path))
    }

    fn build_and_save_index_at_path<I>(
        &self,
        embedded_messages: I,
        index_path: &Path,
    ) -> Result<FsVectorIndex>
    where
        I: IntoIterator<Item = EmbeddedMessage>,
    {
        self.build_and_save_index_at_path_with_progress(embedded_messages, index_path, |_| {})
    }

    fn build_and_save_index_at_path_with_progress<I, F>(
        &self,
        embedded_messages: I,
        index_path: &Path,
        mut on_progress: F,
    ) -> Result<FsVectorIndex>
    where
        I: IntoIterator<Item = EmbeddedMessage>,
        F: FnMut(usize),
    {
        if let Some(parent) = index_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Store as f16 by default (smaller, faster I/O). Validate before the
        // writer so NaN/Inf never reaches a persisted or staged artifact.
        let mut writer: FsVectorIndexWriter = FsVectorIndex::create_with_revision(
            index_path,
            self.embedder_id(),
            self.vector_space_revision()?,
            self.embedder_dimension(),
            FsQuantization::F16,
        )
        .map_err(|err| anyhow::anyhow!("create fsvi index failed: {err}"))?;

        // The FSVI writer buffers records until finish() publishes its own
        // temporary file. A rejected row therefore leaves no partial index
        // at index_path: that path can still own the previous valid generation
        // and its acknowledged WAL. Drop only the uncommitted writer on error;
        // never unlink the destination as purported partial-output cleanup.
        let mut records_written = 0_usize;
        for embedded in embedded_messages {
            validate_embedding_vector(
                &embedded.embedding,
                self.embedder_dimension(),
                embedded.message_id,
            )?;
            let doc_id = semantic_doc_id_for_embedded(&embedded);
            writer
                .write_record(&doc_id, &embedded.embedding)
                .map_err(|err| {
                    // Preserve both the existing top-level diagnostic and the
                    // backend's typed cause for callers that inspect the chain.
                    let message = format!("write fsvi record failed: {err}");
                    anyhow::Error::new(err).context(message)
                })?;
            records_written = records_written.saturating_add(1);
            on_progress(records_written);
        }

        // Same for publication: callers distinguish a WAL-sidecar refusal
        // (InvalidConfig { field: "wal_sidecar" }) from an I/O failure.
        writer.finish().map_err(|err| {
            let message = format!("finish fsvi index failed: {err}");
            anyhow::Error::new(err).context(message)
        })?;

        FsVectorIndex::open(index_path)
            .map_err(|err| anyhow::anyhow!("open fsvi index failed: {err}"))
    }

    /// Append new embeddings to an existing FSVI index via the WAL.
    ///
    /// Used for incremental semantic indexing in watch mode. Opens the
    /// existing index, appends a batch of new embeddings, and compacts if
    /// the WAL has grown large enough.
    ///
    /// Returns the number of entries appended.
    pub fn append_to_index(
        &self,
        embedded_messages: impl IntoIterator<Item = EmbeddedMessage>,
        data_dir: &Path,
    ) -> Result<usize> {
        let index_path = vector_index_path(data_dir, self.embedder_id());
        self.append_to_index_path(embedded_messages, &index_path)
    }

    fn append_to_index_path(
        &self,
        embedded_messages: impl IntoIterator<Item = EmbeddedMessage>,
        index_path: &Path,
    ) -> Result<usize> {
        let mut index = FsVectorIndex::open(index_path)
            .map_err(|err| anyhow::anyhow!("open fsvi index for append: {err}"))?;

        let expected_revision = self.vector_space_revision()?;
        if index.embedder_id() != self.embedder_id()
            || index.dimension() != self.embedder_dimension()
            || index.embedder_revision() != expected_revision
        {
            bail!(
                "semantic index is incompatible with current vector space: expected embedder {} revision {} dimension {}, found embedder {} revision {} dimension {}; rebuild semantic vectors before appending",
                self.embedder_id(),
                expected_revision,
                self.embedder_dimension(),
                index.embedder_id(),
                index.embedder_revision(),
                index.dimension()
            );
        }

        let entries: Vec<(String, Vec<f32>)> = embedded_messages
            .into_iter()
            .map(|em| {
                validate_embedding_vector(&em.embedding, self.embedder_dimension(), em.message_id)?;
                let doc_id = semantic_doc_id_for_embedded(&em);
                Ok((doc_id, em.embedding))
            })
            .collect::<Result<_>>()?;

        let count = entries.len();
        if count == 0 {
            return Ok(0);
        }

        index
            .append_batch(&entries)
            .map_err(|err| anyhow::anyhow!("append_batch: {err}"))?;

        if index.needs_compaction() {
            index
                .compact()
                .map_err(|err| anyhow::anyhow!("compaction: {err}"))?;
        }

        Ok(count)
    }

    /// Rebuild a canonical semantic artifact by copying exact still-current
    /// vectors and writing only newly embedded or changed documents.
    ///
    /// The live FSVI is not replaced until the candidate contains exactly the
    /// current canonical document identities and every vector has been read
    /// back successfully. The live FSVI and WAL are copied into a private
    /// same-filesystem staging directory before compaction, so reconciliation
    /// never mutates the published artifact before the atomic candidate swap.
    ///
    /// Test-only since f6ae407b: production reconciles through
    /// `delegate::reconcile::run`. The tests here still drive the shared
    /// `reconcile_index_at_paths` path through this wrapper.
    #[cfg(test)]
    pub fn reconcile_index_with_canonical_documents(
        &self,
        embedded_messages: Vec<EmbeddedMessage>,
        data_dir: &Path,
        tier: TierKind,
        db_fingerprint: &str,
        current_doc_ids: &HashSet<String>,
    ) -> Result<FsVectorIndex> {
        let index_path = vector_index_path(data_dir, self.embedder_id());
        self.reconcile_index_at_paths(
            embedded_messages,
            &index_path,
            &index_path,
            tier,
            db_fingerprint,
            current_doc_ids,
        )
    }

    #[cfg(test)]
    fn reconcile_index_at_paths(
        &self,
        embedded_messages: Vec<EmbeddedMessage>,
        index_path: &Path,
        final_index_path: &Path,
        tier: TierKind,
        db_fingerprint: &str,
        current_doc_ids: &HashSet<String>,
    ) -> Result<FsVectorIndex> {
        self.reconcile_in_private_directory(
            embedded_messages,
            final_index_path,
            current_doc_ids.clone(),
            || {
                let index_parent = index_path.parent().with_context(|| {
                    format!(
                        "semantic reconciliation index path has no parent: {}",
                        index_path.display()
                    )
                })?;
                fs::create_dir_all(index_parent)?;
                let temp_prefix = format!(
                    ".reconcile-{}-{}-{:08x}-",
                    tier.as_str(),
                    safe_path_component(self.embedder_id()),
                    crc32fast::hash(db_fingerprint.as_bytes())
                );
                let directory = tempfile::Builder::new()
                    .prefix(&temp_prefix)
                    .tempdir_in(index_parent)?;
                let candidate = directory.path().join("candidate.fsvi");
                fs::copy(index_path, &candidate).with_context(|| {
                    format!("snapshot live semantic index {}", index_path.display())
                })?;
                let source_wal = fsvi_wal_path_for(index_path);
                if source_wal.exists() {
                    fs::copy(&source_wal, fsvi_wal_path_for(&candidate)).with_context(|| {
                        format!("snapshot live semantic WAL {}", source_wal.display())
                    })?;
                }
                Ok(directory)
            },
        )
    }

    /// Consume an exclusively owned scratch directory, never a published
    /// pathname disguised as scratch. Ordinary reconciliation creates its
    /// snapshot lazily; backfill transfers the snapshot it already copied and
    /// compacted while selecting coverage. No second full-file copy is needed.
    ///
    /// Keeping preparation behind FnOnce preserves validation-before-I/O for
    /// invalid replacements. The directory remains owned until publication or
    /// error cleanup, and the old-WAL replay probe still runs on its exact image.
    fn reconcile_in_private_directory(
        &self,
        mut embedded_messages: Vec<EmbeddedMessage>,
        final_index_path: &Path,
        documents: impl SnapshotDocuments,
        prepare: impl FnOnce() -> Result<tempfile::TempDir>,
    ) -> Result<FsVectorIndex> {
        let mut replacement_doc_ids = HashSet::with_capacity(embedded_messages.len());
        for embedded in &embedded_messages {
            if embedded.embedding.len() != self.embedder_dimension() {
                bail!(
                    "embedding dimension mismatch: expected {}, got {}",
                    self.embedder_dimension(),
                    embedded.embedding.len()
                );
            }
            if embedded.embedding.iter().any(|value| !value.is_finite()) {
                bail!("semantic reconciliation replacement contains a non-finite embedding");
            }
            let doc_id = semantic_doc_id_for_embedded(embedded);
            let Some(canonical_id) = documents.replacement(&doc_id) else {
                bail!(
                    "semantic reconciliation replacement is not present in the canonical DB: {doc_id}"
                );
            };
            if !replacement_doc_ids.insert(canonical_id) {
                bail!("semantic reconciliation received duplicate replacement document: {doc_id}");
            }
        }

        // Every replacement is distinct and was found in the canonical set.
        let replace_all = replacement_doc_ids.len() == documents.len();
        drop(replacement_doc_ids);
        let staging_dir = prepare()?;
        let staging_path = staging_dir.path().join("candidate.fsvi");
        let live_wal_path = fsvi_wal_path_for(&staging_path);
        let live_wal_snapshot_path = staging_dir.path().join("live.wal.snapshot");
        if live_wal_path.exists() {
            fs::copy(&live_wal_path, &live_wal_snapshot_path).with_context(|| {
                format!(
                    "retain pre-reconciliation WAL {} at {}",
                    live_wal_path.display(),
                    live_wal_snapshot_path.display()
                )
            })?;
        }

        let embedded_docs = embedded_messages.len();
        let mut staged = if replace_all {
            // A complete, validated replacement needs no vectors from the old
            // input contract. Keep its snapshot/WAL private and build a fresh
            // generation; never relabel prefix vectors or truncate live data.
            fs::rename(&staging_path, staging_dir.path().join("prior.fsvi"))?;
            let staged_wal = fsvi_wal_path_for(&staging_path);
            if staged_wal.exists() {
                fs::rename(staged_wal, staging_dir.path().join("prior.wal"))?;
            }
            self.build_and_save_index_at_path(
                std::mem::take(&mut embedded_messages),
                &staging_path,
            )?
        } else {
            FsVectorIndex::open_writer(&staging_path).map_err(|err| {
                anyhow::anyhow!(
                    "open semantic reconciliation snapshot {}: {err}",
                    staging_path.display()
                )
            })?
        };
        if staged.embedder_id() != self.embedder_id()
            || staged.dimension() != self.embedder_dimension()
            || staged.embedder_revision() != self.vector_space_revision()?
        {
            bail!(
                "semantic reconciliation snapshot is incompatible with embedder {} revision {} dimension {}",
                self.embedder_id(),
                self.vector_space_revision()?,
                self.embedder_dimension()
            );
        }
        if staged.wal_record_count() > 0 {
            staged.compact().map_err(|err| {
                anyhow::anyhow!("compact semantic reconciliation snapshot: {err}")
            })?;
        }
        if staged.wal_record_count() > 0 {
            bail!("semantic reconciliation could not clear the snapshot FSVI WAL");
        }

        let initial_tombstones = staged.tombstone_count();
        let mut removed_stale_records = 0;
        // Soft deletes leave physical row numbers unchanged until compaction.
        // Keep only one page of stale identities while mutating the private map.
        for first in (0..staged.record_count()).step_by(1024) {
            let mut stale_ids = Vec::new();
            for row in first..first.saturating_add(1024).min(staged.record_count()) {
                if !replace_all && !staged.is_deleted(row) && !documents.retains(&staged, row)? {
                    stale_ids.push(staged.doc_id_at(row)?.to_owned());
                }
            }
            if !stale_ids.is_empty() {
                let ids: Vec<_> = stale_ids.iter().map(String::as_str).collect();
                removed_stale_records += staged.soft_delete_batch(&ids)?;
            }
        }

        if !embedded_messages.is_empty() {
            let replacement_entries = embedded_messages
                .into_iter()
                .map(|embedded| (semantic_doc_id_for_embedded(&embedded), embedded.embedding))
                .collect::<Vec<_>>();
            staged
                .append_batch(&replacement_entries)
                .map_err(|err| anyhow::anyhow!("append replacement semantic vectors: {err}"))?;
        }
        if staged.wal_record_count() > 0 {
            staged
                .compact()
                .map_err(|err| anyhow::anyhow!("compact replacement semantic vectors: {err}"))?;
        } else if staged.tombstone_count() > 0 {
            staged
                .vacuum()
                .map_err(|err| anyhow::anyhow!("vacuum stale semantic vectors: {err}"))?;
        }
        let canonical_count = documents.len();
        documents
            .verify(&staged)
            .context("validate reconciled semantic staging index against canonical documents")?;
        drop(staged);

        if live_wal_snapshot_path.exists() {
            // Publication atomically replaces only the main FSVI. Probe the
            // exact old live WAL against the completed candidate before that
            // swap; it must be rejected as stale rather than replayed.
            fs::copy(&live_wal_snapshot_path, fsvi_wal_path_for(&staging_path)).with_context(
                || {
                    format!(
                        "attach old live WAL to completed semantic candidate {}",
                        staging_path.display()
                    )
                },
            )?;
            let generation_probe = FsVectorIndex::open(&staging_path).map_err(|err| {
                anyhow::anyhow!("validate reconciled semantic WAL generation: {err}")
            })?;
            if generation_probe.wal_record_count() > 0 {
                bail!("reconciled semantic candidate would accept the pre-publication live WAL");
            }
            drop(generation_probe);
        }

        publish_reconciled_semantic_index(&staging_path, final_index_path)?;
        let published = FsVectorIndex::open(final_index_path)
            .map_err(|err| anyhow::anyhow!("open reconciled semantic index: {err}"))?;
        if published.wal_record_count() > 0 {
            bail!("published reconciled semantic index accepted a stale live WAL");
        }
        tracing::info!(
            retained_docs = canonical_count.saturating_sub(embedded_docs),
            initial_tombstones,
            removed_stale_records,
            embedded_docs,
            published_docs = published.record_count(),
            "published reconciled semantic index"
        );
        Ok(published)
    }

    fn write_backfill_staging_index(
        &self,
        embedded_messages: Vec<EmbeddedMessage>,
        staging_path: &Path,
        resume_existing: bool,
    ) -> Result<FsVectorIndex> {
        if resume_existing && staging_path.exists() {
            self.append_to_index_path(embedded_messages, staging_path)?;
            FsVectorIndex::open(staging_path)
                .map_err(|err| anyhow::anyhow!("open staged semantic index failed: {err}"))
        } else {
            self.build_and_save_index_at_path(embedded_messages, staging_path)
        }
    }

    #[cfg(test)]
    pub fn run_backfill_batch(
        &self,
        messages: &[EmbeddingInput],
        data_dir: &Path,
        manifest: &mut SemanticManifest,
        plan: SemanticBackfillBatchPlan,
    ) -> Result<SemanticBackfillBatchOutcome> {
        self.run_backfill_batch_with_sink(
            messages,
            data_dir,
            manifest,
            plan,
            None,
            &SemanticProgressSink::disabled(),
        )
    }

    /// Run a backfill batch while emitting semantic progress
    /// events to the given JSONL sink and persists `last_message_id`
    /// into the resumable checkpoint when supplied. The sink is silent
    /// unless `CASS_SEMANTIC_PROGRESS_JSONL` is set, so this path is
    /// safe to take in production.
    pub fn run_backfill_batch_with_sink(
        &self,
        messages: &[EmbeddingInput],
        data_dir: &Path,
        manifest: &mut SemanticManifest,
        plan: SemanticBackfillBatchPlan,
        last_message_id: Option<i64>,
        sink: &SemanticProgressSink,
    ) -> Result<SemanticBackfillBatchOutcome> {
        self.run_backfill_batch_with_coverage(
            messages,
            data_dir,
            manifest,
            plan,
            last_message_id,
            sink,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_backfill_batch_with_coverage(
        &self,
        messages: &[EmbeddingInput],
        data_dir: &Path,
        manifest: &mut SemanticManifest,
        plan: SemanticBackfillBatchPlan,
        last_message_id: Option<i64>,
        sink: &SemanticProgressSink,
        coverage: Option<(&FrankenStorage, SemanticBuildSnapshot)>,
    ) -> Result<SemanticBackfillBatchOutcome> {
        if plan.db_fingerprint.trim().is_empty() {
            bail!("semantic backfill requires a non-empty DB fingerprint");
        }
        if plan.total_conversations == 0 && plan.conversations_in_batch > 0 {
            bail!("semantic backfill batch cannot process conversations when total is zero");
        }

        let staging_path = semantic_staging_index_path(
            data_dir,
            plan.tier,
            self.embedder_id(),
            &plan.db_fingerprint,
        );
        let prior_checkpoint = manifest
            .checkpoint
            .as_ref()
            .filter(|checkpoint| {
                checkpoint.tier == plan.tier
                    && checkpoint.embedder_id == self.embedder_id()
                    && checkpoint.is_valid(&plan.db_fingerprint)
            })
            .cloned();
        let embeddings = self.embed_messages_with_sink(messages, sink)?;
        let embedded_docs = u64::try_from(embeddings.len()).unwrap_or(u64::MAX);
        if sink.is_active() {
            sink.emit(
                SemanticProgressEvent::StagingWriteStart,
                SemanticProgressFields {
                    batch_rows: Some(embedded_docs),
                    note: Some(staging_path.display().to_string()),
                    ..Default::default()
                },
            );
        }
        self.check_external_cancelled()?;
        let staged_index = self.write_backfill_staging_index(
            embeddings,
            &staging_path,
            prior_checkpoint.is_some(),
        )?;
        if sink.is_active() {
            sink.emit(
                SemanticProgressEvent::StagingWriteDone,
                SemanticProgressFields {
                    batch_rows: Some(embedded_docs),
                    note: Some(staging_path.display().to_string()),
                    ..Default::default()
                },
            );
        }
        self.finish_backfill_batch(
            staged_index,
            data_dir,
            manifest,
            plan,
            BackfillBatchProgress {
                prior_checkpoint,
                embedded_docs,
                last_message_id,
                coverage,
            },
            sink,
        )
    }

    fn finish_backfill_batch(
        &self,
        mut staged_index: FsVectorIndex,
        data_dir: &Path,
        manifest: &mut SemanticManifest,
        plan: SemanticBackfillBatchPlan,
        progress: BackfillBatchProgress<'_>,
        sink: &SemanticProgressSink,
    ) -> Result<SemanticBackfillBatchOutcome> {
        // Cancellation is admitted before the staging write, never halfway
        // through its durable checkpoint/publication. Once writing begins,
        // complete that boundary so a signal cannot strand a newer WAL behind
        // an older cursor. The CLI observes the signal immediately afterward.
        let BackfillBatchProgress {
            prior_checkpoint,
            embedded_docs,
            last_message_id,
            coverage,
        } = progress;
        // Merge against the complete current ledger, then publish with a
        // lease. A late builder must never erase another embedder's update.
        let mut expected_manifest = SemanticManifest::load(data_dir)?;
        if let Some(current) = &expected_manifest {
            *manifest = current.clone();
        }
        let manifest_path = SemanticManifest::path(data_dir);
        let staging_path = semantic_staging_index_path(
            data_dir,
            plan.tier,
            self.embedder_id(),
            &plan.db_fingerprint,
        );
        let final_path = vector_index_path(data_dir, self.embedder_id());
        let prior_conversations = prior_checkpoint
            .as_ref()
            .map_or(0, |checkpoint| checkpoint.conversations_processed);
        let prior_docs = prior_checkpoint
            .as_ref()
            .map_or(0, |checkpoint| checkpoint.docs_embedded);
        let counted_conversations_processed =
            prior_conversations.saturating_add(plan.conversations_in_batch);
        let conversations_processed = if plan.cursor_exhausted {
            plan.total_conversations
        } else {
            counted_conversations_processed.min(plan.total_conversations)
        };
        let complete = plan.cursor_exhausted;

        manifest.refresh_backlog(plan.total_conversations, &plan.db_fingerprint);

        if complete {
            anyhow::ensure!(
                coverage.is_some() || !manifest.coverage.contains_key(self.embedder_id()),
                "semantic publication cannot replace a certified owner without canonical coverage"
            );
            let retained_generation = self.retain_published_generation_during_replacement(
                manifest,
                plan.tier,
                &plan.db_fingerprint,
                &plan.model_revision,
            );
            let db_fingerprint = coverage.as_ref().map_or_else(
                || plan.db_fingerprint.clone(),
                |(_, snapshot)| snapshot.db_fingerprint.clone(),
            );
            if staged_index.wal_record_count() > 0 {
                staged_index.compact().map_err(|err| {
                    anyhow::anyhow!("compact staged semantic index failed: {err}")
                })?;
            }
            let expected_documents =
                validated_semantic_index_digest(&staged_index, coverage.is_some())?;
            if let Some((storage, snapshot)) = &coverage {
                snapshot.verify(storage)?;
            }
            drop(staged_index);
            if sink.is_active() {
                sink.emit(
                    SemanticProgressEvent::PublishStart,
                    SemanticProgressFields {
                        rows_processed: Some(conversations_processed),
                        rows_total: Some(plan.total_conversations),
                        last_conversation_id: Some(plan.last_offset),
                        last_message_id,
                        note: Some(final_path.display().to_string()),
                        ..Default::default()
                    },
                );
            }
            // Contract-replacement batches keep the old complete generation
            // published while staging. Retire it only at the actual publication
            // boundary, immediately before the fixed destination is replaced.
            if retained_generation && !manifest.coverage.contains_key(self.embedder_id()) {
                self.revoke_backfill_serving(data_dir, manifest)?;
                // Compare against our own successful revocation, not the
                // ledger from before it or a newly loaded unrelated writer.
                expected_manifest = Some(manifest.clone());
            }
            // Keep the WAL parked even if publication fails: a failure may
            // follow the rename (for example directory fsync), so restoring it
            // could attach the old WAL to a new main file. Readiness stays
            // revoked until a later exact reconciliation succeeds.
            park_semantic_destination_wal(&final_path)?;
            publish_reconciled_semantic_index(&staging_path, &final_path)?;
            let published_index = FsVectorIndex::open(&final_path)
                .map_err(|err| anyhow::anyhow!("open published semantic index failed: {err}"))?;
            ensure!(
                validated_semantic_index_digest(&published_index, coverage.is_some())?
                    == expected_documents,
                "published semantic document sequence differs from the staged index"
            );
            let size_bytes = fs::metadata(&final_path)
                .with_context(|| format!("stat published semantic index {}", final_path.display()))?
                .len();
            let relative_index_path = final_path
                .strip_prefix(data_dir)
                .unwrap_or(final_path.as_path())
                .to_string_lossy()
                .to_string();
            let artifact = ArtifactRecord {
                tier: plan.tier,
                embedder_id: self.embedder_id().to_string(),
                model_revision: plan.model_revision,
                schema_version: SEMANTIC_SCHEMA_VERSION,
                chunking_version: CHUNKING_STRATEGY_VERSION,
                dimension: self.embedder_dimension(),
                doc_count: u64::try_from(published_index.record_count()).unwrap_or(u64::MAX),
                conversation_count: conversations_processed,
                db_fingerprint: plan.db_fingerprint,
                index_path: relative_index_path,
                size_bytes,
                started_at_ms: prior_checkpoint
                    .as_ref()
                    .map_or_else(now_ms, |checkpoint| checkpoint.saved_at_ms),
                completed_at_ms: now_ms(),
                ready: true,
            };
            if let Some((storage, snapshot)) = &coverage {
                let (artifact, certificate) =
                    snapshot.seal(data_dir, &final_path, artifact, &expected_documents)?;
                snapshot.verify(storage)?;
                manifest.publish_covered_artifact(artifact, certificate)?;
            } else {
                manifest.publish_artifact(artifact);
            }
            manifest.refresh_backlog(plan.total_conversations, &db_fingerprint);
            manifest.save_if_unchanged(data_dir, expected_manifest.as_ref())?;
            if sink.is_active() {
                sink.emit(
                    SemanticProgressEvent::PublishDone,
                    SemanticProgressFields {
                        rows_processed: Some(conversations_processed),
                        rows_total: Some(plan.total_conversations),
                        last_conversation_id: Some(plan.last_offset),
                        last_message_id,
                        note: Some(final_path.display().to_string()),
                        ..Default::default()
                    },
                );
            }
        } else {
            let docs_embedded_on_disk =
                u64::try_from(staged_index.record_count()).unwrap_or(u64::MAX);
            let checkpoint_docs = prior_docs
                .saturating_add(embedded_docs)
                .max(docs_embedded_on_disk);
            if sink.is_active() {
                sink.emit(
                    SemanticProgressEvent::CheckpointSaveStart,
                    SemanticProgressFields {
                        rows_processed: Some(conversations_processed),
                        rows_total: Some(plan.total_conversations),
                        last_conversation_id: Some(plan.last_offset),
                        last_message_id,
                        ..Default::default()
                    },
                );
            }
            // Preserve any existing `last_message_id` cursor when the
            // caller did not supply a fresher one — see sub-fix 2 for
            // why durable message-PK resume matters.
            let prior_last_message_id = prior_checkpoint
                .as_ref()
                .and_then(|checkpoint| checkpoint.last_message_id);
            manifest.save_checkpoint(BuildCheckpoint {
                tier: plan.tier,
                embedder_id: self.embedder_id().to_string(),
                last_offset: plan.last_offset,
                docs_embedded: checkpoint_docs,
                conversations_processed,
                total_conversations: plan.total_conversations,
                db_fingerprint: plan.db_fingerprint,
                schema_version: SEMANTIC_SCHEMA_VERSION,
                chunking_version: CHUNKING_STRATEGY_VERSION,
                saved_at_ms: now_ms(),
                last_message_id: last_message_id.or(prior_last_message_id),
                cursor_exhausted: plan.cursor_exhausted,
            });
            manifest.save_if_unchanged(data_dir, expected_manifest.as_ref())?;
            if sink.is_active() {
                sink.emit(
                    SemanticProgressEvent::CheckpointSaveDone,
                    SemanticProgressFields {
                        rows_processed: Some(conversations_processed),
                        rows_total: Some(plan.total_conversations),
                        last_conversation_id: Some(plan.last_offset),
                        last_message_id: last_message_id.or(prior_last_message_id),
                        ..Default::default()
                    },
                );
            }
        }

        Ok(SemanticBackfillBatchOutcome {
            tier: plan.tier,
            embedder_id: self.embedder_id().to_string(),
            embedded_docs,
            conversations_processed,
            total_conversations: plan.total_conversations,
            last_offset: plan.last_offset,
            checkpoint_saved: !complete,
            published: complete,
            unchanged: false,
            index_path: if complete { final_path } else { staging_path },
            manifest_path,
        })
    }

    #[cfg(test)]
    pub fn run_backfill_from_storage(
        &self,
        storage: &FrankenStorage,
        data_dir: &Path,
        manifest: &mut SemanticManifest,
        plan: SemanticBackfillStoragePlan,
    ) -> Result<SemanticBackfillBatchOutcome> {
        self.run_backfill_from_storage_with_sink(
            storage,
            data_dir,
            manifest,
            plan,
            &SemanticProgressSink::disabled(),
        )
    }

    /// Run storage backfill while emitting semantic
    /// progress events to a JSONL sink and persists `last_message_id`
    /// in the resumable checkpoint. The sink is silent unless
    /// `CASS_SEMANTIC_PROGRESS_JSONL` is set.
    pub fn run_backfill_from_storage_with_sink(
        &self,
        storage: &FrankenStorage,
        data_dir: &Path,
        manifest: &mut SemanticManifest,
        plan: SemanticBackfillStoragePlan,
        sink: &SemanticProgressSink,
    ) -> Result<SemanticBackfillBatchOutcome> {
        self.run_backfill_from_storage_with_caps_and_sink(
            storage,
            data_dir,
            manifest,
            plan,
            SemanticCheckpointCaps::unlimited(),
            sink,
        )
    }

    /// Variant of [`run_backfill_from_storage_with_sink`] for CLI backfill
    /// runs. It applies operator checkpoint caps from
    /// `CASS_SEMANTIC_MAX_MESSAGES_PER_CHECKPOINT` and
    /// `CASS_SEMANTIC_MAX_BYTES_PER_CHECKPOINT` while keeping each selected
    /// conversation whole, so message-cursor resume cannot strand the tail of
    /// a partially selected conversation.
    pub fn run_capped_backfill_from_storage_with_sink(
        &self,
        storage: &FrankenStorage,
        data_dir: &Path,
        manifest: &mut SemanticManifest,
        plan: SemanticBackfillStoragePlan,
        sink: &SemanticProgressSink,
    ) -> Result<SemanticBackfillBatchOutcome> {
        self.run_backfill_from_storage_with_caps_and_sink(
            storage,
            data_dir,
            manifest,
            plan,
            SemanticCheckpointCaps::from_env(),
            sink,
        )
    }

    fn reusable_backfill_candidate(
        &self,
        data_dir: &Path,
        manifest: &SemanticManifest,
        plan: &SemanticBackfillStoragePlan,
    ) -> Option<PathBuf> {
        if let Some(checkpoint) = manifest.checkpoint.as_ref().filter(|checkpoint| {
            checkpoint.tier == plan.tier
                && checkpoint.embedder_id == self.embedder_id()
                && checkpoint.schema_version == SEMANTIC_SCHEMA_VERSION
                && checkpoint.chunking_version == CHUNKING_STRATEGY_VERSION
                && semantic_backfill_vectors_are_comparable(
                    &checkpoint.db_fingerprint,
                    &plan.db_fingerprint,
                )
        }) && let Some(path) = semantic_checkpoint_staged_index(data_dir, checkpoint)
        {
            return Some(path);
        }
        let artifact = match plan.tier {
            TierKind::Fast => manifest.fast_tier.as_ref(),
            TierKind::Quality => manifest.quality_tier.as_ref(),
        }?;
        let path = vector_index_path(data_dir, self.embedder_id());
        let recorded_path = data_dir.join(&artifact.index_path);
        let certified = manifest
            .coverage
            .get(self.embedder_id())
            .is_some_and(|certificate| certificate.matches_artifact(artifact));
        let candidate_path = if certified { &recorded_path } else { &path };
        (artifact.tier == plan.tier
            && artifact.embedder_id == self.embedder_id()
            && artifact.model_revision == plan.model_revision
            && artifact.schema_version == SEMANTIC_SCHEMA_VERSION
            && artifact.chunking_version == CHUNKING_STRATEGY_VERSION
            && artifact.dimension == self.embedder_dimension()
            && semantic_backfill_vectors_are_comparable(
                &artifact.db_fingerprint,
                &plan.db_fingerprint,
            )
            && (recorded_path == path || certified)
            && candidate_path.is_file())
        .then_some(candidate_path.clone())
    }

    fn revoke_backfill_serving(
        &self,
        data_dir: &Path,
        manifest: &mut SemanticManifest,
    ) -> Result<()> {
        // Complete shard metadata can override an unready monolithic record.
        // Revoke both authorities before scanning or changing any candidate.
        invalidate_identity_stale_semantic_shards(data_dir, self.embedder_id())?;
        let expected = SemanticManifest::load(data_dir)?;
        if let Some(current) = &expected {
            *manifest = current.clone();
        }
        // The certified owner is immutable and each returned candidate is
        // checked against the query's canonical transaction. Builder changes
        // therefore do not revoke that last complete generation.
        if [&manifest.fast_tier, &manifest.quality_tier]
            .into_iter()
            .flatten()
            .any(|artifact| {
                artifact.embedder_id == self.embedder_id()
                    && manifest
                        .coverage
                        .get(self.embedder_id())
                        .is_some_and(|certificate| certificate.matches_artifact(artifact))
            })
        {
            return Ok(());
        }
        for artifact in [&mut manifest.fast_tier, &mut manifest.quality_tier]
            .into_iter()
            .flatten()
        {
            if artifact.embedder_id == self.embedder_id() {
                artifact.ready = false;
            }
        }
        if let Some(hnsw) = manifest.hnsw.as_mut()
            && hnsw.embedder_id == self.embedder_id()
        {
            hnsw.ready = false;
        }
        manifest.save_if_unchanged(data_dir, expected.as_ref())?;
        Ok(())
    }

    /// A same-corpus contract replacement is private build work, not evidence
    /// that the last complete generation became invalid. Keep its ledger and
    /// ANN association intact until the replacement reaches the publication
    /// boundary. Query admission remains independently strict: this does not
    /// make an old vector-space revision writable or current for this binary.
    fn retain_published_generation_during_replacement(
        &self,
        manifest: &SemanticManifest,
        tier: TierKind,
        db_fingerprint: &str,
        model_revision: &str,
    ) -> bool {
        let artifact = match tier {
            TierKind::Fast => manifest.fast_tier.as_ref(),
            TierKind::Quality => manifest.quality_tier.as_ref(),
        };
        artifact.is_some_and(|artifact| {
            artifact.ready
                && artifact.embedder_id == self.embedder_id()
                && artifact.db_fingerprint == db_fingerprint
                && artifact.dimension == self.embedder_dimension()
                && (artifact.model_revision != model_revision
                    || artifact.schema_version != SEMANTIC_SCHEMA_VERSION
                    || artifact.chunking_version != CHUNKING_STRATEGY_VERSION)
        })
    }

    fn prepare_backfill_serving(
        &self,
        data_dir: &Path,
        manifest: &mut SemanticManifest,
        plan: &SemanticBackfillStoragePlan,
    ) -> Result<()> {
        if self.retain_published_generation_during_replacement(
            manifest,
            plan.tier,
            &plan.db_fingerprint,
            &plan.model_revision,
        ) {
            tracing::info!(
                tier = plan.tier.as_str(),
                embedder = self.embedder_id(),
                "retaining complete semantic generation while replacement contract builds"
            );
            return Ok(());
        }
        self.revoke_backfill_serving(data_dir, manifest)
    }

    /// Reuse exact canonical identities, never a count or a conversation tail
    /// as evidence that an older vector still describes the current row.
    /// Only one replayed conversation and the capped embedding delta retain
    /// message text. Covered prefixes consume no embedding batch budget.
    fn reconcile_backfill_from_storage(
        &self,
        storage: &FrankenStorage,
        data_dir: &Path,
        manifest: &mut SemanticManifest,
        plan: SemanticBackfillStoragePlan,
        candidate: (&Path, SemanticCheckpointCaps),
        sink: &SemanticProgressSink,
    ) -> Result<SemanticBackfillBatchOutcome> {
        self.check_external_cancelled()?;
        let (candidate_path, caps) = candidate;
        let mut certified_immutable_stamp = None;
        if let Some(certificate) = manifest.coverage.get(self.embedder_id())
            && candidate_path == data_dir.join(&certificate.artifact_path)
        {
            let mut file = crate::search::semantic_coverage::open_semantic_proof_file(
                data_dir,
                &certificate.artifact_path,
            )?;
            if crate::search::semantic_coverage::semantic_file_sha256(&mut file)?
                != certificate.artifact_sha256
            {
                return self
                    .build_backfill_from_storage(storage, data_dir, manifest, plan, caps, sink);
            }
            if !fsvi_wal_path_for(candidate_path).exists() {
                certified_immutable_stamp = backfill_file_stamp(candidate_path).flatten();
            }
        }
        // Immutable certified serving files (`vector_index/served/<sha256>.fsvi`)
        // have no live WAL and are never mutated in place. Inspect them read-only
        // during selection and defer the multi-GB copy into a private staging
        // directory until embedding succeeds (GH #595). Mutable checkpoints and
        // legacy live files still copy and compact up front.
        let (mut pre_copied_dir, mut snapshot) = if certified_immutable_stamp.is_some() {
            let readonly = FsVectorIndex::open_read_only(candidate_path).map_err(|err| {
                anyhow::anyhow!("open certified semantic backfill candidate: {err}")
            })?;
            if readonly.wal_record_count() == 0 {
                (None, readonly)
            } else {
                drop(readonly);
                certified_immutable_stamp = None;
                let snapshot_dir = tempfile::Builder::new()
                    .prefix(".backfill-reuse-")
                    .tempdir_in(data_dir.join(VECTOR_INDEX_DIR))?;
                let snapshot_path = snapshot_dir.path().join("candidate.fsvi");
                fs::copy(candidate_path, &snapshot_path)
                    .context("snapshot semantic backfill candidate")?;
                let candidate_wal = fsvi_wal_path_for(candidate_path);
                if candidate_wal.is_file() {
                    fs::copy(candidate_wal, fsvi_wal_path_for(&snapshot_path))
                        .context("snapshot semantic backfill candidate WAL")?;
                }
                let writer = FsVectorIndex::open_writer(&snapshot_path)
                    .map_err(|err| anyhow::anyhow!("open semantic backfill candidate: {err}"))?;
                (Some(snapshot_dir), writer)
            }
        } else {
            let snapshot_dir = tempfile::Builder::new()
                .prefix(".backfill-reuse-")
                .tempdir_in(data_dir.join(VECTOR_INDEX_DIR))?;
            let snapshot_path = snapshot_dir.path().join("candidate.fsvi");
            fs::copy(candidate_path, &snapshot_path)
                .context("snapshot semantic backfill candidate")?;
            let candidate_wal = fsvi_wal_path_for(candidate_path);
            if candidate_wal.is_file() {
                fs::copy(candidate_wal, fsvi_wal_path_for(&snapshot_path))
                    .context("snapshot semantic backfill candidate WAL")?;
            }
            let writer = FsVectorIndex::open_writer(&snapshot_path)
                .map_err(|err| anyhow::anyhow!("open semantic backfill candidate: {err}"))?;
            (Some(snapshot_dir), writer)
        };
        // Historical hash indexes used the generic "1.0" revision. Those
        // vectors cannot be appended to or served as the current space, but
        // an explicit canonical backfill is the supported way to replace
        // them. Restart coverage instead of repeatedly rejecting the only
        // command capable of producing a compatible artifact.
        if self.embedder_id() == "fnv1a-384"
            && snapshot.embedder_id() == self.embedder_id()
            && snapshot.dimension() == self.embedder_dimension()
            && snapshot.embedder_revision() == "1.0"
        {
            drop(snapshot);
            return self.build_backfill_from_storage(storage, data_dir, manifest, plan, caps, sink);
        }
        if snapshot.embedder_id() != self.embedder_id()
            || snapshot.dimension() != self.embedder_dimension()
            || snapshot.embedder_revision() != self.vector_space_revision()?
        {
            bail!("semantic backfill candidate has an incompatible vector space");
        }
        self.prepare_backfill_serving(data_dir, manifest, &plan)?;
        if snapshot.wal_record_count() > 0 {
            snapshot.compact().map_err(|err| {
                anyhow::anyhow!("compact semantic backfill candidate snapshot: {err}")
            })?;
        }
        let existing_ids =
            reuse_ids::CandidateIds::new(&snapshot, || self.check_external_cancelled())?;

        let total_conversations =
            total_semantic_conversations_with_cancel(storage, self.external_cancelled.as_ref())?;
        sink.emit(
            SemanticProgressEvent::SelectionStart,
            SemanticProgressFields {
                rows_total: Some(total_conversations),
                note: Some("reconcile exact canonical document identities".into()),
                ..Default::default()
            },
        );
        let mut coverage = SemanticBuildSnapshot::capture(storage, self.embedder_id())?;
        if sink.is_active() {
            sink.emit(
                SemanticProgressEvent::PacketReplayStart,
                SemanticProgressFields {
                    rows_total: Some(total_conversations),
                    ..Default::default()
                },
            );
        }
        let (selection, replay_proof) =
            self.replay_cache
                .select(self, storage, data_dir, &plan, &existing_ids, caps, sink)?;
        if let (Some(snapshot), Some(doc_digest)) = (&mut coverage, replay_proof.document_digest())
        {
            snapshot.bind_canonical_document_digest(doc_digest);
        }
        let replay_cache::ReconcileSelection {
            retained_rows,
            missing_count,
            selected_ids,
            inputs,
            selected_conversations,
            covered_conversations,
            last_covered_conversation,
            last_message_id,
            ..
        } = selection;
        let canonical_count = retained_rows.count + missing_count;
        let complete = missing_count == selected_ids.len();
        if sink.is_active() {
            sink.emit(
                SemanticProgressEvent::PacketReplayDone,
                SemanticProgressFields {
                    rows_processed: Some(saturating_u64_from_usize(canonical_count)),
                    rows_total: Some(saturating_u64_from_usize(canonical_count)),
                    last_conversation_id: Some(last_covered_conversation),
                    conversations_in_batch: Some(saturating_u64_from_usize(selected_conversations)),
                    ..Default::default()
                },
            );
        }
        let documents = retained_rows.documents(&existing_ids, selected_ids, || {
            self.check_external_cancelled()
        })?;
        drop(snapshot);
        if complete && let Some(snapshot) = &mut coverage {
            snapshot.prepare_parents_with_sink(storage, data_dir, sink)?;
        }
        sink.emit(
            SemanticProgressEvent::SelectionDone,
            SemanticProgressFields {
                conversations_in_batch: Some(saturating_u64_from_usize(selected_conversations)),
                rows_processed: Some(saturating_u64_from_usize(documents.len())),
                rows_total: Some(saturating_u64_from_usize(canonical_count)),
                ..Default::default()
            },
        );
        let embeddings = self.embed_messages_with_sink(&inputs, sink)?;
        drop(inputs);
        // Every descriptor-bound selection, cached or freshly replayed, remains
        // valid only while the canonical archive is unchanged, including across
        // a potentially long embedding batch.
        replay_proof.verify_with_cancel(storage, || self.check_external_cancelled())?;
        let embedded_docs = saturating_u64_from_usize(embeddings.len());
        let staging_path = semantic_staging_index_path(
            data_dir,
            plan.tier,
            self.embedder_id(),
            &plan.db_fingerprint,
        );
        self.check_external_cancelled()?;
        if sink.is_active() {
            sink.emit(
                SemanticProgressEvent::StagingWriteStart,
                SemanticProgressFields {
                    batch_rows: Some(embedded_docs),
                    rows_total: Some(saturating_u64_from_usize(canonical_count)),
                    note: Some(staging_path.display().to_string()),
                    ..Default::default()
                },
            );
        }
        let staged_index = self.reconcile_in_private_directory(
            embeddings,
            &staging_path,
            documents,
            // Move the already-copied snapshot directory when present; for an
            // immutable certified serving owner, copy lazily only after
            // embedding succeeded and verify its file stamp stayed unchanged.
            || {
                if let Some(dir) = pre_copied_dir.take() {
                    return Ok(dir);
                }
                ensure!(
                    certified_immutable_stamp.is_some()
                        && backfill_file_stamp(candidate_path).flatten()
                            == certified_immutable_stamp
                        && !fsvi_wal_path_for(candidate_path).exists(),
                    "certified semantic backfill candidate changed during embedding; retry backfill"
                );
                let snapshot_dir = tempfile::Builder::new()
                    .prefix(".backfill-reuse-")
                    .tempdir_in(data_dir.join(VECTOR_INDEX_DIR))?;
                let snapshot_path = snapshot_dir.path().join("candidate.fsvi");
                fs::copy(candidate_path, &snapshot_path)
                    .context("snapshot certified semantic backfill candidate")?;
                ensure!(
                    backfill_file_stamp(candidate_path).flatten() == certified_immutable_stamp,
                    "certified semantic backfill candidate changed while snapshotting; retry backfill"
                );
                Ok(snapshot_dir)
            },
        )?;
        if sink.is_active() {
            sink.emit(
                SemanticProgressEvent::StagingWriteDone,
                SemanticProgressFields {
                    batch_rows: Some(embedded_docs),
                    rows_processed: Some(saturating_u64_from_usize(staged_index.record_count())),
                    rows_total: Some(saturating_u64_from_usize(canonical_count)),
                    note: Some(staging_path.display().to_string()),
                    ..Default::default()
                },
            );
        }
        let outcome = self.finish_backfill_batch(
            staged_index,
            data_dir,
            manifest,
            SemanticBackfillBatchPlan {
                tier: plan.tier,
                db_fingerprint: plan.db_fingerprint,
                model_revision: plan.model_revision,
                total_conversations,
                conversations_in_batch: covered_conversations,
                last_offset: last_covered_conversation,
                cursor_exhausted: complete,
            },
            BackfillBatchProgress {
                prior_checkpoint: None,
                embedded_docs,
                last_message_id,
                coverage: if complete {
                    coverage.map(|snapshot| (storage, snapshot))
                } else {
                    None
                },
            },
            sink,
        )?;
        sink.emit(
            SemanticProgressEvent::Complete,
            SemanticProgressFields {
                rows_processed: Some(outcome.conversations_processed),
                rows_total: Some(outcome.total_conversations),
                last_conversation_id: Some(outcome.last_offset),
                last_message_id,
                note: Some(
                    if outcome.published {
                        "published"
                    } else {
                        "checkpointed"
                    }
                    .into(),
                ),
                ..Default::default()
            },
        );
        Ok(outcome)
    }

    /// Reuse the canonical fingerprint only when the completed artifact and
    /// descriptor-bound archive/WAL observations still match. This lets the
    /// CLI avoid a full canonical count scan before an unchanged backfill.
    pub(crate) fn completed_backfill_fingerprint(
        &self,
        storage: &FrankenStorage,
        data_dir: &Path,
        manifest: &SemanticManifest,
        tier: TierKind,
        model_revision: &str,
    ) -> Result<Option<String>> {
        let artifact = match tier {
            TierKind::Fast => manifest.fast_tier.as_ref(),
            TierKind::Quality => manifest.quality_tier.as_ref(),
        };
        let Some(artifact) = artifact else {
            return Ok(None);
        };
        // An identity-rebuild fingerprint is not a canonical fingerprint.
        // That finalization may still have work to do after publication.
        if !artifact.db_fingerprint.starts_with("content-v1:") {
            return Ok(None);
        }
        let plan = SemanticBackfillStoragePlan {
            tier,
            db_fingerprint: artifact.db_fingerprint.clone(),
            model_revision: model_revision.into(),
            max_conversations: 1,
        };
        Ok(self
            .completed_backfill_cache(storage, data_dir, manifest, &plan)?
            .map(|(_, cache)| cache.artifact.db_fingerprint))
    }

    fn completed_backfill_cache(
        &self,
        storage: &FrankenStorage,
        data_dir: &Path,
        manifest: &SemanticManifest,
        plan: &SemanticBackfillStoragePlan,
    ) -> Result<Option<(PathBuf, CompletedBackfillCache)>> {
        // An old skip hint cannot bootstrap a coverage certificate. Upgrade
        // once through canonical reconciliation while retaining its vectors.
        if storage.semantic_archive_state()?.is_some()
            && !manifest.coverage.contains_key(self.embedder_id())
        {
            return Ok(None);
        }
        let archive_before = BackfillFilePair::archive(storage);
        let candidate = self.reusable_backfill_candidate(data_dir, manifest, plan);
        let cache_path = data_dir.join(VECTOR_INDEX_DIR).join(format!(
            ".completed-backfill-{}-{}.json",
            plan.tier.as_str(),
            self.embedder_id()
        ));
        let artifact = match plan.tier {
            TierKind::Fast => manifest.fast_tier.as_ref(),
            TierKind::Quality => manifest.quality_tier.as_ref(),
        };
        if manifest.checkpoint.is_none()
            && let (Some(archive), Some(path), Some(artifact)) =
                (archive_before.as_ref(), candidate, artifact)
            && artifact.ready
            && artifact.db_fingerprint == plan.db_fingerprint
            && let Ok(file) = fs::File::open(&cache_path)
            && let Ok(cache) = serde_json::from_reader::<_, CompletedBackfillCache>(
                std::io::Read::take(file, 64 * 1024),
            )
            && cache.version == 2
            && completed_backfill_archive_matches(&cache, archive)
            && cache.artifact == *artifact
            && cache.coverage.as_ref() == manifest.coverage.get(self.embedder_id())
            && match &cache.coverage {
                Some(certificate) => completed_coverage_boundary_matches(storage, certificate)?,
                None => true,
            }
            && cache.coverage.as_ref().is_none_or(|certificate| {
                certificate.matches_artifact(artifact)
                    && cache.coverage_files.is_some()
                    && completed_coverage_file_stamps(data_dir, certificate) == cache.coverage_files
            })
            && cache.vector_space_revision == self.vector_space_revision()?
            && BackfillFilePair::capture(&path, &fsvi_wal_path_for(&path)).as_ref()
                == Some(&cache.vectors)
            && BackfillFilePair::archive(storage)
                .as_ref()
                .is_some_and(|current| completed_backfill_archive_matches(&cache, current))
        {
            return Ok(Some((path, cache)));
        }
        Ok(None)
    }

    fn run_backfill_from_storage_with_caps_and_sink(
        &self,
        storage: &FrankenStorage,
        data_dir: &Path,
        manifest: &mut SemanticManifest,
        plan: SemanticBackfillStoragePlan,
        caps: SemanticCheckpointCaps,
        sink: &SemanticProgressSink,
    ) -> Result<SemanticBackfillBatchOutcome> {
        self.check_external_cancelled()?;
        let archive_before = BackfillFilePair::archive(storage);
        let boundary_before = archive_stability::CanonicalArchiveBoundary::capture(storage, false)?;
        let watermark_boundary = storage
            .semantic_archive_state()?
            .map(|state| {
                storage
                    .max_message_id()
                    .map(|maximum| (state, maximum.unwrap_or(0)))
            })
            .transpose()?;
        let candidate = self.reusable_backfill_candidate(data_dir, manifest, &plan);
        let cache_path = data_dir.join(VECTOR_INDEX_DIR).join(format!(
            ".completed-backfill-{}-{}.json",
            plan.tier.as_str(),
            self.embedder_id()
        ));
        if let Some((path, mut cache)) =
            self.completed_backfill_cache(storage, data_dir, manifest, &plan)?
        {
            // A deletion clears the watermark but also moves the archive, so a
            // cache hit without one is a tier published before per-embedder
            // watermarks. Record it once and rebind the cache to the archive
            // as the write left it, so the next unchanged run still skips.
            if self.certify_embed_watermark(storage, watermark_boundary.as_ref()) {
                let _ = storage.raw().query("PRAGMA wal_checkpoint(TRUNCATE);");
                if let Some(archive) = BackfillFilePair::archive(storage)
                    && match &cache.coverage {
                        Some(certificate) => {
                            completed_coverage_boundary_matches(storage, certificate)?
                        }
                        None => true,
                    }
                    && BackfillFilePair::archive(storage).as_ref() == Some(&archive)
                {
                    let wal_empty = archive_stability::wal_has_valid_frames(
                        &crate::storage::sqlite::database_sidecar_path(&archive.path, "-wal"),
                    )
                    .map(|has_frames| !has_frames);
                    cache.archive = archive;
                    cache.archive_wal_empty = wal_empty;
                    persist_completed_backfill_cache(data_dir, &cache_path, &cache);
                }
            }
            let artifact = cache.artifact;
            sink.emit(
                SemanticProgressEvent::Complete,
                SemanticProgressFields {
                    rows_processed: Some(artifact.conversation_count),
                    rows_total: Some(artifact.conversation_count),
                    note: Some("unchanged: canonical archive and completed vectors match".into()),
                    ..Default::default()
                },
            );
            return Ok(SemanticBackfillBatchOutcome {
                tier: plan.tier,
                embedder_id: self.embedder_id().into(),
                embedded_docs: 0,
                conversations_processed: artifact.conversation_count,
                total_conversations: artifact.conversation_count,
                last_offset: cache.last_offset,
                checkpoint_saved: false,
                published: true,
                unchanged: true,
                index_path: path,
                manifest_path: SemanticManifest::path(data_dir),
            });
        }
        let tier = plan.tier;
        let outcome = if let Some(candidate) = candidate {
            self.reconcile_backfill_from_storage(
                storage,
                data_dir,
                manifest,
                plan,
                (&candidate, caps),
                sink,
            )?
        } else {
            self.build_backfill_from_storage(storage, data_dir, manifest, plan, caps, sink)?
        };
        // Publish a cache only when the entire canonical scan observed a
        // stable archive. This is a skip hint, never serving authority: every
        // manifest, producer and artifact check above must also agree.
        let archive_stable = match (&archive_before, &boundary_before) {
            (Some(expected), _)
                if BackfillFilePair::archive(storage).as_ref() == Some(expected) =>
            {
                true
            }
            (_, Some(boundary)) => {
                boundary
                    .same_descriptor(storage)
                    .is_some_and(|current| boundary.physical_or_empty_wal_matches(&current))
                    || (outcome.published
                        && boundary.state.is_some()
                        && boundary.same_descriptor(storage).is_some()
                        && boundary
                            .canonical_metadata_matches(storage, false)
                            .unwrap_or(false))
            }
            _ => false,
        };
        // Certify the published generation's watermark before the cache
        // captures the archive: a later write would move the WAL and cost the
        // next unchanged run its cache. Checkpoint the watermark WAL frame
        // before capturing the archive stamp so closing `storage` at process
        // exit does not immediately invalidate the fresh cache (GH #595).
        if outcome.published
            && (archive_stable || archive_before.is_none())
            && self.certify_embed_watermark(storage, watermark_boundary.as_ref())
        {
            let _ = storage.raw().query("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        if outcome.published
            && archive_stable
            && let Some(archive) = BackfillFilePair::archive(storage)
            && let Some(artifact) = match tier {
                TierKind::Fast => manifest.fast_tier.as_ref(),
                TierKind::Quality => manifest.quality_tier.as_ref(),
            }
            && match manifest.coverage.get(self.embedder_id()) {
                Some(certificate) => completed_coverage_boundary_matches(storage, certificate)?,
                None => true,
            }
            && BackfillFilePair::archive(storage).as_ref() == Some(&archive)
            && let published_path = data_dir.join(&artifact.index_path)
            && let Some(vectors) =
                BackfillFilePair::capture(&published_path, &fsvi_wal_path_for(&published_path))
        {
            let archive_wal_empty = archive_stability::wal_has_valid_frames(
                &crate::storage::sqlite::database_sidecar_path(&archive.path, "-wal"),
            )
            .map(|has_frames| !has_frames);
            let cache = CompletedBackfillCache {
                version: 2,
                archive,
                archive_wal_empty,
                vectors,
                artifact: artifact.clone(),
                vector_space_revision: self.vector_space_revision()?.into(),
                last_offset: outcome.last_offset,
                coverage: manifest.coverage.get(self.embedder_id()).cloned(),
                coverage_files: manifest
                    .coverage
                    .get(self.embedder_id())
                    .and_then(|certificate| completed_coverage_file_stamps(data_dir, certificate)),
            };
            persist_completed_backfill_cache(data_dir, &cache_path, &cache);
        }
        Ok(outcome)
    }

    /// 962e8: a published or verified-unchanged generation holds every
    /// canonical row of the archive this batch read under the maintenance
    /// lock (the build path keeps one fingerprint across batches; reconcile
    /// compares exact document identities), so it certifies its own vector
    /// space's embed watermark. Background `cass index` runs can then extend a
    /// backfill-built tier with a delta. Writes only on change and returns
    /// whether it wrote. Never fails the batch: the tier is already published,
    /// and a missing watermark only leaves catch-up to the next backfill.
    fn certify_embed_watermark(
        &self,
        storage: &FrankenStorage,
        boundary: Option<&(crate::storage::sqlite::SemanticArchiveState, i64)>,
    ) -> bool {
        if crate::search::external_embedder::is_external_identity(self.embedder_id()) {
            return false;
        }
        let Some((state, max_id)) = boundary else {
            return false;
        };
        let recorded = (|| {
            let max_id = *max_id;
            if storage.get_last_embedded_message_id(self.embedder_id())? == Some(max_id) {
                return Ok(false);
            }
            crate::indexer::persist::with_ephemeral_writer(
                storage,
                false,
                "certifying completed semantic coverage",
                |writer| {
                    writer.set_last_embedded_message_id_if_unchanged(
                        self.embedder_id(),
                        max_id,
                        state,
                    )
                },
            )
        })();
        recorded.unwrap_or_else(|error| {
            tracing::warn!(
                %error,
                embedder_id = self.embedder_id(),
                "semantic backfill published but could not record its embed watermark"
            );
            false
        })
    }

    fn build_backfill_from_storage(
        &self,
        storage: &FrankenStorage,
        data_dir: &Path,
        manifest: &mut SemanticManifest,
        plan: SemanticBackfillStoragePlan,
        caps: SemanticCheckpointCaps,
        sink: &SemanticProgressSink,
    ) -> Result<SemanticBackfillBatchOutcome> {
        let mut coverage = SemanticBuildSnapshot::capture(storage, self.embedder_id())?;
        // A cursor without its vectors proves no coverage. This includes a
        // crash after moving staging to live but before saving the manifest.
        if manifest.checkpoint.as_ref().is_some_and(|checkpoint| {
            checkpoint.tier == plan.tier && checkpoint.embedder_id == self.embedder_id()
        }) {
            // A missing staging owner must restart at the beginning. Persist
            // abandonment before prepare_backfill_serving reloads the ledger;
            // never resurrect its old cursor or erase a concurrent checkpoint.
            if let Some(current) = SemanticManifest::load(data_dir)? {
                anyhow::ensure!(
                    current.checkpoint == manifest.checkpoint,
                    "semantic checkpoint changed before missing-staging recovery; retry"
                );
                let expected = current.clone();
                *manifest = current;
                manifest.checkpoint = None;
                manifest.save_if_unchanged(data_dir, Some(&expected))?;
            } else {
                manifest.checkpoint = None;
            }
        }
        self.prepare_backfill_serving(data_dir, manifest, &plan)?;
        let prior_checkpoint = manifest.checkpoint.as_ref().filter(|checkpoint| {
            checkpoint.tier == plan.tier
                && checkpoint.embedder_id == self.embedder_id()
                && checkpoint.is_valid(&plan.db_fingerprint)
        });
        let after_conversation_id = prior_checkpoint.map_or(0, |checkpoint| checkpoint.last_offset);
        let prior_last_message_id =
            prior_checkpoint.and_then(|checkpoint| checkpoint.last_message_id);
        let replay_seed_key = if after_conversation_id == 0 && prior_last_message_id.is_none() {
            self.replay_cache
                .capture_seed_key(self, storage, &plan)
                .ok()
                .flatten()
        } else {
            None
        };
        let cached_total_conversations = cached_semantic_total_conversations(
            manifest,
            plan.tier,
            self.embedder_id(),
            &plan.db_fingerprint,
        );

        if sink.is_active() {
            sink.emit(
                SemanticProgressEvent::SelectionStart,
                SemanticProgressFields {
                    last_conversation_id: Some(after_conversation_id),
                    last_message_id: prior_last_message_id,
                    rows_total: Some(saturating_u64_from_usize(plan.max_conversations)),
                    note: Some(plan.tier.as_str().to_string()),
                    ..Default::default()
                },
            );
            sink.emit(
                SemanticProgressEvent::SelectionCountStart,
                SemanticProgressFields {
                    last_conversation_id: Some(after_conversation_id),
                    last_message_id: prior_last_message_id,
                    note: Some(
                        cached_total_conversations
                            .map_or("database", |(_, source)| source)
                            .to_string(),
                    ),
                    ..Default::default()
                },
            );
        }

        let total_conversations = match cached_total_conversations {
            Some((total, _)) => total,
            None => match total_semantic_conversations_with_cancel(
                storage,
                self.external_cancelled.as_ref(),
            ) {
                Ok(total) => total,
                Err(err) => {
                    if sink.is_active() {
                        sink.emit(
                            SemanticProgressEvent::Error,
                            SemanticProgressFields {
                                error: Some(format!("selection count: {err}")),
                                last_conversation_id: Some(after_conversation_id),
                                last_message_id: prior_last_message_id,
                                ..Default::default()
                            },
                        );
                    }
                    return Err(err);
                }
            },
        };

        if sink.is_active() {
            sink.emit(
                SemanticProgressEvent::SelectionCountDone,
                SemanticProgressFields {
                    rows_processed: Some(total_conversations),
                    rows_total: Some(total_conversations),
                    last_conversation_id: Some(after_conversation_id),
                    last_message_id: prior_last_message_id,
                    note: Some(
                        cached_total_conversations
                            .map_or("database", |(_, source)| source)
                            .to_string(),
                    ),
                    ..Default::default()
                },
            );
        }

        let batch = match fetch_canonical_embedding_batch_inner_with_caps_and_total(
            storage,
            after_conversation_id,
            plan.max_conversations,
            prior_last_message_id,
            caps,
            total_conversations,
            Some(sink),
        ) {
            Ok(batch) => batch,
            Err(err) => {
                if sink.is_active() {
                    sink.emit(
                        SemanticProgressEvent::Error,
                        SemanticProgressFields {
                            error: Some(format!("selection: {err}")),
                            last_conversation_id: Some(after_conversation_id),
                            last_message_id: prior_last_message_id,
                            ..Default::default()
                        },
                    );
                }
                return Err(err);
            }
        };

        if sink.is_active() {
            sink.emit(
                SemanticProgressEvent::SelectionDone,
                SemanticProgressFields {
                    last_conversation_id: Some(batch.last_conversation_id),
                    last_message_id: prior_last_message_id,
                    conversations_in_batch: Some(batch.conversations_in_batch),
                    rows_total: Some(batch.total_conversations),
                    ..Default::default()
                },
            );
            // PacketReplay {start,progress,done} bracket the
            // envelope/messages/packet build done by
            // `fetch_canonical_embedding_batch`. We can't easily plumb
            // a callback inside that helper without refactoring it, so
            // the start/done bracket here straddles the work that
            // already happened (replay always finishes before we see
            // the result). A future refactor — flagged in the
            // SQL-shape follow-up — can move the packet-replay work
            // into a streaming iterator and emit `progress` ticks
            // per conversation. For now, the bracket still gives
            // operators a clear "we got past replay" signal.
            sink.emit(
                SemanticProgressEvent::PacketReplayStart,
                SemanticProgressFields {
                    conversations_in_batch: Some(batch.conversations_in_batch),
                    ..Default::default()
                },
            );
            sink.emit(
                SemanticProgressEvent::PacketReplayProgress,
                SemanticProgressFields {
                    conversations_in_batch: Some(batch.conversations_in_batch),
                    rows_processed: Some(saturating_u64_from_usize(batch.inputs.len())),
                    bytes: Some(
                        batch
                            .inputs
                            .iter()
                            .map(|i| saturating_u64_from_usize(i.content.len()))
                            .sum(),
                    ),
                    ..Default::default()
                },
            );
            sink.emit(
                SemanticProgressEvent::PacketReplayDone,
                SemanticProgressFields {
                    conversations_in_batch: Some(batch.conversations_in_batch),
                    rows_processed: Some(saturating_u64_from_usize(batch.inputs.len())),
                    ..Default::default()
                },
            );
        }

        // Compute the freshest `last_message_id` from the inputs we are
        // about to embed. EmbeddingInput.message_id is u64 (canonical
        // message PK); we coerce to i64 since the manifest stores i64.
        let batch_last_message_id = batch
            .inputs
            .iter()
            .map(|input| i64::try_from(input.message_id).unwrap_or(i64::MAX))
            .max();
        let next_last_message_id = match (prior_last_message_id, batch_last_message_id) {
            (Some(prior), Some(batch_max)) => Some(prior.max(batch_max)),
            (Some(prior), None) => Some(prior),
            (None, Some(batch_max)) => Some(batch_max),
            (None, None) => None,
        };

        if batch.cursor_exhausted
            && let Some(snapshot) = &mut coverage
        {
            if after_conversation_id == 0 && prior_last_message_id.is_none() {
                let min_conversation_id: i64 = storage.raw().query_row_map(
                    "SELECT COALESCE(MIN(id), 1) FROM conversations",
                    &[] as &[ParamValue],
                    |row| row.get_typed(0),
                )?;
                if min_conversation_id > 0 {
                    let mut doc_hasher = CanonicalDocumentDigestHasher::new();
                    for input in &batch.inputs {
                        doc_hasher.update_input(input);
                    }
                    snapshot.bind_canonical_document_digest(doc_hasher.finish());
                }
            }
            snapshot.prepare_parents_with_sink(storage, data_dir, sink)?;
        }
        if batch.cursor_exhausted
            && after_conversation_id == 0
            && prior_last_message_id.is_none()
            && replay_seed_key.is_some()
            && let Err(error) = self.replay_cache.seed_from_full_build(
                self,
                storage,
                data_dir,
                &plan,
                replay_seed_key,
                &batch.inputs,
                &batch.conversation_input_spans,
            )
        {
            self.check_external_cancelled()?;
            tracing::debug!(%error, "could not seed canonical semantic replay cache after full build");
        }
        let outcome = self.run_backfill_batch_with_coverage(
            &batch.inputs,
            data_dir,
            manifest,
            SemanticBackfillBatchPlan {
                tier: plan.tier,
                db_fingerprint: plan.db_fingerprint,
                model_revision: plan.model_revision,
                total_conversations: batch.total_conversations,
                conversations_in_batch: batch.conversations_in_batch,
                last_offset: batch.last_conversation_id,
                cursor_exhausted: batch.cursor_exhausted,
            },
            next_last_message_id,
            sink,
            if batch.cursor_exhausted {
                coverage.map(|snapshot| (storage, snapshot))
            } else {
                None
            },
        );

        match &outcome {
            Ok(o) => {
                if sink.is_active() {
                    sink.emit(
                        SemanticProgressEvent::Complete,
                        SemanticProgressFields {
                            rows_processed: Some(o.conversations_processed),
                            rows_total: Some(o.total_conversations),
                            last_conversation_id: Some(o.last_offset),
                            last_message_id: next_last_message_id,
                            ..Default::default()
                        },
                    );
                }
            }
            Err(err) => {
                if sink.is_active() {
                    sink.emit(
                        SemanticProgressEvent::Error,
                        SemanticProgressFields {
                            error: Some(err.to_string()),
                            last_conversation_id: Some(batch.last_conversation_id),
                            last_message_id: next_last_message_id,
                            ..Default::default()
                        },
                    );
                }
            }
        }

        outcome
    }

    /// Build or verify an HNSW index for approximate nearest neighbor search.
    ///
    /// A matching persisted native graph is retained without rewriting it.
    /// Missing, invalid, or differently configured graphs are rebuilt from the
    /// existing vectors and read back before success is reported.
    ///
    /// # Arguments
    /// * `vector_index` - The VectorIndex to build HNSW from
    /// * `data_dir` - Directory to save the HNSW index
    /// * `m` - Max connections per node (default: 16)
    /// * `ef_construction` - Search width during build (default: 200)
    ///
    /// # Returns
    /// Path to the saved HNSW index file
    pub fn build_hnsw_index(
        &self,
        vector_index: &FsVectorIndex,
        data_dir: &Path,
        m: Option<usize>,
        ef_construction: Option<usize>,
    ) -> Result<PathBuf> {
        let expected_revision = self.vector_space_revision()?;
        if vector_index.embedder_id() != self.embedder_id()
            || vector_index.dimension() != self.embedder_dimension()
            || vector_index.embedder_revision() != expected_revision
        {
            bail!(
                "cannot build HNSW for an incompatible semantic vector space: expected {} revision {} dimension {}, found {} revision {} dimension {}",
                self.embedder_id(),
                expected_revision,
                self.embedder_dimension(),
                vector_index.embedder_id(),
                vector_index.embedder_revision(),
                vector_index.dimension()
            );
        }
        let config = FsHnswConfig {
            m: m.unwrap_or(FS_HNSW_DEFAULT_M),
            ef_construction: ef_construction.unwrap_or(FS_HNSW_DEFAULT_EF_CONSTRUCTION),
            ..FsHnswConfig::default()
        };
        let hnsw_path = hnsw_index_path(data_dir, self.embedder_id());
        crate::search::ann_index::maintain_hnsw_accelerator(
            &hnsw_path,
            vector_index,
            config,
            false,
        )?;
        Ok(hnsw_path)
    }
}

/// Configuration for a read-only semantic backfill dry-run scan (GH #599).
#[derive(Clone, Default)]
pub struct SemanticBackfillDryRunOptions {
    pub batch_conversations: usize,
    pub after_conversation_id: i64,
    pub after_message_id: Option<i64>,
    pub dimension: Option<usize>,
    pub cancelled: Option<crate::search::external_embedder::CancelCheck>,
}

/// Active per-checkpoint selection caps reported alongside a dry-run plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct SemanticCheckpointCapsSnapshot {
    pub max_messages_per_checkpoint: usize,
    pub max_bytes_per_checkpoint: u64,
}

/// Projection of what the next single backfill batch will select under the
/// current `--batch-conversations` limit and checkpoint caps.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SemanticBackfillFirstBatchPlan {
    pub start_after_conversation_id: i64,
    pub start_after_message_id: Option<i64>,
    pub conversations: u64,
    pub messages: u64,
    pub content_bytes: u64,
    pub estimated_docs: u64,
    pub last_conversation_id: i64,
    pub stopped_by: &'static str,
}

/// Read-only archive-wide estimate of semantic backfill passage counts and
/// index size produced by streaming conversations in primary-key order (GH #599).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct SemanticBackfillDryRunPlan {
    pub chunking_version: u32,
    pub max_embed_chars: usize,
    pub embedding_passage_chars: usize,
    pub max_embedding_passages: usize,
    pub total_conversations: u64,
    pub total_messages: u64,
    pub total_content_bytes: u64,
    pub multi_passage_messages: u64,
    pub skipped_passages: u64,
    pub estimated_docs: u64,
    pub avg_docs_per_conversation: f64,
    pub max_docs_in_conversation: u64,
    pub max_docs_conversation_id: Option<i64>,
    pub dimension: Option<usize>,
    pub estimated_vector_payload_bytes: Option<u64>,
    pub estimated_index_bytes: Option<u64>,
    pub checkpoint_caps: SemanticCheckpointCapsSnapshot,
    pub first_batch: SemanticBackfillFirstBatchPlan,
}

/// Conservative per-document metadata/doc-ID overhead in FSVI files beyond the
/// F16 vector payload (`dimension * 2` bytes). Used only for dry-run planning.
const DRY_RUN_FSVI_RECORD_OVERHEAD_BYTES: u64 = 96;

/// Compute exact expected semantic passage counts and first-batch selection
/// using a read-only streaming pass over canonical storage (GH #599).
///
/// Mirrors `fetch_canonical_embedding_batch_inner_with_caps_and_total`,
/// `select_checkpoint_capped_conversations_lazily`, `embedding_passages`, and
/// `prepare_window` so `estimated_docs` and `first_batch.estimated_docs` match
/// the real build path without loading a model, acquiring write locks, or
/// making external network requests.
pub fn plan_backfill_from_storage(
    storage: &FrankenStorage,
    options: SemanticBackfillDryRunOptions,
) -> Result<SemanticBackfillDryRunPlan> {
    let caps = SemanticCheckpointCaps::from_env();
    let batch_limit = options.batch_conversations.max(1);
    let cancelled = options.cancelled.as_ref();
    check_semantic_scan_cancelled(cancelled)?;

    let hot_tail_ids = semantic_hot_tail_ids(storage)?;
    let page_size = 1_024_i64;
    let mut page_cursor = 0_i64;

    let mut total_conversations = 0_u64;
    let mut total_messages = 0_u64;
    let mut total_content_bytes = 0_u64;
    let mut multi_passage_messages = 0_u64;
    let mut skipped_passages = 0_u64;
    let mut estimated_docs = 0_u64;
    let mut max_docs_in_conversation = 0_u64;
    let mut max_docs_conversation_id: Option<i64> = None;

    let mut first_batch_conversations = 0_u64;
    let mut first_batch_messages = 0_usize;
    let mut first_batch_bytes = 0_u64;
    let mut first_batch_docs = 0_u64;
    let mut first_batch_last_conversation_id = options.after_conversation_id;
    let mut first_batch_stopped_by: Option<&'static str> = None;

    loop {
        check_semantic_scan_cancelled(cancelled)?;
        let page: Vec<(i64, Option<i64>)> = storage
            .raw()
            .query_map_collect(
                "SELECT id, last_message_idx
                 FROM conversations
                 WHERE id > ?1
                 ORDER BY id ASC
                 LIMIT ?2",
                &[ParamValue::from(page_cursor), ParamValue::from(page_size)],
                |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
            )
            .with_context(|| {
                format!("listing conversations for backfill dry-run after id {page_cursor}")
            })?;
        if page.is_empty() {
            break;
        }
        let page_len = page.len();
        page_cursor = page
            .last()
            .map_or(page_cursor, |(conversation_id, _)| *conversation_id);

        for (conversation_id, legacy_last_message_idx) in page {
            check_semantic_scan_cancelled(cancelled)?;
            let likely_non_empty =
                legacy_last_message_idx.is_some() || hot_tail_ids.contains(&conversation_id);
            let messages = if likely_non_empty
                || semantic_conversation_has_message_after(storage, conversation_id, None)?
            {
                storage.fetch_messages_for_lexical_rebuild(conversation_id)?
            } else {
                Vec::new()
            };
            if messages.is_empty() {
                continue;
            }

            total_conversations = total_conversations.saturating_add(1);
            let mut conv_docs = 0_u64;
            let mut eligible_messages = 0_usize;
            let mut eligible_bytes = 0_u64;
            let mut eligible_docs = 0_u64;
            let after_cursor_conv = conversation_id > options.after_conversation_id;

            for message in &messages {
                total_messages = total_messages.saturating_add(1);
                let msg_bytes = saturating_u64_from_usize(message.content.len());
                total_content_bytes = total_content_bytes.saturating_add(msg_bytes);
                let msg_eligible = after_cursor_conv
                    && options.after_message_id.is_none_or(|min_exclusive| {
                        message.id.is_some_and(|id| id > min_exclusive)
                    });
                if msg_eligible {
                    eligible_messages = eligible_messages.saturating_add(1);
                    eligible_bytes = eligible_bytes.saturating_add(msg_bytes);
                }

                if message.content.is_empty() || message.id.and_then(message_id_from_db).is_none() {
                    continue;
                }
                let passages = embedding_passages(&message.content);
                if passages.len() > 1 {
                    multi_passage_messages = multi_passage_messages.saturating_add(1);
                }
                let mut msg_docs = 0_u64;
                for passage in passages {
                    if canonicalize_for_embedding(passage).is_empty() {
                        skipped_passages = skipped_passages.saturating_add(1);
                    } else {
                        msg_docs = msg_docs.saturating_add(1);
                    }
                }
                conv_docs = conv_docs.saturating_add(msg_docs);
                if msg_eligible {
                    eligible_docs = eligible_docs.saturating_add(msg_docs);
                }
            }

            estimated_docs = estimated_docs.saturating_add(conv_docs);
            if conv_docs > max_docs_in_conversation {
                max_docs_in_conversation = conv_docs;
                max_docs_conversation_id = Some(conversation_id);
            }

            if after_cursor_conv && first_batch_stopped_by.is_none() && eligible_messages > 0 {
                let batch_count_full = first_batch_conversations >= batch_limit as u64;
                let msg_cap_full = caps.message_limited()
                    && first_batch_conversations > 0
                    && first_batch_messages >= caps.max_messages;
                let byte_cap_full = caps.byte_limited()
                    && first_batch_conversations > 0
                    && first_batch_bytes >= caps.max_bytes;
                let would_exceed_msgs = caps.message_limited()
                    && first_batch_conversations > 0
                    && first_batch_messages.saturating_add(eligible_messages) > caps.max_messages;
                let would_exceed_bytes = caps.byte_limited()
                    && first_batch_conversations > 0
                    && first_batch_bytes.saturating_add(eligible_bytes) > caps.max_bytes;

                if batch_count_full {
                    first_batch_stopped_by = Some("batch_conversations");
                } else if msg_cap_full || would_exceed_msgs {
                    first_batch_stopped_by = Some("max_messages_per_checkpoint");
                } else if byte_cap_full || would_exceed_bytes {
                    first_batch_stopped_by = Some("max_bytes_per_checkpoint");
                } else {
                    first_batch_conversations = first_batch_conversations.saturating_add(1);
                    first_batch_messages = first_batch_messages.saturating_add(eligible_messages);
                    first_batch_bytes = first_batch_bytes.saturating_add(eligible_bytes);
                    first_batch_docs = first_batch_docs.saturating_add(eligible_docs);
                    first_batch_last_conversation_id = conversation_id;
                }
            }
        }

        if page_len < page_size as usize {
            break;
        }
    }

    let avg_docs_per_conversation = if total_conversations == 0 {
        0.0
    } else {
        estimated_docs as f64 / total_conversations as f64
    };
    let estimated_vector_payload_bytes = options.dimension.map(|dim| {
        estimated_docs
            .saturating_mul(saturating_u64_from_usize(dim))
            .saturating_mul(2)
    });
    let estimated_index_bytes = estimated_vector_payload_bytes.map(|payload| {
        payload.saturating_add(estimated_docs.saturating_mul(DRY_RUN_FSVI_RECORD_OVERHEAD_BYTES))
    });
    let stopped_by = first_batch_stopped_by.unwrap_or(if first_batch_conversations == 0 {
        "none"
    } else {
        "complete"
    });

    Ok(SemanticBackfillDryRunPlan {
        chunking_version: CHUNKING_STRATEGY_VERSION,
        max_embed_chars: crate::search::canonicalize::MAX_EMBED_CHARS,
        embedding_passage_chars: crate::search::canonicalize::EMBEDDING_PASSAGE_CHARS,
        max_embedding_passages: crate::search::canonicalize::MAX_EMBEDDING_PASSAGES,
        total_conversations,
        total_messages,
        total_content_bytes,
        multi_passage_messages,
        skipped_passages,
        estimated_docs,
        avg_docs_per_conversation,
        max_docs_in_conversation,
        max_docs_conversation_id,
        dimension: options.dimension,
        estimated_vector_payload_bytes,
        estimated_index_bytes,
        checkpoint_caps: SemanticCheckpointCapsSnapshot {
            max_messages_per_checkpoint: caps.max_messages,
            max_bytes_per_checkpoint: caps.max_bytes,
        },
        first_batch: SemanticBackfillFirstBatchPlan {
            start_after_conversation_id: options.after_conversation_id,
            start_after_message_id: options.after_message_id,
            conversations: first_batch_conversations,
            messages: saturating_u64_from_usize(first_batch_messages),
            content_bytes: first_batch_bytes,
            estimated_docs: first_batch_docs,
            last_conversation_id: first_batch_last_conversation_id,
            stopped_by,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use crate::storage::sqlite::FrankenStorage;
    use serde_json::json;
    use std::path::Path;
    use tempfile::tempdir;

    #[test]
    fn hnsw_maintenance_refuses_an_incompatible_vector_contract() -> Result<()> {
        let temp = tempdir()?;
        let indexer = SemanticIndexer::new("hash", None)?;
        for (name, embedder_id, revision, dimension) in [
            ("old-input", "fnv1a-384", "hash-fnv1a-modular-v1", 384),
            ("other-model", "minilm-384", HASH_VECTOR_SPACE_REVISION, 384),
            (
                "other-dimension",
                "fnv1a-384",
                HASH_VECTOR_SPACE_REVISION,
                16,
            ),
        ] {
            let path = temp.path().join(format!("{name}.fsvi"));
            let mut writer = FsVectorIndex::create_with_revision(
                &path,
                embedder_id,
                revision,
                dimension,
                FsQuantization::F16,
            )?;
            let mut vector = vec![0.0; dimension];
            vector[0] = 1.0;
            writer.write_record("example", &vector)?;
            writer.finish()?;
            let index = FsVectorIndex::open_read_only(&path)?;
            let error = indexer
                .build_hnsw_index(&index, temp.path(), None, None)
                .expect_err("foreign vector contracts must be refused before graph publication");
            assert!(
                error
                    .to_string()
                    .contains("incompatible semantic vector space")
            );
            assert!(!hnsw_index_path(temp.path(), indexer.embedder_id()).exists());
        }
        Ok(())
    }

    /// Counts inference inputs while executing the real hash producer.
    struct MeasuredHashEmbedder {
        inner: HashEmbedder,
        calls: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>,
        fault: Option<EmbeddingFault>,
    }

    #[derive(Clone, Copy, Debug)]
    enum EmbeddingFault {
        Inference,
        Count,
        Dimension,
        NonFinite,
    }

    impl Embedder for MeasuredHashEmbedder {
        fn embed_sync(&self, text: &str) -> crate::search::embedder::EmbedderResult<Vec<f32>> {
            self.inner.embed_sync(text)
        }

        fn embed_batch_sync(
            &self,
            texts: &[&str],
        ) -> crate::search::embedder::EmbedderResult<Vec<Vec<f32>>> {
            self.calls
                .lock()
                .unwrap()
                .push(texts.iter().map(|text| (*text).to_owned()).collect());
            let mut vectors = self.inner.embed_batch_sync(texts)?;
            match self.fault {
                Some(EmbeddingFault::Inference) => {
                    return Err(crate::search::embedder::EmbedderError::EmbeddingFailed {
                        model: self.inner.id().to_owned(),
                        source: Box::new(std::io::Error::other("injected inference failure")),
                    });
                }
                Some(EmbeddingFault::Count) => {
                    vectors.pop();
                }
                Some(EmbeddingFault::Dimension) => {
                    vectors.last_mut().unwrap().pop();
                }
                Some(EmbeddingFault::NonFinite) => {
                    vectors.last_mut().unwrap()[0] = f32::NAN;
                }
                None => {}
            }
            Ok(vectors)
        }

        fn dimension(&self) -> usize {
            self.inner.dimension()
        }

        fn id(&self) -> &str {
            self.inner.id()
        }

        fn is_semantic(&self) -> bool {
            self.inner.is_semantic()
        }

        fn category(&self) -> frankensearch::ModelCategory {
            self.inner.category()
        }

        fn tier(&self) -> frankensearch::ModelTier {
            self.inner.tier()
        }
    }

    fn assert_embedding_outputs_bitwise_equal(
        actual: &[EmbeddedMessage],
        expected: &[EmbeddedMessage],
    ) {
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(expected) {
            assert_eq!(actual.message_id, expected.message_id);
            assert_eq!(actual.created_at_ms, expected.created_at_ms);
            assert_eq!(actual.agent_id, expected.agent_id);
            assert_eq!(actual.workspace_id, expected.workspace_id);
            assert_eq!(actual.source_id, expected.source_id);
            assert_eq!(actual.role, expected.role);
            assert_eq!(actual.chunk_idx, expected.chunk_idx);
            assert_eq!(actual.content_hash, expected.content_hash);
            assert_eq!(
                actual
                    .embedding
                    .iter()
                    .map(|v| v.to_bits())
                    .collect::<Vec<_>>(),
                expected
                    .embedding
                    .iter()
                    .map(|v| v.to_bits())
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn exact_embedding_reuse_preserves_rows_across_batches_windows_and_invocations() -> Result<()> {
        let messages: Vec<_> = [
            "**repeat alpha**",
            "repeat alpha",
            "repeat beta",
            "repeat alpha",
            "",
            "caf\u{e9} evidence",
            "cafe\u{301} evidence",
            "repeat beta",
            "repeat alpha",
            "repeat beta",
            "caf\u{e9} evidence",
            "repeat alpha",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, content)| EmbeddingInput {
            message_id: i as u64 + 1,
            created_at_ms: -(i as i64),
            agent_id: i as u32 + 10,
            workspace_id: i as u32 + 20,
            source_id: i as u32 + 30,
            role: (i % 3) as u8,
            chunk_idx: i as u8,
            content: content.to_owned(),
        })
        .collect();
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut indexer = SemanticIndexer::new("hash", None)?.with_batch_size(2)?;
        assert!(
            indexer.exact_reuse,
            "the concrete hash factory admits reuse"
        );
        indexer.embedder = Box::new(MeasuredHashEmbedder {
            inner: HashEmbedder::default(),
            calls: calls.clone(),
            fault: None,
        });
        let mut progress = Vec::new();
        let actual = indexer.embed_messages_with_progress(&messages, |done, total| {
            progress.push((done, total));
        })?;
        let first_calls = calls.lock().unwrap().clone();
        assert_eq!(
            first_calls.concat(),
            ["repeat alpha", "repeat beta", "caf\u{e9} evidence"]
        );
        assert!(
            first_calls
                .iter()
                .all(|batch| !batch.is_empty() && batch.len() <= 2)
        );
        assert_eq!(actual.len(), 11, "only the empty canonical row is omitted");
        assert_eq!(progress.last(), Some(&(messages.len(), messages.len())));
        assert!(progress.windows(2).all(|pair| pair[0].0 <= pair[1].0));

        let again = indexer.embed_messages(&messages)?;
        assert_embedding_outputs_bitwise_equal(&again, &actual);
        assert_eq!(calls.lock().unwrap().concat().len(), 6);

        // The same concrete producer without admission takes the original
        // per-row inference path, even though its ID still says fnv1a-384.
        indexer.exact_reuse = false;
        calls.lock().unwrap().clear();
        let incumbent = indexer.embed_messages(&messages)?;
        assert_eq!(calls.lock().unwrap().concat().len(), 11);
        assert_embedding_outputs_bitwise_equal(&actual, &incumbent);
        let tmp = tempdir()?;
        let index = indexer.build_and_save_index(actual, tmp.path())?;
        assert_eq!(
            index.record_count(),
            11,
            "reuse must not deduplicate messages"
        );
        Ok(())
    }

    #[test]
    fn exact_embedding_reuse_checks_full_text_in_colliding_hash_buckets() -> Result<()> {
        let messages = [
            EmbeddingInput::new(1, "alpha distinctive evidence"),
            EmbeddingInput::new(2, "beta unrelated evidence"),
            EmbeddingInput::new(3, "alpha distinctive evidence"),
        ];
        let mut prepared = prepare_window(&messages, true);
        for item in &mut prepared {
            item.hash = [7; 32];
        }
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let embedder = MeasuredHashEmbedder {
            inner: HashEmbedder::default(),
            calls: calls.clone(),
            fault: None,
        };
        let mut outputs = Vec::new();
        let mut reuse = ExactEmbeddingReuse::default();
        for item in &prepared {
            flush_prepared_batch(
                std::slice::from_ref(item),
                &mut outputs,
                &ProgressBar::hidden(),
                &embedder,
                Some(&mut reuse),
            )?;
        }
        assert_eq!(calls.lock().unwrap().concat().len(), 2);
        assert_eq!(reuse.by_hash.len(), 1);
        assert_eq!(reuse.by_hash[&[7; 32]].len(), 2);
        for (output, item) in outputs.iter().zip(&prepared) {
            assert_eq!(output.message_id, item.msg.message_id);
            assert_eq!(
                output.embedding,
                embedder.inner.embed_sync(&item.canonical)?
            );
        }
        assert_ne!(outputs[0].embedding, outputs[1].embedding);
        assert_eq!(outputs[0].embedding, outputs[2].embedding);
        Ok(())
    }

    #[test]
    fn exact_embedding_reuse_failed_batch_preserves_state_and_can_retry() -> Result<()> {
        let messages = [
            EmbeddingInput::new(1, "existing canonical evidence"),
            EmbeddingInput::new(2, "existing canonical evidence"),
            EmbeddingInput::new(3, "new beta evidence"),
            EmbeddingInput::new(4, "new gamma evidence"),
        ];
        let prepared = prepare_window(&messages, true);
        for fault in [
            EmbeddingFault::Inference,
            EmbeddingFault::Count,
            EmbeddingFault::Dimension,
            EmbeddingFault::NonFinite,
        ] {
            let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let mut embedder = MeasuredHashEmbedder {
                inner: HashEmbedder::default(),
                calls: calls.clone(),
                fault: None,
            };
            let mut outputs = Vec::new();
            let mut reuse = ExactEmbeddingReuse::default();
            let progress = ProgressBar::hidden();
            flush_prepared_batch(
                &prepared[..1],
                &mut outputs,
                &progress,
                &embedder,
                Some(&mut reuse),
            )?;
            let prior_outputs = outputs.clone();
            let prior_cache = reuse.by_hash.clone();
            let prior_progress = progress.position();
            embedder.fault = Some(fault);
            let error = flush_prepared_batch(
                &prepared[1..],
                &mut outputs,
                &progress,
                &embedder,
                Some(&mut reuse),
            )
            .expect_err("an invalid producer batch must fail before output or cache mutation");
            let expected_error = match fault {
                EmbeddingFault::Inference => "injected inference failure",
                EmbeddingFault::Count => "embedder returned 1 embeddings for 2 inputs",
                EmbeddingFault::Dimension => "embedding dimension mismatch",
                EmbeddingFault::NonFinite => "contains a non-finite value",
            };
            assert!(error.to_string().contains(expected_error), "{error:#}");
            assert_embedding_outputs_bitwise_equal(&outputs, &prior_outputs);
            assert_eq!(reuse.by_hash, prior_cache, "{fault:?}");
            assert_eq!(progress.position(), prior_progress, "{fault:?}");

            embedder.fault = None;
            flush_prepared_batch(
                &prepared[1..],
                &mut outputs,
                &progress,
                &embedder,
                Some(&mut reuse),
            )?;
            assert_eq!(outputs.len(), 4);
            assert_eq!(progress.position(), 4);
            assert_eq!(reuse.by_hash.len(), 3);
            assert_eq!(
                calls.lock().unwrap().as_slice(),
                &[
                    vec!["existing canonical evidence".to_owned()],
                    vec![
                        "new beta evidence".to_owned(),
                        "new gamma evidence".to_owned()
                    ],
                    vec![
                        "new beta evidence".to_owned(),
                        "new gamma evidence".to_owned()
                    ],
                ]
            );
            for (output, input) in outputs.iter().zip(&prepared) {
                assert_eq!(output.message_id, input.msg.message_id);
                assert_eq!(
                    output.embedding,
                    embedder.inner.embed_sync(&input.canonical)?
                );
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires an attested native MiniLM bundle in CASS_NATIVE_REUSE_MODEL_DIR; never downloads"]
    fn exact_embedding_reuse_native_model_preserves_batch_composition_bits() -> Result<()> {
        let model_dir = PathBuf::from(
            dotenvy::var("CASS_NATIVE_REUSE_MODEL_DIR")
                .context("set CASS_NATIVE_REUSE_MODEL_DIR to an existing attested model bundle")?,
        );
        assert!(
            crate::search::fastembed_embedder::model_dir_override().is_none(),
            "the factory proof must use its supplied managed model directory"
        );
        let data_dir = tempfile::tempdir()?;
        let managed_model_dir = FastEmbedder::default_model_dir(data_dir.path());
        fs::create_dir_all(&managed_model_dir)?;
        let manifest = crate::search::model_download::ModelManifest::minilm_v2();
        for file in &manifest.files {
            let source = crate::search::model_download::model_file_path(&model_dir, file)
                .with_context(|| format!("missing supplied model file: {}", file.name))?;
            assert_eq!(
                fs::copy(source, managed_model_dir.join(file.local_name()))?,
                file.size
            );
        }
        let mut indexer =
            SemanticIndexer::new("minilm", Some(data_dir.path()))?.with_batch_size(1)?;
        assert!(
            indexer.exact_reuse,
            "the real English MiniLM factory admits exact reuse"
        );
        indexer.exact_reuse = false;
        assert!(indexer.embedder.is_semantic());
        assert_eq!(indexer.embedder_dimension(), 384);
        let short = "The database transaction recovered from its durable checkpoint.";
        let long = "A compiler investigation compares generated machine instructions. ".repeat(28);
        let unicode = "Unicode normalization preserves caf\u{e9} and \u{6771}\u{4eac} evidence.";
        let messages: Vec<_> = [
            short,
            long.as_str(),
            short,
            unicode,
            long.as_str(),
            short,
            unicode,
            "A separate source message retains its own workspace provenance.",
            short,
        ]
        .into_iter()
        .enumerate()
        .map(|(i, content)| EmbeddingInput {
            message_id: i as u64 + 1,
            created_at_ms: i as i64,
            agent_id: i as u32,
            workspace_id: i as u32 + 1,
            source_id: i as u32 + 2,
            role: ROLE_USER,
            chunk_idx: 0,
            content: content.to_owned(),
        })
        .collect();
        let singleton_incumbent = indexer.embed_messages(&messages)?;
        assert_eq!(singleton_incumbent.len(), messages.len());
        for batch_size in [1, 2, 8] {
            indexer.batch_size = batch_size;
            indexer.exact_reuse = false;
            let incumbent = indexer.embed_messages(&messages)?;
            assert_embedding_outputs_bitwise_equal(&incumbent, &singleton_incumbent);
            indexer.exact_reuse = true;
            let reused = indexer.embed_messages(&messages)?;
            assert_embedding_outputs_bitwise_equal(&reused, &incumbent);
        }
        Ok(())
    }

    #[test]
    fn multilingual_model_has_a_distinct_registered_vector_space_revision() {
        let baseline = expected_vector_space_revision("minilm-384").expect("MiniLM revision");
        let multilingual = expected_vector_space_revision("multilingual-minilm-384")
            .expect("multilingual MiniLM revision");
        assert_ne!(baseline, multilingual);
        assert!(
            multilingual
                .contains("59160d9e43d396d05b4139c99f9feb7922da14868587fca7e33d379821a41405")
        );
    }

    /// cass #309: length-aware embed batching must cap both row count and
    /// `row_count × max_canonical_len` per batch, never drop or reorder rows,
    /// and keep a single over-budget message as its own one-row batch.
    #[test]
    fn length_aware_batches_bounds_count_and_chars() {
        fn rows<'a>(inputs: &'a [EmbeddingInput], lens: &[usize]) -> Vec<Prepared<'a>> {
            lens.iter()
                .enumerate()
                .map(|(i, &len)| Prepared {
                    msg: &inputs[i],
                    canonical: "a".repeat(len),
                    hash: [0u8; 32],
                })
                .collect()
        }
        let inputs: Vec<EmbeddingInput> =
            (0..6).map(|i| EmbeddingInput::new(i as u64, "")).collect();

        // 1) Count cap only (budget disabled): fixed chunks of max_count.
        let r = rows(&inputs, &[10, 10, 10, 10, 10]);
        assert_eq!(
            length_aware_batches(&r, 2, 0)
                .iter()
                .map(|b| b.len())
                .collect::<Vec<_>>(),
            vec![2, 2, 1]
        );

        // 2) Char budget caps batches that hold longer rows (50 each, budget
        //    100 -> at most 2 rows/batch); order is preserved.
        let r = rows(&inputs, &[50, 50, 50, 50, 50]);
        let b = length_aware_batches(&r, 128, 100);
        assert!(b.iter().all(|s| s.len() <= 2));
        let flat: Vec<u64> = b
            .iter()
            .flat_map(|s| s.iter().map(|p| p.msg.message_id))
            .collect();
        assert_eq!(flat, vec![0, 1, 2, 3, 4]);

        // 3) A single over-budget row forms its own batch; nothing is dropped.
        let r = rows(&inputs, &[10, 500, 10]);
        let b = length_aware_batches(&r, 128, 100);
        assert_eq!(b.iter().map(|s| s.len()).sum::<usize>(), 3);
        assert!(
            b.iter()
                .any(|s| s.len() == 1 && s[0].canonical.len() == 500)
        );

        // 4) Empty input -> no batches.
        assert!(length_aware_batches(&[], 8, 100).is_empty());
    }

    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
    struct ComparableSemanticInput {
        message_id: u64,
        created_at_ms: i64,
        agent_id: u32,
        workspace_id: u32,
        source_id: u32,
        role: u8,
        content: String,
    }

    fn comparable_semantic_inputs(mut inputs: Vec<EmbeddingInput>) -> Vec<ComparableSemanticInput> {
        let mut comparable: Vec<ComparableSemanticInput> = inputs
            .drain(..)
            .map(|input| ComparableSemanticInput {
                message_id: input.message_id,
                created_at_ms: input.created_at_ms,
                agent_id: input.agent_id,
                workspace_id: input.workspace_id,
                source_id: input.source_id,
                role: input.role,
                content: input.content,
            })
            .collect();
        comparable.sort();
        comparable
    }

    fn test_conversation(external_id: &str, body: &str) -> Conversation {
        test_conversation_fixture(
            external_id,
            vec![Message {
                id: None,
                idx: 0,
                role: MessageRole::User,
                author: None,
                created_at: Some(1_700_000_000_500),
                content: body.to_string(),
                extra_json: json!({}),
                snippets: Vec::new(),
            }],
            "local",
            None,
        )
    }

    fn test_conversation_with_messages(external_id: &str, messages: Vec<Message>) -> Conversation {
        test_conversation_fixture(external_id, messages, "remote-laptop", Some("builder-host"))
    }

    fn test_conversation_fixture(
        external_id: &str,
        messages: Vec<Message>,
        source_id: &str,
        origin_host: Option<&str>,
    ) -> Conversation {
        Conversation {
            id: None,
            agent_slug: "codex".to_string(),
            workspace: None,
            external_id: Some(external_id.to_string()),
            title: Some(format!("semantic {external_id}")),
            source_path: PathBuf::from(format!("/tmp/{external_id}.jsonl")),
            started_at: Some(1_700_000_000_000),
            ended_at: Some(1_700_000_001_000),
            approx_tokens: None,
            metadata_json: json!({}),
            messages,
            source_id: source_id.to_string(),
            origin_host: origin_host.map(str::to_string),
        }
    }

    fn default_scheduler_signals() -> SemanticBackfillSchedulerSignals {
        SemanticBackfillSchedulerSignals {
            foreground_pressure: false,
            lexical_repair_active: false,
            force: false,
            operator_disabled: false,
            user_active: false,
        }
    }

    #[test]
    fn semantic_backfill_scheduler_waits_for_console_idle_unless_forced() {
        let policy = SemanticPolicy::compiled_defaults();
        let active = SemanticBackfillSchedulerSignals {
            user_active: true,
            ..default_scheduler_signals()
        };
        let decision = semantic_backfill_scheduler_decision_for_capacity(&policy, 64, &active, 100);
        assert!(!decision.should_run());
        assert_eq!(decision.state, SemanticBackfillSchedulerState::Paused);
        assert_eq!(decision.reason, SemanticBackfillSchedulerReason::UserActive);

        let forced = SemanticBackfillSchedulerSignals {
            user_active: true,
            force: true,
            ..default_scheduler_signals()
        };
        let decision = semantic_backfill_scheduler_decision_for_capacity(&policy, 64, &forced, 100);
        assert!(decision.should_run());
    }

    struct EnvVarGuard {
        key: &'static str,
        prior: Option<String>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let prior = std::env::var(key).ok();
            // SAFETY: focused tests temporarily mutate process env and restore on drop.
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key, prior }
        }

        fn remove(key: &'static str) -> Self {
            let prior = std::env::var(key).ok();
            // SAFETY: focused tests temporarily mutate process env and restore on drop.
            unsafe {
                std::env::remove_var(key);
            }
            Self { key, prior }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            // SAFETY: restores the process env value captured by this test guard.
            unsafe {
                match self.prior.as_deref() {
                    Some(value) => std::env::set_var(self.key, value),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    #[test]
    fn semantic_backfill_scheduler_runs_and_scales_batch_under_idle_budget() {
        let policy = SemanticPolicy::compiled_defaults();
        let decision = semantic_backfill_scheduler_decision_for_capacity(
            &policy,
            64,
            &default_scheduler_signals(),
            80,
        );

        assert!(decision.should_run());
        assert_eq!(decision.state, SemanticBackfillSchedulerState::Running);
        assert_eq!(
            decision.reason,
            SemanticBackfillSchedulerReason::IdleBudgetAvailable
        );
        assert_eq!(decision.scheduled_batch_conversations, 51);
        assert_eq!(decision.current_capacity_pct, 80);
        assert_eq!(decision.next_eligible_after_ms, 0);
    }

    #[test]
    fn semantic_backfill_scheduler_reason_next_steps_are_stable() {
        for (reason, expected) in [
            (
                SemanticBackfillSchedulerReason::IdleBudgetAvailable,
                "background semantic backfill is within idle budgets",
            ),
            (
                SemanticBackfillSchedulerReason::OperatorDisabled,
                "background semantic backfill is disabled by CASS_SEMANTIC_BACKFILL_DISABLE",
            ),
            (
                SemanticBackfillSchedulerReason::PolicyDisabled,
                "semantic policy disables background semantic backfill",
            ),
            (
                SemanticBackfillSchedulerReason::ForegroundPressure,
                "foreground pressure is present; retry after the idle delay",
            ),
            (
                SemanticBackfillSchedulerReason::LexicalRepairActive,
                "lexical repair is active; semantic backfill is yielding",
            ),
            (
                SemanticBackfillSchedulerReason::CapacityBelowFloor,
                "machine responsiveness capacity is below the semantic backfill floor",
            ),
            (
                SemanticBackfillSchedulerReason::ThreadBudgetZero,
                "semantic backfill thread budget is zero",
            ),
            (
                SemanticBackfillSchedulerReason::BatchBudgetZero,
                "semantic backfill batch budget is zero",
            ),
        ] {
            assert_eq!(reason.next_step(), expected, "{reason:?}");
        }
    }

    #[test]
    fn semantic_backfill_scheduler_yields_to_foreground_and_lexical_pressure() {
        let policy = SemanticPolicy::compiled_defaults();
        let foreground = SemanticBackfillSchedulerSignals {
            foreground_pressure: true,
            ..default_scheduler_signals()
        };
        let foreground_decision =
            semantic_backfill_scheduler_decision_for_capacity(&policy, 64, &foreground, 100);
        assert!(!foreground_decision.should_run());
        assert_eq!(
            foreground_decision.state,
            SemanticBackfillSchedulerState::Paused
        );
        assert_eq!(
            foreground_decision.reason,
            SemanticBackfillSchedulerReason::ForegroundPressure
        );
        assert_eq!(
            foreground_decision.next_eligible_after_ms,
            policy.idle_delay_seconds * 1000
        );

        let lexical_repair = SemanticBackfillSchedulerSignals {
            lexical_repair_active: true,
            ..default_scheduler_signals()
        };
        let lexical_decision =
            semantic_backfill_scheduler_decision_for_capacity(&policy, 64, &lexical_repair, 100);
        assert!(!lexical_decision.should_run());
        assert_eq!(
            lexical_decision.state,
            SemanticBackfillSchedulerState::Paused
        );
        assert_eq!(
            lexical_decision.reason,
            SemanticBackfillSchedulerReason::LexicalRepairActive
        );
    }

    #[test]
    fn semantic_backfill_scheduler_honors_policy_disable_and_force_override() {
        let mut policy = SemanticPolicy::compiled_defaults();
        policy.mode = crate::search::policy::SemanticMode::LexicalOnly;

        let disabled = semantic_backfill_scheduler_decision_for_capacity(
            &policy,
            64,
            &default_scheduler_signals(),
            100,
        );
        assert!(!disabled.should_run());
        assert_eq!(disabled.state, SemanticBackfillSchedulerState::Disabled);
        assert_eq!(
            disabled.reason,
            SemanticBackfillSchedulerReason::PolicyDisabled
        );

        let forced = SemanticBackfillSchedulerSignals {
            force: true,
            ..default_scheduler_signals()
        };
        let forced_decision =
            semantic_backfill_scheduler_decision_for_capacity(&policy, 64, &forced, 100);
        assert!(forced_decision.should_run());
        assert_eq!(
            forced_decision.reason,
            SemanticBackfillSchedulerReason::IdleBudgetAvailable
        );
        assert!(forced_decision.forced);
    }

    #[test]
    fn test_batch_embedding() {
        let indexer = SemanticIndexer::new("hash", None).unwrap();
        let messages = vec![
            EmbeddingInput::new(1, "Hello world"),
            EmbeddingInput::new(2, "Goodbye world"),
        ];

        let embeddings = indexer.embed_messages(&messages).unwrap();

        assert_eq!(embeddings.len(), 2);
        assert_eq!(embeddings[0].message_id, 1);
        assert_eq!(embeddings[1].message_id, 2);
        assert_eq!(embeddings[0].embedding.len(), indexer.embedder_dimension());
    }

    #[test]
    fn embedding_validation_rejects_non_finite_and_wrong_dimension() -> Result<()> {
        for (vector, expected_message) in [
            (vec![f32::NAN; 384], "non-finite"),
            (vec![f32::INFINITY; 384], "non-finite"),
            (vec![0.0; 383], "dimension mismatch"),
        ] {
            let Err(error) = validate_embedding_vector(&vector, 384, 7) else {
                bail!("invalid vector unexpectedly passed validation");
            };
            if !error.to_string().contains(expected_message) {
                bail!("unexpected validation error: {error:#}");
            }
        }
        Ok(())
    }

    #[test]
    fn append_rejects_legacy_revision_and_invalid_new_vectors_without_mutation() -> Result<()> {
        let indexer = SemanticIndexer::new("hash", None)?;
        let tmp = tempdir()?;
        let index_path = vector_index_path(tmp.path(), indexer.embedder_id());
        let Some(index_parent) = index_path.parent() else {
            bail!("vector index path has no parent");
        };
        fs::create_dir_all(index_parent)?;

        let mut base_vectors =
            indexer.embed_messages(&[EmbeddingInput::new(1, "legacy vector")])?;
        let Some(base) = base_vectors.pop() else {
            bail!("embedding produced no vector");
        };
        let mut writer = FsVectorIndex::create_with_revision(
            &index_path,
            indexer.embedder_id(),
            "1.0",
            indexer.embedder_dimension(),
            FsQuantization::F16,
        )?;
        writer
            .write_record(&semantic_doc_id_for_embedded(&base), &base.embedding)
            .map_err(|error| anyhow::anyhow!(error))?;
        writer.finish().map_err(|error| anyhow::anyhow!(error))?;

        let candidate = indexer.embed_messages(&[EmbeddingInput::new(2, "current vector")])?;
        let Err(error) = indexer.append_to_index(candidate, tmp.path()) else {
            bail!("legacy revision was accepted");
        };
        if !error.to_string().contains("revision 1.0") {
            bail!("unexpected legacy-revision error: {error:#}");
        }
        let unchanged = FsVectorIndex::open(&index_path).map_err(|error| anyhow::anyhow!(error))?;
        if unchanged.record_count() != 1 || unchanged.wal_record_count() != 0 {
            bail!("legacy append mutated the index");
        }
        drop(unchanged);

        let mut current_writer = FsVectorIndex::create_with_revision(
            &index_path,
            indexer.embedder_id(),
            indexer.vector_space_revision()?,
            indexer.embedder_dimension(),
            FsQuantization::F16,
        )?;
        current_writer
            .write_record(&semantic_doc_id_for_embedded(&base), &base.embedding)
            .map_err(|error| anyhow::anyhow!(error))?;
        current_writer
            .finish()
            .map_err(|error| anyhow::anyhow!(error))?;

        let mut non_finite_vectors =
            indexer.embed_messages(&[EmbeddingInput::new(3, "invalid append")])?;
        let Some(mut non_finite) = non_finite_vectors.pop() else {
            bail!("embedding produced no vector");
        };
        non_finite.embedding.fill(f32::NAN);
        let Err(error) = indexer.append_to_index([non_finite], tmp.path()) else {
            bail!("non-finite append was accepted");
        };
        if !error.to_string().contains("non-finite") {
            bail!("unexpected non-finite error: {error:#}");
        }

        let mut wrong_dimension_vectors =
            indexer.embed_messages(&[EmbeddingInput::new(4, "wrong dimension")])?;
        let Some(mut wrong_dimension) = wrong_dimension_vectors.pop() else {
            bail!("embedding produced no vector");
        };
        wrong_dimension.embedding.pop();
        let Err(error) = indexer.append_to_index([wrong_dimension], tmp.path()) else {
            bail!("wrong-dimension append was accepted");
        };
        if !error.to_string().contains("dimension mismatch") {
            bail!("unexpected dimension error: {error:#}");
        }

        let unchanged = FsVectorIndex::open(&index_path).map_err(|error| anyhow::anyhow!(error))?;
        if unchanged.record_count() != 1 || unchanged.wal_record_count() != 0 {
            bail!("invalid append mutated the current index");
        }
        Ok(())
    }

    #[test]
    fn issue_342_direct_semantic_progress_callbacks_reach_exact_totals() {
        let indexer = SemanticIndexer::new("hash", None).unwrap();
        let messages = vec![
            EmbeddingInput::new(1, "Hello world"),
            EmbeddingInput::new(2, "Goodbye world"),
        ];
        let mut embedding_progress = Vec::new();
        let embeddings = indexer
            .embed_messages_with_progress(&messages, |current, total| {
                embedding_progress.push((current, total));
            })
            .unwrap();
        assert_eq!(embedding_progress.last(), Some(&(2, 2)));

        let tmp = tempdir().unwrap();
        let mut vector_progress = Vec::new();
        let index = indexer
            .build_and_save_index_with_progress(embeddings, tmp.path(), |current| {
                vector_progress.push(current);
            })
            .unwrap();
        assert_eq!(vector_progress, vec![1, 2]);
        assert_eq!(index.record_count(), 2);
    }

    #[test]
    fn test_progress_indicator() {
        let indexer = SemanticIndexer::new("hash", None).unwrap();
        let messages: Vec<_> = (0..1000)
            .map(|i| EmbeddingInput::new(i as u64, format!("Message {}", i)))
            .collect();

        let embeddings = indexer.embed_messages(&messages).unwrap();
        assert_eq!(embeddings.len(), messages.len());
    }

    #[test]
    fn test_build_and_save_index() {
        let indexer = SemanticIndexer::new("hash", None).unwrap();
        let messages = vec![
            EmbeddingInput::new(1, "Hello world"),
            EmbeddingInput::new(2, "Goodbye world"),
        ];

        let embeddings = indexer.embed_messages(&messages).unwrap();
        let tmp = tempdir().unwrap();
        let index = indexer
            .build_and_save_index(embeddings, tmp.path())
            .unwrap();
        assert_eq!(index.embedder_id(), indexer.embedder_id());
        assert_eq!(index.dimension(), indexer.embedder_dimension());
        assert_eq!(index.record_count(), 2);
    }

    #[test]
    fn semantic_reconciliation_rejects_invalid_replacement_without_mutating_live_fsvi_or_wal() {
        let indexer = SemanticIndexer::new("hash", None).unwrap();
        let tmp = tempdir().unwrap();
        let base_inputs: Vec<_> = (1..=20)
            .map(|message_id| {
                EmbeddingInput::new(
                    message_id,
                    format!("semantic reconciliation base message {message_id}"),
                )
            })
            .collect();
        let base_embeddings = indexer.embed_messages(&base_inputs).unwrap();
        drop(
            indexer
                .build_and_save_index(base_embeddings, tmp.path())
                .unwrap(),
        );

        let wal_input = EmbeddingInput::new(21, "semantic reconciliation pending WAL message");
        let wal_embeddings = indexer
            .embed_messages(std::slice::from_ref(&wal_input))
            .unwrap();
        assert_eq!(
            indexer.append_to_index(wal_embeddings, tmp.path()).unwrap(),
            1
        );

        let index_path = vector_index_path(tmp.path(), indexer.embedder_id());
        let wal_path = fsvi_wal_path_for(&index_path);
        let live = FsVectorIndex::open(&index_path).unwrap();
        assert_eq!(live.record_count(), 20);
        assert_eq!(
            live.wal_record_count(),
            1,
            "the fixture must exercise a real uncompacted WAL"
        );
        drop(live);
        let main_before = fs::read(&index_path).unwrap();
        let wal_before = fs::read(&wal_path).unwrap();

        let replacement_input =
            EmbeddingInput::new(22, "semantic reconciliation invalid replacement");
        let mut invalid_replacement = indexer
            .embed_messages(std::slice::from_ref(&replacement_input))
            .unwrap()
            .pop()
            .unwrap();
        invalid_replacement.embedding.pop();
        let current_doc_ids: HashSet<_> = base_inputs
            .iter()
            .chain([&wal_input, &replacement_input])
            .filter_map(semantic_doc_id_for_input)
            .collect();

        let err = indexer
            .reconcile_index_with_canonical_documents(
                vec![invalid_replacement],
                tmp.path(),
                TierKind::Fast,
                "content-v1:22:22:22",
                &current_doc_ids,
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("embedding dimension mismatch"),
            "unexpected reconciliation error: {err:#}"
        );
        assert_eq!(
            fs::read(&index_path).unwrap(),
            main_before,
            "invalid replacements must not rewrite the published FSVI"
        );
        assert_eq!(
            fs::read(&wal_path).unwrap(),
            wal_before,
            "invalid replacements must not compact or rewrite the published WAL"
        );
        let live_after = FsVectorIndex::open(&index_path).unwrap();
        assert_eq!(live_after.record_count(), 20);
        assert_eq!(live_after.wal_record_count(), 1);
    }

    #[test]
    fn semantic_reconciliation_publishes_wal_entries_without_replaying_stale_sidecar() {
        let indexer = SemanticIndexer::new("hash", None).unwrap();
        let tmp = tempdir().unwrap();
        let base_inputs: Vec<_> = (1..=20)
            .map(|message_id| {
                EmbeddingInput::new(
                    message_id,
                    format!("semantic reconciliation base message {message_id}"),
                )
            })
            .collect();
        let base_embeddings = indexer.embed_messages(&base_inputs).unwrap();
        drop(
            indexer
                .build_and_save_index(base_embeddings, tmp.path())
                .unwrap(),
        );

        let wal_input = EmbeddingInput::new(21, "semantic reconciliation pending WAL message");
        let wal_embeddings = indexer
            .embed_messages(std::slice::from_ref(&wal_input))
            .unwrap();
        assert_eq!(
            indexer
                .append_to_index(wal_embeddings.clone(), tmp.path())
                .unwrap(),
            1
        );

        let index_path = vector_index_path(tmp.path(), indexer.embedder_id());
        let wal_path = fsvi_wal_path_for(&index_path);
        let before = FsVectorIndex::open(&index_path).unwrap();
        assert_eq!(before.metadata().compaction_gen, 1);
        assert_eq!(before.wal_record_count(), 1);
        assert!(wal_path.exists());
        drop(before);

        let current_doc_ids: HashSet<_> = base_inputs
            .iter()
            .chain([&wal_input])
            .filter_map(semantic_doc_id_for_input)
            .collect();
        let published = indexer
            .reconcile_index_with_canonical_documents(
                wal_embeddings,
                tmp.path(),
                TierKind::Fast,
                "content-v1:21:21:21",
                &current_doc_ids,
            )
            .unwrap();

        assert_eq!(published.record_count(), 21);
        assert_eq!(published.wal_record_count(), 0);
        assert_eq!(published.tombstone_count(), 0);
        assert!(
            !wal_path.exists(),
            "opening the published generation must discard the old live WAL"
        );
        let published_doc_ids: HashSet<_> = (0..published.record_count())
            .map(|record_index| published.doc_id_at(record_index).unwrap().to_owned())
            .collect();
        assert_eq!(published_doc_ids, current_doc_ids);
    }

    #[test]
    fn semantic_reconciliation_replaces_duplicates_and_tombstones_in_private_candidate() {
        let indexer = SemanticIndexer::new("hash", None).unwrap();
        let tmp = tempdir().unwrap();
        let inputs = [
            EmbeddingInput::new(1, "semantic reconciliation duplicated message"),
            EmbeddingInput::new(2, "semantic reconciliation tombstoned message"),
        ];
        let embeddings = indexer.embed_messages(&inputs).unwrap();
        let doc_ids = inputs
            .iter()
            .filter_map(semantic_doc_id_for_input)
            .collect::<Vec<_>>();
        let index_path = vector_index_path(tmp.path(), indexer.embedder_id());
        fs::create_dir_all(index_path.parent().unwrap()).unwrap();
        let mut writer = FsVectorIndex::create_with_revision(
            &index_path,
            indexer.embedder_id(),
            HASH_VECTOR_SPACE_REVISION,
            indexer.embedder_dimension(),
            FsQuantization::F16,
        )
        .unwrap();
        writer
            .write_record(&doc_ids[0], &embeddings[0].embedding)
            .unwrap();
        writer
            .write_record(&doc_ids[0], &embeddings[0].embedding)
            .unwrap();
        writer
            .write_record(&doc_ids[1], &embeddings[1].embedding)
            .unwrap();
        writer.finish().unwrap();
        let mut live = FsVectorIndex::open(&index_path).unwrap();
        assert!(live.soft_delete(&doc_ids[1]).unwrap());
        assert_eq!(live.record_count(), 3);
        assert_eq!(live.tombstone_count(), 1);
        drop(live);

        let current_doc_ids = doc_ids.into_iter().collect::<HashSet<_>>();
        let published = indexer
            .reconcile_index_with_canonical_documents(
                embeddings,
                tmp.path(),
                TierKind::Fast,
                "content-v1:2:2:2",
                &current_doc_ids,
            )
            .unwrap();

        assert_eq!(published.record_count(), 2);
        assert_eq!(published.wal_record_count(), 0);
        assert_eq!(published.tombstone_count(), 0);
        let published_doc_ids = (0..published.record_count())
            .map(|record_index| published.doc_id_at(record_index).unwrap().to_owned())
            .collect::<HashSet<_>>();
        assert_eq!(published_doc_ids, current_doc_ids);
    }

    #[test]
    fn sharded_index_build_writes_sidecar_without_runtime_publish() {
        let indexer = SemanticIndexer::new("hash", None).unwrap();
        let messages: Vec<_> = (0..5)
            .map(|idx| EmbeddingInput::new(idx, format!("semantic shard message {idx}")))
            .collect();
        let embeddings = indexer.embed_messages(&messages).unwrap();
        let tmp = tempdir().unwrap();

        let outcome = indexer
            .build_and_save_index_shards(
                embeddings,
                tmp.path(),
                SemanticShardBuildPlan {
                    tier: TierKind::Fast,
                    db_fingerprint: "db-fp-sharded-build".to_string(),
                    model_revision: "hash".to_string(),
                    total_conversations: 5,
                    max_records_per_shard: 2,
                    build_ann: false,
                },
            )
            .unwrap();

        assert_eq!(outcome.shard_count, 3);
        assert_eq!(outcome.doc_count, 5);
        assert_eq!(outcome.total_conversations, 5);
        assert!(outcome.complete);
        assert_eq!(outcome.index_paths.len(), 3);
        for path in &outcome.index_paths {
            let shard = FsVectorIndex::open(path).unwrap();
            assert_eq!(shard.embedder_id(), indexer.embedder_id());
            assert!(shard.record_count() > 0);
        }

        let shards = SemanticShardManifest::load(tmp.path()).unwrap().unwrap();
        let summary = shards.summary(TierKind::Fast, indexer.embedder_id(), "db-fp-sharded-build");
        assert!(summary.complete);
        assert_eq!(summary.ready_shards, 3);
        assert_eq!(summary.ann_ready_shards, 0);
        assert_eq!(summary.doc_count, 5);
        assert_eq!(summary.total_conversations, 5);

        assert!(
            SemanticManifest::load(tmp.path()).unwrap().is_none(),
            "sidecar shards must not publish the main runtime manifest"
        );
        assert!(!vector_index_path(tmp.path(), indexer.embedder_id()).exists());
    }

    #[test]
    fn sharded_index_build_rejects_zero_sized_shards() {
        let indexer = SemanticIndexer::new("hash", None).unwrap();
        let err = indexer
            .build_and_save_index_shards(
                std::iter::empty(),
                tempdir().unwrap().path(),
                SemanticShardBuildPlan {
                    tier: TierKind::Fast,
                    db_fingerprint: "db-fp-sharded-build".to_string(),
                    model_revision: "hash".to_string(),
                    total_conversations: 0,
                    max_records_per_shard: 0,
                    build_ann: false,
                },
            )
            .unwrap_err();

        assert!(err.to_string().contains("max_records_per_shard > 0"));
    }

    #[test]
    fn sharded_ann_build_records_per_shard_accelerators() {
        let indexer = SemanticIndexer::new("hash", None).unwrap();
        let messages: Vec<_> = (0..8)
            .map(|idx| EmbeddingInput::new(idx, format!("semantic ann shard message {idx}")))
            .collect();
        let embeddings = indexer.embed_messages(&messages).unwrap();
        let tmp = tempdir().unwrap();

        let outcome = indexer
            .build_and_save_index_shards(
                embeddings,
                tmp.path(),
                SemanticShardBuildPlan {
                    tier: TierKind::Fast,
                    db_fingerprint: "db-fp-sharded-ann-build".to_string(),
                    model_revision: "hash".to_string(),
                    total_conversations: 8,
                    max_records_per_shard: 4,
                    build_ann: true,
                },
            )
            .unwrap();

        assert_eq!(outcome.shard_count, 2);
        assert_eq!(outcome.ann_index_paths.len(), 2);
        for path in &outcome.ann_index_paths {
            assert!(path.exists(), "ANN shard missing at {}", path.display());
        }

        let shards = SemanticShardManifest::load(tmp.path()).unwrap().unwrap();
        let summary = shards.summary(
            TierKind::Fast,
            indexer.embedder_id(),
            "db-fp-sharded-ann-build",
        );
        assert!(summary.complete);
        assert_eq!(summary.ann_ready_shards, 2);
        assert!(summary.ann_size_bytes > 0);
        assert!(
            shards
                .shards
                .iter()
                .all(|record| record.ann_index_path.is_some() && record.ann_ready)
        );
    }

    /// Golden-output regression: any change to the embedding prep pipeline,
    /// the canonicalizer, the hash embedder's deterministic projection, or
    /// the ordering semantics of `embed_messages` must not silently mutate
    /// the bytes we write to the vector index. This digest is derived from a
    /// frozen 64-message corpus processed through the hash embedder; a
    /// mismatch means one of those contracts moved.
    #[test]
    fn embed_messages_golden_digest_hash_embedder() {
        use ring::digest::{Context, SHA256};

        let corpus: Vec<EmbeddingInput> = (0..64)
            .map(|i| {
                let body = match i % 5 {
                    0 => format!("plain text message number {i}"),
                    1 => format!("**bold** line {i} with _emphasis_"),
                    2 => format!("```rust\nfn f_{i}() {{ println!(\"{i}\"); }}\n```"),
                    3 => format!("   whitespace {i}   "),
                    _ => format!("unicode \u{00E9}\u{0301} + emoji \u{1F600} {i}"),
                };
                EmbeddingInput::new(i as u64, body)
            })
            .collect();

        let indexer = SemanticIndexer::new("hash", None)
            .unwrap()
            .with_batch_size(16)
            .unwrap();
        let embeddings = indexer.embed_messages(&corpus).unwrap();

        // Digest over (message_id, content_hash, embedding f32 bytes) for every
        // embedded message, in the order emitted. Preserves order + content +
        // numeric equality without having to compare raw floats directly.
        let mut ctx = Context::new(&SHA256);
        for em in &embeddings {
            ctx.update(&em.message_id.to_le_bytes());
            ctx.update(&em.content_hash);
            for v in &em.embedding {
                ctx.update(&v.to_le_bytes());
            }
        }
        let digest = hex::encode(ctx.finish().as_ref());

        // Captured 2026-04-21 against a freshly built hash embedder, batch
        // size 16, the frozen 64-message corpus above. Stable so long as
        // the prep pipeline, canonicalizer, and HashEmbedder::embed
        // implementation are all byte-preserving. If you intentionally
        // changed any of those, update this value AND record the reason
        // in the commit message.
        const EXPECTED: &str = "22d9ae7076925a4b70a194b0f519dfb1d465cc757368c296ef24055a02038c2c";
        assert_eq!(
            digest, EXPECTED,
            "embed_messages golden digest drifted; if this was intentional, \
             update EXPECTED in this test and record the reason in the commit message"
        );
    }

    #[test]
    fn parallel_prep_matches_serial_prep_bitwise() {
        // Mix of short, long, empty, markdown, code-block, and unicode inputs
        // to make sure the canonicalizer is exercised across all of its paths.
        let inputs: Vec<EmbeddingInput> = (0..500)
            .map(|i| {
                let text = match i % 7 {
                    0 => format!("Plain message number {i} with some ordinary words."),
                    1 => format!("**Bold** and _italic_ markdown line {i}"),
                    2 => format!(
                        "```rust\nfn example_{i}() {{\n    println!(\"code block {i}\");\n}}\n```\nfollow-up text"
                    ),
                    3 => String::new(), // empty — should be filtered
                    4 => format!("   whitespace   galore   {i}   "),
                    5 => format!("Unicode \u{00E9}\u{0301} (combining accent) and emoji \u{1F600} line {i}"),
                    _ => format!(
                        "Mixed line {i}: `inline_code`, [link](http://x), {{braces}}, and \u{201C}curly quotes\u{201D}."
                    ),
                };
                EmbeddingInput::new(i as u64, text)
            })
            .collect();

        let serial = prepare_window(&inputs, true);
        let parallel = prepare_window(&inputs, false);

        assert_eq!(
            serial.len(),
            parallel.len(),
            "serial and parallel prep should skip the same number of empty canonicals"
        );

        for (s, p) in serial.iter().zip(parallel.iter()) {
            assert_eq!(
                s.msg.message_id, p.msg.message_id,
                "ordering must be preserved between serial and parallel prep"
            );
            assert_eq!(
                s.canonical, p.canonical,
                "canonical form diverged between serial and parallel prep"
            );
            assert_eq!(
                s.hash, p.hash,
                "content hash diverged between serial and parallel prep"
            );
        }
    }

    #[test]
    fn parallel_prep_filters_empty_canonicals() {
        let inputs = vec![
            EmbeddingInput::new(1, "valid content"),
            EmbeddingInput::new(2, ""),
            EmbeddingInput::new(3, "   \n\n   \t  "),
            EmbeddingInput::new(4, "more valid content"),
        ];

        let prepared = prepare_window(&inputs, false);
        let ids: Vec<u64> = prepared.iter().map(|p| p.msg.message_id).collect();

        assert!(ids.contains(&1));
        assert!(ids.contains(&4));
        // ids 2 and 3 should be dropped because their canonicals are empty.
        assert!(!ids.contains(&2));
        assert!(!ids.contains(&3));
    }

    #[test]
    fn memoized_serial_prep_matches_stateless_prepare_window() {
        let inputs = vec![
            EmbeddingInput::new(1, "repeat me exactly"),
            EmbeddingInput::new(2, "repeat me exactly"),
            EmbeddingInput::new(3, "unique payload"),
            EmbeddingInput::new(4, ""),
            EmbeddingInput::new(5, "repeat me exactly"),
        ];

        let baseline = prepare_window(&inputs, true);
        let mut cache = ContentAddressedMemoCache::with_capacity(16);
        let memoized = prepare_window_with_memo(&inputs, &mut cache);

        assert_eq!(baseline.len(), memoized.len());
        for (plain, cached) in baseline.iter().zip(memoized.iter()) {
            assert_eq!(plain.msg.message_id, cached.msg.message_id);
            assert_eq!(plain.canonical, cached.canonical);
            assert_eq!(plain.hash, cached.hash);
        }
    }

    #[test]
    fn semantic_prep_memo_key_uses_stable_content_hash_bytes() {
        let key = semantic_prep_memo_key("repeat me exactly");
        let expected = content_hash("repeat me exactly");

        assert_eq!(key.content_hash.as_bytes(), expected.as_slice());
        assert_eq!(key.content_hash.as_bytes().len(), expected.len());
        assert_eq!(key.algorithm, SEMANTIC_PREP_MEMO_ALGORITHM);
        assert_eq!(key.algorithm_version, SEMANTIC_PREP_MEMO_VERSION);
    }

    #[test]
    fn memoized_serial_prep_reuses_duplicate_content_across_windows() {
        let inputs = vec![
            EmbeddingInput::new(1, "repeat me exactly"),
            EmbeddingInput::new(2, "repeat me exactly"),
            EmbeddingInput::new(3, "unique payload"),
            EmbeddingInput::new(4, ""),
            EmbeddingInput::new(5, "repeat me exactly"),
        ];

        let mut cache = ContentAddressedMemoCache::with_capacity(16);
        let prepared = prepare_window_with_memo(&inputs, &mut cache);
        let stats = cache.stats().clone();

        assert_eq!(prepared.len(), 4);
        assert_eq!(stats.hits, 2);
        assert_eq!(stats.misses, 3);
        assert_eq!(stats.inserts, 2);
        assert_eq!(stats.live_entries, 2);
    }

    #[test]
    fn packet_embedding_inputs_reuse_memoized_prep_for_duplicate_content() -> Result<()> {
        let temp = tempdir().unwrap();
        let db_path = temp.path().join("agent_search.db");
        let storage = FrankenStorage::open(&db_path)?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;

        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation_with_messages(
                "packet-memo-conv-one",
                vec![
                    Message {
                        id: None,
                        idx: 0,
                        role: MessageRole::User,
                        author: None,
                        created_at: Some(1_700_000_010_100),
                        content: "shared semantic payload".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 1,
                        role: MessageRole::Agent,
                        author: None,
                        created_at: Some(1_700_000_010_200),
                        content: "unique semantic payload one".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                ],
            ),
        )?;
        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation_with_messages(
                "packet-memo-conv-two",
                vec![
                    Message {
                        id: None,
                        idx: 0,
                        role: MessageRole::Tool,
                        author: None,
                        created_at: Some(1_700_000_010_300),
                        content: "shared semantic payload".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 1,
                        role: MessageRole::Agent,
                        author: None,
                        created_at: Some(1_700_000_010_400),
                        content: "unique semantic payload two".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                ],
            ),
        )?;

        let packet_inputs = packet_embedding_inputs_from_storage(&storage)?;
        let mut cache = ContentAddressedMemoCache::with_capacity(16);
        let prepared = prepare_window_with_memo(&packet_inputs, &mut cache);
        let stats = cache.stats().clone();

        assert_eq!(packet_inputs.len(), 4);
        assert_eq!(prepared.len(), 4);
        assert_eq!(
            semantic_prep_memo_key("shared semantic payload")
                .content_hash
                .as_bytes()
                .len(),
            32
        );
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 3);
        assert_eq!(stats.inserts, 3);
        assert_eq!(stats.live_entries, 3);
        Ok(())
    }

    #[test]
    fn backfill_batch_saves_checkpoint_and_staged_index_until_complete() {
        let temp = tempdir().unwrap();
        let mut manifest = SemanticManifest::default();
        let indexer = SemanticIndexer::new("hash", None).unwrap();
        let messages = vec![
            EmbeddingInput::new(10, "first staged semantic message"),
            EmbeddingInput::new(11, "second staged semantic message"),
        ];

        let outcome = indexer
            .run_backfill_batch(
                &messages,
                temp.path(),
                &mut manifest,
                SemanticBackfillBatchPlan {
                    tier: TierKind::Fast,
                    db_fingerprint: "db-fp-backfill-partial".to_string(),
                    model_revision: "hash".to_string(),
                    total_conversations: 2,
                    conversations_in_batch: 1,
                    last_offset: 1,
                    cursor_exhausted: false,
                },
            )
            .unwrap();

        assert!(!outcome.published);
        assert!(outcome.checkpoint_saved);
        assert!(outcome.index_path.exists());
        assert!(!vector_index_path(temp.path(), indexer.embedder_id()).exists());
        let checkpoint = manifest.checkpoint.as_ref().expect("checkpoint");
        assert_eq!(checkpoint.tier, TierKind::Fast);
        assert_eq!(checkpoint.conversations_processed, 1);
        assert_eq!(checkpoint.docs_embedded, 2);
        assert_eq!(manifest.backlog.total_conversations, 2);
        assert!(SemanticManifest::path(temp.path()).exists());
    }

    #[test]
    fn backfill_batch_does_not_publish_until_cursor_exhausted() -> Result<()> {
        let temp = tempdir()?;
        let mut manifest = SemanticManifest::default();
        let indexer = SemanticIndexer::new("hash", None)?;
        let db_fingerprint = "db-fp-backfill-cursor-not-exhausted";

        let first = vec![EmbeddingInput::new(30, "first cursor batch")];
        let first_outcome = indexer.run_backfill_batch(
            &first,
            temp.path(),
            &mut manifest,
            SemanticBackfillBatchPlan {
                tier: TierKind::Fast,
                db_fingerprint: db_fingerprint.to_string(),
                model_revision: "hash".to_string(),
                total_conversations: 2,
                conversations_in_batch: 1,
                last_offset: 1,
                cursor_exhausted: false,
            },
        )?;
        anyhow::ensure!(!first_outcome.published, "first batch must not publish");
        anyhow::ensure!(
            first_outcome.checkpoint_saved,
            "first batch should save a checkpoint"
        );

        let second = vec![EmbeddingInput::new(31, "second cursor batch")];
        let second_outcome = indexer.run_backfill_batch(
            &second,
            temp.path(),
            &mut manifest,
            SemanticBackfillBatchPlan {
                tier: TierKind::Fast,
                db_fingerprint: db_fingerprint.to_string(),
                model_revision: "hash".to_string(),
                total_conversations: 2,
                conversations_in_batch: 1,
                last_offset: 2,
                cursor_exhausted: false,
            },
        )?;

        anyhow::ensure!(
            !second_outcome.published,
            "count-based completion would publish here; cursor state must win"
        );
        anyhow::ensure!(
            second_outcome.checkpoint_saved,
            "second batch should save a checkpoint"
        );
        anyhow::ensure!(
            !vector_index_path(temp.path(), indexer.embedder_id()).exists(),
            "non-exhausted cursor must not publish the final vector index"
        );
        let Some(checkpoint) = manifest.checkpoint.as_ref() else {
            bail!("checkpoint should remain after a non-exhausted cursor");
        };
        anyhow::ensure!(
            checkpoint.conversations_processed == 2,
            "wanted 2 processed conversations, got {}",
            checkpoint.conversations_processed
        );
        anyhow::ensure!(
            checkpoint.total_conversations == 2,
            "checkpoint should preserve the real DB total, got {}",
            checkpoint.total_conversations
        );
        anyhow::ensure!(
            !checkpoint.cursor_exhausted,
            "saved checkpoint should preserve the non-exhausted cursor state"
        );
        anyhow::ensure!(
            !checkpoint.is_complete(),
            "non-exhausted cursor checkpoint must not be complete"
        );
        anyhow::ensure!(
            checkpoint.progress_pct() == 99,
            "non-exhausted cursor checkpoint should report 99% progress, got {}",
            checkpoint.progress_pct()
        );
        anyhow::ensure!(
            second_outcome.conversations_processed == 2,
            "wanted outcome to report 2 processed conversations, got {}",
            second_outcome.conversations_processed
        );
        anyhow::ensure!(
            second_outcome.total_conversations == 2,
            "wanted outcome to preserve total 2, got {}",
            second_outcome.total_conversations
        );
        let progress_pct = second_outcome.progress_pct();
        anyhow::ensure!(
            (progress_pct - 99.0).abs() < f64::EPSILON,
            "non-published outcome should cap progress below 100%, got {}",
            progress_pct
        );
        Ok(())
    }

    #[test]
    fn backfill_batch_resumes_staged_index_and_publishes_manifest_atomically() {
        let temp = tempdir().unwrap();
        let mut manifest = SemanticManifest::default();
        let indexer = SemanticIndexer::new("hash", None).unwrap();
        let db_fingerprint = "db-fp-backfill-complete";
        let staging_path = semantic_staging_index_path(
            temp.path(),
            TierKind::Fast,
            indexer.embedder_id(),
            db_fingerprint,
        );

        let first = vec![EmbeddingInput::new(20, "first resume batch")];
        let first_outcome = indexer
            .run_backfill_batch(
                &first,
                temp.path(),
                &mut manifest,
                SemanticBackfillBatchPlan {
                    tier: TierKind::Fast,
                    db_fingerprint: db_fingerprint.to_string(),
                    model_revision: "hash".to_string(),
                    total_conversations: 2,
                    conversations_in_batch: 1,
                    last_offset: 1,
                    cursor_exhausted: false,
                },
            )
            .unwrap();
        assert_eq!(first_outcome.index_path, staging_path);
        assert!(staging_path.exists());

        let second = vec![EmbeddingInput::new(21, "second resume batch")];
        let second_outcome = indexer
            .run_backfill_batch(
                &second,
                temp.path(),
                &mut manifest,
                SemanticBackfillBatchPlan {
                    tier: TierKind::Fast,
                    db_fingerprint: db_fingerprint.to_string(),
                    model_revision: "hash".to_string(),
                    total_conversations: 2,
                    conversations_in_batch: 1,
                    last_offset: 2,
                    cursor_exhausted: true,
                },
            )
            .unwrap();

        assert!(second_outcome.published);
        assert!(!second_outcome.checkpoint_saved);
        assert!((second_outcome.progress_pct() - 100.0).abs() < f64::EPSILON);
        assert!(!staging_path.exists());
        let final_path = vector_index_path(temp.path(), indexer.embedder_id());
        assert_eq!(second_outcome.index_path, final_path);
        assert!(final_path.exists());
        assert!(manifest.checkpoint.is_none());
        let artifact = manifest.fast_tier.as_ref().expect("published fast tier");
        assert!(artifact.ready);
        assert_eq!(artifact.conversation_count, 2);
        assert_eq!(artifact.doc_count, 2);
        assert_eq!(manifest.backlog.fast_tier_processed, 2);

        let loaded = SemanticManifest::load(temp.path()).unwrap().unwrap();
        assert!(loaded.checkpoint.is_none());
        assert!(loaded.fast_tier.as_ref().is_some_and(|record| record.ready));
    }

    #[test]
    fn backfill_publish_compacts_resumed_wal_before_rename() {
        let temp = tempdir().unwrap();
        let mut manifest = SemanticManifest::default();
        let indexer = SemanticIndexer::new("hash", None).unwrap();
        let db_fingerprint = "db-fp-backfill-small-resume";
        let first: Vec<EmbeddingInput> = (0..20)
            .map(|idx| EmbeddingInput::new(100 + idx, format!("first batch message {idx}")))
            .collect();

        let first_outcome = indexer
            .run_backfill_batch(
                &first,
                temp.path(),
                &mut manifest,
                SemanticBackfillBatchPlan {
                    tier: TierKind::Fast,
                    db_fingerprint: db_fingerprint.to_string(),
                    model_revision: "hash".to_string(),
                    total_conversations: 2,
                    conversations_in_batch: 1,
                    last_offset: 1,
                    cursor_exhausted: false,
                },
            )
            .unwrap();
        assert!(first_outcome.checkpoint_saved);

        let second = vec![EmbeddingInput::new(200, "small final resume batch")];
        let second_outcome = indexer
            .run_backfill_batch(
                &second,
                temp.path(),
                &mut manifest,
                SemanticBackfillBatchPlan {
                    tier: TierKind::Fast,
                    db_fingerprint: db_fingerprint.to_string(),
                    model_revision: "hash".to_string(),
                    total_conversations: 2,
                    conversations_in_batch: 1,
                    last_offset: 2,
                    cursor_exhausted: true,
                },
            )
            .unwrap();

        assert!(second_outcome.published);
        let final_path = vector_index_path(temp.path(), indexer.embedder_id());
        let mut final_wal_path = final_path.as_os_str().to_os_string();
        final_wal_path.push(".wal");
        assert!(!PathBuf::from(final_wal_path).exists());

        let published_index = FsVectorIndex::open(&final_path).unwrap();
        assert_eq!(published_index.record_count(), 21);
        let artifact = manifest.fast_tier.as_ref().expect("published fast tier");
        assert_eq!(artifact.doc_count, 21);
        assert_eq!(artifact.conversation_count, 2);
    }

    #[test]
    fn backfill_from_storage_fetches_canonical_batches_and_resumes() -> Result<()> {
        let temp = tempdir().unwrap();
        let db_path = temp.path().join("agent_search.db");
        let storage = FrankenStorage::open(&db_path)?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation("first", "first canonical semantic message"),
        )?;
        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation("second", "second canonical semantic message"),
        )?;

        let mut manifest = SemanticManifest::default();
        let indexer = SemanticIndexer::new("hash", None)?;

        let first = indexer.run_backfill_from_storage(
            &storage,
            temp.path(),
            &mut manifest,
            SemanticBackfillStoragePlan {
                tier: TierKind::Fast,
                db_fingerprint: "canonical-db-fp".to_string(),
                model_revision: "hash".to_string(),
                max_conversations: 1,
            },
        )?;
        assert!(!first.published);
        assert!(first.checkpoint_saved);
        assert_eq!(first.conversations_processed, 1);
        assert_eq!(first.total_conversations, 2);
        assert_eq!(first.embedded_docs, 1);
        assert!(first.last_offset > 0);

        let second = indexer.run_backfill_from_storage(
            &storage,
            temp.path(),
            &mut manifest,
            SemanticBackfillStoragePlan {
                tier: TierKind::Fast,
                db_fingerprint: "canonical-db-fp".to_string(),
                model_revision: "hash".to_string(),
                max_conversations: 1,
            },
        )?;
        assert!(second.published);
        assert!(!second.checkpoint_saved);
        assert_eq!(second.conversations_processed, 2);
        assert_eq!(second.embedded_docs, 1);
        assert!(manifest.checkpoint.is_none());
        assert_eq!(
            manifest.fast_tier.as_ref().map(|record| record.doc_count),
            Some(2)
        );
        Ok(())
    }

    #[test]
    fn gh458_backfill_reuses_vectors_across_ingest_and_prior_conversation_append() -> Result<()> {
        let temp = tempdir()?;
        let storage = FrankenStorage::open(&temp.path().join("agent_search.db"))?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let mut first_conversation = test_conversation("first", "retained original turn");
        for conversation in [
            first_conversation.clone(),
            test_conversation("second", "second unprocessed conversation"),
            test_conversation("third", "third unprocessed conversation"),
        ] {
            storage.insert_conversation_tree(agent_id, None, &conversation)?;
        }
        let indexer = SemanticIndexer::new("hash", None)?;
        let mut manifest = SemanticManifest::default();
        let run = |manifest: &mut SemanticManifest| {
            indexer.run_backfill_from_storage_with_caps_and_sink(
                &storage,
                temp.path(),
                manifest,
                SemanticBackfillStoragePlan {
                    tier: TierKind::Fast,
                    db_fingerprint: crate::indexer::lexical_storage_fingerprint_for_storage(
                        &storage,
                    )?,
                    model_revision: "hash".into(),
                    max_conversations: 1,
                },
                SemanticCheckpointCaps {
                    max_messages: 1,
                    max_bytes: 256,
                },
                &SemanticProgressSink::disabled(),
            )
        };
        let first = run(&mut manifest)?;
        assert!(first.checkpoint_saved);
        assert_eq!(first.embedded_docs, 1);
        let first_index = FsVectorIndex::open(&first.index_path)?;
        let retained_id = first_index.doc_id_at(0)?.to_owned();
        let retained_vector = first_index.vector_at_f32(0)?;
        drop(first_index);

        let mut appended = first_conversation.messages[0].clone();
        appended.idx = 1;
        appended.content = "new tail in already processed conversation".into();
        first_conversation.messages.push(appended);
        storage.insert_conversation_tree(agent_id, None, &first_conversation)?;
        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation("fourth", "newly ingested conversation"),
        )?;
        let second = run(&mut manifest)?;
        assert!(!second.published);
        assert_eq!(
            second.embedded_docs, 1,
            "covered prefix must not spend the cap"
        );
        assert_eq!(manifest.checkpoint.as_ref().unwrap().docs_embedded, 2);
        assert_ne!(first.index_path, second.index_path);
        let third = run(&mut manifest)?;
        let fourth = run(&mut manifest)?;
        let fifth = run(&mut manifest)?;
        assert_eq!(
            [
                third.embedded_docs,
                fourth.embedded_docs,
                fifth.embedded_docs
            ],
            [1, 1, 1]
        );
        assert!(!third.published && !fourth.published && fifth.published);
        let published = FsVectorIndex::open(&fifth.index_path)?;
        let expected: HashSet<String> = packet_embedding_inputs_from_storage(&storage)?
            .iter()
            .filter_map(semantic_doc_id_for_input)
            .collect();
        let mut actual = HashSet::new();
        for record in 0..published.record_count() {
            let id = published.doc_id_at(record)?;
            actual.insert(id.to_owned());
            if id == retained_id {
                assert_eq!(published.vector_at_f32(record)?, retained_vector);
            }
        }
        assert!(actual.contains(&retained_id));
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 5);
        drop(published);
        let unchanged = run(&mut manifest)?;
        assert!(unchanged.published);
        assert_eq!(unchanged.embedded_docs, 0);
        Ok(())
    }

    #[test]
    fn gh458_contract_replacement_checkpoints_without_revoking_published_generation() -> Result<()>
    {
        let temp = tempdir()?;
        let storage = FrankenStorage::open(&temp.path().join("agent_search.db"))?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        for (name, text) in [
            ("first", "first retained-contract message"),
            ("second", "second retained-contract message"),
        ] {
            storage.insert_conversation_tree(agent_id, None, &test_conversation(name, text))?;
        }

        let indexer = SemanticIndexer::new("hash", None)?;
        let db_fingerprint = crate::indexer::lexical_storage_fingerprint_for_storage(&storage)?;
        let final_path = vector_index_path(temp.path(), indexer.embedder_id());
        fs::create_dir_all(
            final_path
                .parent()
                .context("semantic index has no parent")?,
        )?;
        let published_bytes = b"retained published generation sentinel";
        fs::write(&final_path, published_bytes)?;

        let mut manifest = SemanticManifest::default();
        manifest.publish_artifact(ArtifactRecord {
            tier: TierKind::Fast,
            embedder_id: indexer.embedder_id().to_owned(),
            model_revision: "hash".into(),
            schema_version: SEMANTIC_SCHEMA_VERSION,
            chunking_version: CHUNKING_STRATEGY_VERSION.wrapping_add(1),
            dimension: indexer.embedder_dimension(),
            doc_count: 2,
            conversation_count: 2,
            db_fingerprint: db_fingerprint.clone(),
            index_path: final_path
                .strip_prefix(temp.path())?
                .to_string_lossy()
                .into_owned(),
            size_bytes: u64::try_from(published_bytes.len())?,
            started_at_ms: 10,
            completed_at_ms: 20,
            ready: true,
        });
        manifest.publish_hnsw(crate::search::semantic_manifest::HnswRecord {
            base_tier: TierKind::Fast,
            embedder_id: indexer.embedder_id().to_owned(),
            ef_search: 64,
            index_path: "vector_index/retained-hnsw.chsw".into(),
            size_bytes: 17,
            built_at_ms: 30,
            ready: true,
        });
        manifest.save(temp.path())?;
        let published = manifest.fast_tier.clone();
        let ann = manifest.hnsw.clone();

        let run = |manifest: &mut SemanticManifest, max_conversations| {
            indexer.run_backfill_from_storage(
                &storage,
                temp.path(),
                manifest,
                SemanticBackfillStoragePlan {
                    tier: TierKind::Fast,
                    db_fingerprint: db_fingerprint.clone(),
                    model_revision: "hash".into(),
                    max_conversations,
                },
            )
        };

        let checkpointed = run(&mut manifest, 1)?;
        assert!(!checkpointed.published);
        assert!(checkpointed.checkpoint_saved);
        assert_eq!(manifest.fast_tier, published);
        assert_eq!(manifest.hnsw, ann);
        assert_eq!(fs::read(&final_path)?, published_bytes);
        let checkpoint = manifest
            .checkpoint
            .as_ref()
            .context("replacement checkpoint missing")?;
        assert_eq!(checkpoint.chunking_version, CHUNKING_STRATEGY_VERSION);

        let loaded = SemanticManifest::load(temp.path())?.context("saved manifest missing")?;
        assert_eq!(loaded.fast_tier, published);
        assert_eq!(loaded.hnsw, ann);
        assert!(loaded.checkpoint.is_some());

        let completed = run(&mut manifest, 16)?;
        assert!(completed.published);
        assert!(!completed.checkpoint_saved);
        assert!(manifest.checkpoint.is_none());
        let replacement = manifest
            .fast_tier
            .as_ref()
            .context("replacement not published")?;
        assert!(replacement.ready);
        assert_eq!(replacement.chunking_version, CHUNKING_STRATEGY_VERSION);
        assert_ne!(manifest.fast_tier, published);
        assert!(manifest.hnsw.as_ref().is_some_and(|record| !record.ready));
        assert_ne!(fs::read(&final_path)?, published_bytes);
        Ok(())
    }

    #[test]
    fn gh458_backfill_reconciles_same_id_edits_deletions_and_filter_identity() -> Result<()> {
        let temp = tempdir()?;
        let storage = FrankenStorage::open(&temp.path().join("agent_search.db"))?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        for (name, text) in [
            ("edited", "old edited text"),
            ("deleted", "removed text"),
            ("identity", "same text with changed identity"),
            ("retained", "unchanged vector"),
        ] {
            storage.insert_conversation_tree(agent_id, None, &test_conversation(name, text))?;
        }
        let indexer = SemanticIndexer::new("hash", None)?;
        let mut manifest = SemanticManifest::default();
        let run = |manifest: &mut SemanticManifest, max_conversations| {
            indexer.run_backfill_from_storage_with_caps_and_sink(
                &storage,
                temp.path(),
                manifest,
                SemanticBackfillStoragePlan {
                    tier: TierKind::Fast,
                    db_fingerprint: crate::indexer::lexical_storage_fingerprint_for_storage(
                        &storage,
                    )?,
                    model_revision: "hash".into(),
                    max_conversations,
                },
                SemanticCheckpointCaps {
                    max_messages: 1,
                    max_bytes: 256,
                },
                &SemanticProgressSink::disabled(),
            )
        };
        for _ in 0..4 {
            run(&mut manifest, 1)?;
        }
        assert!(manifest.checkpoint.is_none());
        let before_fingerprint = manifest.fast_tier.as_ref().unwrap().db_fingerprint.clone();
        let before_ids: HashSet<String> = packet_embedding_inputs_from_storage(&storage)?
            .iter()
            .filter_map(semantic_doc_id_for_input)
            .collect();
        let other_agent = storage.ensure_agent(&Agent {
            id: None,
            slug: "claude_code".into(),
            name: "Claude Code".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        storage.raw().execute(
            "UPDATE messages SET content = 'replacement text at same rowid' WHERE conversation_id = 1",
        )?;
        storage
            .raw()
            .execute("DELETE FROM messages WHERE conversation_id = 2")?;
        storage.raw().execute_compat(
            "UPDATE conversations SET agent_id = ?1 WHERE id = 3",
            &[ParamValue::from(other_agent)],
        )?;
        assert_eq!(
            crate::indexer::lexical_storage_fingerprint_for_storage(&storage)?,
            before_fingerprint,
            "the negative must evade count/max-ID fingerprint detection"
        );
        let changed = run(&mut manifest, 1)?;
        assert!(!changed.published);
        assert_eq!(changed.embedded_docs, 1);
        let done = run(&mut manifest, 1)?;
        assert!(done.published);
        assert_eq!(done.embedded_docs, 1);
        let mut expected = HashSet::new();
        // The deleted conversation deliberately retains stale append metadata.
        for id in [1, 3, 4] {
            let (inputs, _) =
                packet_embedding_inputs_from_selected_canonical_messages(&storage, &[id], |_| {
                    true
                })?;
            expected.extend(inputs.iter().filter_map(semantic_doc_id_for_input));
        }
        let published = FsVectorIndex::open(&done.index_path)?;
        let actual: HashSet<String> = (0..published.record_count())
            .map(|record| published.doc_id_at(record).map(str::to_owned))
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 3);
        assert_eq!(
            actual.intersection(&before_ids).count(),
            1,
            "only the unchanged content and filter identity may survive"
        );
        Ok(())
    }

    #[test]
    fn gh458_legacy_reconcile_revokes_live_and_shard_readiness_until_complete() -> Result<()> {
        use crate::search::asset_state::{SemanticPreference, semantic_state_from_availability};
        use crate::search::model_manager::SemanticAvailability;

        let temp = tempdir()?;
        let storage = FrankenStorage::open(&temp.path().join("agent_search.db"))?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        for name in ["first", "second", "third", "retained"] {
            storage.insert_conversation_tree(agent_id, None, &test_conversation(name, name))?;
        }
        let fingerprint = crate::indexer::lexical_storage_fingerprint_for_storage(&storage)?;
        let indexer = SemanticIndexer::new("hash", None)?;
        let mut manifest = SemanticManifest::default();
        let mut plan = SemanticBackfillStoragePlan {
            tier: TierKind::Fast,
            db_fingerprint: fingerprint.clone(),
            model_revision: "hash".into(),
            max_conversations: 4,
        };
        let initial = indexer.run_backfill_from_storage(
            &storage,
            temp.path(),
            &mut manifest,
            plan.clone(),
        )?;
        assert!(initial.published);
        // This regression exercises the original strict, uncertified format.
        // A newly completed native backfill now seals a separate served owner;
        // explicitly restore the historical mutable-path ledger for this test.
        let canonical_path = vector_index_path(temp.path(), indexer.embedder_id());
        let mut legacy = manifest.fast_tier.clone().context("initial artifact")?;
        legacy.index_path = canonical_path
            .strip_prefix(temp.path())?
            .to_string_lossy()
            .into_owned();
        manifest.publish_artifact(legacy);
        manifest.save(temp.path())?;
        assert!(!manifest.coverage.contains_key(indexer.embedder_id()));
        indexer.build_and_save_index_shards(
            indexer.embed_messages(&packet_embedding_inputs_from_storage(&storage)?)?,
            temp.path(),
            SemanticShardBuildPlan {
                tier: TierKind::Fast,
                db_fingerprint: fingerprint.clone(),
                model_revision: "hash".into(),
                total_conversations: 4,
                max_records_per_shard: 4,
                build_ann: false,
            },
        )?;
        let state = || {
            semantic_state_from_availability(
                temp.path(),
                &SemanticAvailability::HashFallback,
                SemanticPreference::HashFallback,
                Some(&fingerprint),
            )
        };
        assert!(state().can_search);
        // Clearing only the monolithic flag is insufficient: the complete
        // shard generation really can promote readiness on this fixture.
        manifest.fast_tier.as_mut().unwrap().ready = false;
        manifest.save(temp.path())?;
        assert!(state().can_search);
        assert!(
            indexer
                .reusable_backfill_candidate(temp.path(), &manifest, &plan)
                .is_some(),
            "unready vectors remain useful construction inputs after a crash"
        );
        manifest.fast_tier.as_mut().unwrap().ready = true;
        manifest.save(temp.path())?;
        let live_before = fs::read(&canonical_path)?;
        storage.raw().execute(
            "UPDATE messages SET content = 'changed content under existing rowid' WHERE conversation_id <= 3",
        )?;
        assert_eq!(
            crate::indexer::lexical_storage_fingerprint_for_storage(&storage)?,
            fingerprint
        );
        plan.max_conversations = 1;
        for _ in 0..2 {
            let partial = indexer.run_backfill_from_storage(
                &storage,
                temp.path(),
                &mut manifest,
                plan.clone(),
            )?;
            assert!(!partial.published);
            assert_eq!(partial.embedded_docs, 1);
            assert_eq!(fs::read(&canonical_path)?, live_before);
            let observed = state();
            assert_eq!(observed.fast_tier.current_db_matches, Some(true));
            assert!(!observed.fast_tier.ready);
            assert!(
                !observed.can_search,
                "matching fingerprints cannot certify stale live IDs"
            );
            assert_eq!(observed.fallback_mode, Some("lexical"));
            assert!(
                SemanticShardManifest::load(temp.path())?
                    .unwrap()
                    .shards
                    .iter()
                    .all(|record| !record.ready && !record.ann_ready)
            );
        }
        let complete =
            indexer.run_backfill_from_storage(&storage, temp.path(), &mut manifest, plan)?;
        assert!(complete.published);
        assert_eq!(complete.embedded_docs, 1);
        assert!(state().can_search);
        Ok(())
    }

    #[test]
    fn compact_index_verification_checks_membership_even_when_counts_match() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("candidate.fsvi");
        let mut writer =
            FsVectorIndex::create_with_revision(&path, "test", "test-v1", 2, FsQuantization::F16)?;
        writer.write_record("second", &[0.0, 1.0])?;
        writer.write_record("first", &[1.0, 0.0])?;
        writer.finish()?;
        let index = FsVectorIndex::open(&path)?;
        verify_semantic_index_ids(&index, HashSet::from(["first".into(), "second".into()]))?;
        let wrong = HashSet::from(["first".into(), "other".into()]);
        assert!(verify_semantic_index_ids(&index, wrong).is_err());
        let missing = HashSet::from(["second".into()]);
        assert!(verify_semantic_index_ids(&index, missing).is_err());
        Ok(())
    }

    #[test]
    fn gh458_missing_checkpoint_vectors_restart_full_coverage() -> Result<()> {
        let temp = tempdir()?;
        let storage = FrankenStorage::open(&temp.path().join("agent_search.db"))?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        for name in ["first", "second", "third"] {
            storage.insert_conversation_tree(agent_id, None, &test_conversation(name, name))?;
        }
        let indexer = SemanticIndexer::new("hash", None)?;
        let mut manifest = SemanticManifest::default();
        let mut plan = SemanticBackfillStoragePlan {
            tier: TierKind::Fast,
            db_fingerprint: crate::indexer::lexical_storage_fingerprint_for_storage(&storage)?,
            model_revision: "hash".into(),
            max_conversations: 2,
        };
        let first = indexer.run_backfill_from_storage(
            &storage,
            temp.path(),
            &mut manifest,
            plan.clone(),
        )?;
        assert!(first.checkpoint_saved);
        assert_eq!(first.embedded_docs, 2);
        let parked = first.index_path.with_extension("parked.fsvi");
        fs::rename(&first.index_path, &parked)?;
        let parked_bytes = fs::read(&parked)?;
        plan.max_conversations = 1;
        let restarted = indexer.run_backfill_from_storage(
            &storage,
            temp.path(),
            &mut manifest,
            plan.clone(),
        )?;
        assert!(!restarted.published);
        assert_eq!(restarted.conversations_processed, 1);
        assert_eq!(manifest.checkpoint.as_ref().unwrap().docs_embedded, 1);
        let second = indexer.run_backfill_from_storage(
            &storage,
            temp.path(),
            &mut manifest,
            plan.clone(),
        )?;
        assert!(!second.published);
        let done = indexer.run_backfill_from_storage(&storage, temp.path(), &mut manifest, plan)?;
        assert!(done.published);
        let expected = packet_embedding_inputs_from_storage(&storage)?
            .iter()
            .filter_map(semantic_doc_id_for_input)
            .collect::<HashSet<_>>();
        assert_eq!(
            validated_semantic_index_ids(&FsVectorIndex::open(&done.index_path)?)?,
            expected
        );
        assert_eq!(fs::read(&parked)?, parked_bytes);
        Ok(())
    }

    #[test]
    fn gh458_publication_retains_and_excludes_nonempty_destination_wal() -> Result<()> {
        let temp = tempdir()?;
        let storage = FrankenStorage::open(&temp.path().join("agent_search.db"))?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        for name in ["first", "second", "third"] {
            storage.insert_conversation_tree(agent_id, None, &test_conversation(name, name))?;
        }
        let indexer = SemanticIndexer::new("hash", None)?;
        let mut manifest = SemanticManifest::default();
        let mut plan = SemanticBackfillStoragePlan {
            tier: TierKind::Fast,
            db_fingerprint: crate::indexer::lexical_storage_fingerprint_for_storage(&storage)?,
            model_revision: "hash".into(),
            max_conversations: 2,
        };
        let partial = indexer.run_backfill_from_storage(
            &storage,
            temp.path(),
            &mut manifest,
            plan.clone(),
        )?;
        assert!(partial.checkpoint_saved);
        let live_path = vector_index_path(temp.path(), indexer.embedder_id());
        fs::copy(&partial.index_path, &live_path)?;
        let poison_input =
            EmbeddingInput::new(9999, "prior live WAL document absent from canonical DB");
        let poison_id = semantic_doc_id_for_input(&poison_input).unwrap();
        let poison = indexer.embed_messages(&[poison_input])?.pop().unwrap();
        let mut live = FsVectorIndex::open(&live_path)?;
        live.append_batch(&[(poison_id.clone(), poison.embedding)])?;
        assert_eq!(live.wal_record_count(), 1);
        drop(live);
        let destination_wal = fsvi_wal_path_for(&live_path);
        let wal_bytes = fs::read(&destination_wal)?;
        assert!(!wal_bytes.is_empty());
        plan.max_conversations = 1;
        let done = indexer.run_backfill_from_storage(&storage, temp.path(), &mut manifest, plan)?;
        assert!(done.published);
        let expected = packet_embedding_inputs_from_storage(&storage)?
            .iter()
            .filter_map(semantic_doc_id_for_input)
            .collect::<HashSet<_>>();
        let actual = validated_semantic_index_ids(&FsVectorIndex::open(&done.index_path)?)?;
        assert_eq!(actual, expected);
        assert!(!actual.contains(&poison_id));
        let mut retained = Vec::new();
        for entry in fs::read_dir(temp.path().join(VECTOR_INDEX_DIR))? {
            let entry = entry?;
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(".quarantined-destination-wal-")
            {
                retained.push(fs::read(entry.path().join("destination.wal"))?);
            }
        }
        assert!(
            retained.contains(&wal_bytes),
            "prior destination WAL must survive byte-for-byte"
        );
        Ok(())
    }

    #[test]
    fn gh458_reused_backfill_obeys_message_and_byte_caps() -> Result<()> {
        for caps in [
            SemanticCheckpointCaps {
                max_messages: 1,
                max_bytes: 0,
            },
            SemanticCheckpointCaps {
                max_messages: 0,
                max_bytes: 50,
            },
        ] {
            let temp = tempdir()?;
            let storage = FrankenStorage::open(&temp.path().join("agent_search.db"))?;
            let agent_id = storage.ensure_agent(&Agent {
                id: None,
                slug: "codex".into(),
                name: "Codex".into(),
                version: None,
                kind: AgentKind::Cli,
            })?;
            for name in ["first", "second", "third", "fourth"] {
                storage.insert_conversation_tree(
                    agent_id,
                    None,
                    &test_conversation(name, "a canonical message longer than twenty five bytes"),
                )?;
            }
            let indexer = SemanticIndexer::new("hash", None)?;
            let mut manifest = SemanticManifest::default();
            let mut plan = SemanticBackfillStoragePlan {
                tier: TierKind::Fast,
                db_fingerprint: crate::indexer::lexical_storage_fingerprint_for_storage(&storage)?,
                model_revision: "hash".into(),
                max_conversations: 2,
            };
            let first = indexer.run_backfill_from_storage(
                &storage,
                temp.path(),
                &mut manifest,
                plan.clone(),
            )?;
            assert_eq!(first.embedded_docs, 2);
            plan.max_conversations = 8;
            let capped = indexer.run_backfill_from_storage_with_caps_and_sink(
                &storage,
                temp.path(),
                &mut manifest,
                plan.clone(),
                caps,
                &SemanticProgressSink::disabled(),
            )?;
            assert_eq!(capped.embedded_docs, 1);
            assert!(!capped.published);
            assert_eq!(manifest.checkpoint.as_ref().unwrap().docs_embedded, 3);
            let done = indexer.run_backfill_from_storage_with_caps_and_sink(
                &storage,
                temp.path(),
                &mut manifest,
                plan,
                caps,
                &SemanticProgressSink::disabled(),
            )?;
            assert_eq!(done.embedded_docs, 1);
            assert!(done.published);
            assert_eq!(FsVectorIndex::open(&done.index_path)?.record_count(), 4);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn gh458_backfill_cache_binds_real_wal_and_rejects_pinned_read_snapshots() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("archive.db");
        let alias = temp.path().join("alias.db");
        let writer = FrankenStorage::open(&path)?;
        writer
            .raw()
            .execute("CREATE TABLE cache_probe(id INTEGER PRIMARY KEY, value TEXT)")?;
        writer
            .raw()
            .execute("INSERT INTO cache_probe VALUES(1, 'old')")?;
        std::os::unix::fs::symlink(&path, &alias)?;
        let reader = FrankenStorage::open_readonly(&alias)?;
        let before = BackfillFilePair::archive(&reader).expect("fresh alias handle");
        assert_eq!(before.path, path.canonicalize()?);
        assert_eq!(
            before.wal,
            backfill_file_stamp(&crate::storage::sqlite::database_sidecar_path(
                &path, "-wal"
            ))
            .unwrap()
        );
        assert!(!crate::storage::sqlite::database_sidecar_path(&alias, "-wal").exists());
        reader.raw().execute("BEGIN")?;
        assert_eq!(
            reader
                .raw()
                .query("SELECT value FROM cache_probe WHERE id=1")?[0]
                .get_typed::<String>(0)?,
            "old"
        );
        writer
            .raw()
            .execute("UPDATE cache_probe SET value='new' WHERE id=1")?;
        assert_eq!(
            reader
                .raw()
                .query("SELECT value FROM cache_probe WHERE id=1")?[0]
                .get_typed::<String>(0)?,
            "old"
        );
        assert!(
            BackfillFilePair::archive(&reader).is_none(),
            "old snapshot must not authorize a cache under new file stamps"
        );
        reader.raw().execute("ROLLBACK")?;
        let after = BackfillFilePair::archive(&reader).expect("autocommit alias handle");
        assert_ne!(
            after, before,
            "the real WAL changed despite stable alias and rowid"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn gh458_backfill_cache_rejects_replaced_archive_path() -> Result<()> {
        let temp = tempdir()?;
        let path = temp.path().join("archive.db");
        let replacement = temp.path().join("replacement.db");
        drop(FrankenStorage::open(&path)?);
        drop(FrankenStorage::open(&replacement)?);
        let reader = FrankenStorage::open_readonly(&path)?;
        assert!(BackfillFilePair::archive(&reader).is_some());
        fs::rename(&path, temp.path().join("retained-original.db"))?;
        fs::rename(&replacement, &path)?;
        assert!(
            BackfillFilePair::archive(&reader).is_none(),
            "a descriptor on the old inode must not certify the replacement"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn gh458_unchanged_backfill_preserves_completed_generation_without_replay() -> Result<()> {
        let temp = tempdir()?;
        let storage = FrankenStorage::open(&temp.path().join("agent_search.db"))?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        for name in ["first", "second"] {
            storage.insert_conversation_tree(agent_id, None, &test_conversation(name, name))?;
        }
        let indexer = SemanticIndexer::new("hash", None)?;
        let mut manifest = SemanticManifest::default();
        let run = |manifest: &mut SemanticManifest| {
            indexer.run_backfill_from_storage(
                &storage,
                temp.path(),
                manifest,
                SemanticBackfillStoragePlan {
                    tier: TierKind::Fast,
                    db_fingerprint: crate::indexer::lexical_storage_fingerprint_for_storage(
                        &storage,
                    )?,
                    model_revision: "hash".into(),
                    max_conversations: 2,
                },
            )
        };
        let first = run(&mut manifest)?;
        assert!(first.published && !first.unchanged);
        let fingerprint = manifest.fast_tier.as_ref().unwrap().db_fingerprint.clone();
        assert_eq!(
            indexer.completed_backfill_fingerprint(
                &storage,
                temp.path(),
                &manifest,
                TierKind::Fast,
                "hash"
            )?,
            Some(fingerprint.clone())
        );
        assert_eq!(
            indexer.completed_backfill_fingerprint(
                &storage,
                temp.path(),
                &manifest,
                TierKind::Fast,
                "foreign-model"
            )?,
            None
        );
        let vectors_before = fs::read(&first.index_path)?;
        let manifest_before = fs::read(SemanticManifest::path(temp.path()))?;
        let vector_stamp =
            BackfillFilePair::capture(&first.index_path, &fsvi_wal_path_for(&first.index_path));
        let replay = run(&mut manifest)?;
        assert!(replay.unchanged && replay.published);
        assert_eq!(replay.embedded_docs, 0);
        assert_eq!(replay.last_offset, first.last_offset);
        assert_eq!(
            fs::read(SemanticManifest::path(temp.path()))?,
            manifest_before
        );
        assert_eq!(fs::read(&first.index_path)?, vectors_before);
        assert_eq!(
            BackfillFilePair::capture(&first.index_path, &fsvi_wal_path_for(&first.index_path)),
            vector_stamp
        );

        // Same row count and tail fingerprint; an old row's content changed.
        storage.raw().execute(
            "UPDATE messages SET content = 'changed earlier content' WHERE conversation_id = 1",
        )?;
        assert_eq!(
            indexer.completed_backfill_fingerprint(
                &storage,
                temp.path(),
                &manifest,
                TierKind::Fast,
                "hash"
            )?,
            None
        );
        assert_eq!(
            crate::indexer::lexical_storage_fingerprint_for_storage(&storage)?,
            fingerprint
        );
        let changed = run(&mut manifest)?;
        assert!(!changed.unchanged);
        assert_eq!(changed.embedded_docs, 1);
        assert_ne!(fs::read(&changed.index_path)?, vectors_before);

        // Missing/corrupt cache is merely a full-reconciliation miss.
        let cache_path = temp
            .path()
            .join(VECTOR_INDEX_DIR)
            .join(".completed-backfill-fast-fnv1a-384.json");
        fs::write(&cache_path, b"incomplete cache")?;
        assert_eq!(
            indexer.completed_backfill_fingerprint(
                &storage,
                temp.path(),
                &manifest,
                TierKind::Fast,
                "hash"
            )?,
            None
        );
        let recovered = run(&mut manifest)?;
        assert!(!recovered.unchanged && recovered.published);
        assert_eq!(recovered.embedded_docs, 0);
        assert!(run(&mut manifest)?.unchanged);
        Ok(())
    }

    #[test]
    fn gh470_prefix_checkpoint_restarts_complete_passage_coverage() -> Result<()> {
        let temp = tempdir()?;
        let storage = FrankenStorage::open(&temp.path().join("agent_search.db"))?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let long = format!(
            "{} final antimeridian resolution",
            "deployment log ".repeat(400)
        );
        for (name, body) in [
            ("long", long.as_str()),
            ("short", "certificate renewal"),
            ("last", "database locks"),
        ] {
            storage.insert_conversation_tree(agent_id, None, &test_conversation(name, body))?;
        }
        let indexer = SemanticIndexer::new("hash", None)?;
        let mut manifest = SemanticManifest::default();
        let fingerprint = crate::indexer::lexical_storage_fingerprint_for_storage(&storage)?;
        let plan = |max_conversations| SemanticBackfillStoragePlan {
            tier: TierKind::Fast,
            db_fingerprint: fingerprint.clone(),
            model_revision: "hash".into(),
            max_conversations,
        };
        let initial =
            indexer.run_backfill_from_storage(&storage, temp.path(), &mut manifest, plan(3))?;
        assert!(initial.published);
        let current_inputs = packet_embedding_inputs_from_storage(&storage)?;
        let long_id = current_inputs[0].message_id;
        let expected = current_inputs
            .iter()
            .filter_map(semantic_doc_id_for_input)
            .collect::<HashSet<_>>();
        let mut legacy_inputs = Vec::new();
        for input in &current_inputs {
            if input.chunk_idx == 0 {
                let mut old = input.clone();
                if input.message_id == long_id {
                    old.content = long.clone();
                }
                legacy_inputs.push(old);
            }
        }
        // Produce actual old-prefix vectors with the unchanged hash embedder.
        // The old header and cursor are historical input-contract metadata.
        let legacy_vectors = indexer.embed_messages(&legacy_inputs)?;
        let staging = semantic_staging_index_path(
            temp.path(),
            TierKind::Fast,
            indexer.embedder_id(),
            &fingerprint,
        );
        for (path, records) in [
            (&initial.index_path, legacy_vectors.as_slice()),
            (&staging, &legacy_vectors[..1]),
        ] {
            fs::create_dir_all(path.parent().context("index parent")?)?;
            let mut writer = FsVectorIndex::create_with_revision(
                path,
                indexer.embedder_id(),
                "hash-fnv1a-modular-v1",
                indexer.embedder_dimension(),
                FsQuantization::F16,
            )?;
            for record in records {
                writer.write_record(&semantic_doc_id_for_embedded(record), &record.embedding)?;
            }
            writer.finish()?;
        }
        let prior_live = fs::read(&initial.index_path)?;
        let mut legacy = manifest.fast_tier.clone().context("initial artifact")?;
        legacy.chunking_version = 1;
        legacy.index_path = initial
            .index_path
            .strip_prefix(temp.path())?
            .to_string_lossy()
            .into_owned();
        legacy.doc_count = u64::try_from(legacy_vectors.len())?;
        legacy.size_bytes = fs::metadata(&initial.index_path)?.len();
        manifest.publish_artifact(legacy);
        assert!(!manifest.coverage.contains_key(indexer.embedder_id()));
        manifest.checkpoint = Some(BuildCheckpoint {
            tier: TierKind::Fast,
            embedder_id: indexer.embedder_id().into(),
            last_offset: 1,
            docs_embedded: 1,
            conversations_processed: 1,
            total_conversations: 3,
            db_fingerprint: fingerprint.clone(),
            schema_version: SEMANTIC_SCHEMA_VERSION,
            chunking_version: 1,
            saved_at_ms: now_ms(),
            last_message_id: Some(i64::try_from(long_id)?),
            cursor_exhausted: false,
        });
        manifest.save(temp.path())?;
        // A chunking-contract replacement on an unchanged archive keeps the
        // complete old generation published until the replacement publishes
        // (5e96ebc6, GH #458); only that boundary retires it.
        let retained = manifest.fast_tier.clone();
        assert!(retained.as_ref().is_some_and(|artifact| artifact.ready));
        let first =
            indexer.run_backfill_from_storage(&storage, temp.path(), &mut manifest, plan(1))?;
        assert!(!first.unchanged && !first.published && first.checkpoint_saved);
        let checkpoint = manifest.checkpoint.as_ref().context("new checkpoint")?;
        assert_eq!(checkpoint.chunking_version, CHUNKING_STRATEGY_VERSION);
        assert_eq!(checkpoint.conversations_processed, 1);
        assert_eq!(checkpoint.last_message_id, Some(i64::try_from(long_id)?));
        assert_eq!(checkpoint.docs_embedded, 8);
        assert_eq!(manifest.fast_tier, retained);
        assert_eq!(fs::read(&initial.index_path)?, prior_live);
        let staged = FsVectorIndex::open(&staging)?;
        assert_eq!(staged.embedder_revision(), HASH_VECTOR_SPACE_REVISION);
        assert_eq!(staged.record_count(), 8);
        drop(staged);
        let mut resumed = SemanticManifest::load(temp.path())?.context("durable checkpoint")?;
        let second =
            indexer.run_backfill_from_storage(&storage, temp.path(), &mut resumed, plan(1))?;
        assert!(!second.published);
        assert_eq!(resumed.fast_tier, retained);
        let done =
            indexer.run_backfill_from_storage(&storage, temp.path(), &mut resumed, plan(1))?;
        assert!(done.published && !done.unchanged);
        let replacement = resumed.fast_tier.as_ref().context("replacement artifact")?;
        assert!(replacement.ready);
        assert_eq!(replacement.chunking_version, CHUNKING_STRATEGY_VERSION);
        let actual = FsVectorIndex::open(&done.index_path)?;
        assert_eq!(actual.embedder_revision(), HASH_VECTOR_SPACE_REVISION);
        assert_eq!(validated_semantic_index_ids(&actual)?, expected);
        assert_eq!(actual.record_count(), 10);
        assert_eq!(actual.tombstone_count(), 0);
        assert_eq!(actual.wal_record_count(), 0);
        Ok(())
    }

    #[test]
    fn gh458_backfill_upgrades_legacy_hash_space_without_reusing_old_vectors() -> Result<()> {
        let temp = tempdir()?;
        let storage = FrankenStorage::open(&temp.path().join("agent_search.db"))?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        for name in ["first", "second"] {
            storage.insert_conversation_tree(agent_id, None, &test_conversation(name, name))?;
        }
        let indexer = SemanticIndexer::new("hash", None)?;
        let mut manifest = SemanticManifest::default();
        let fingerprint = crate::indexer::lexical_storage_fingerprint_for_storage(&storage)?;
        let run = |manifest: &mut SemanticManifest, max_conversations| {
            indexer.run_backfill_from_storage(
                &storage,
                temp.path(),
                manifest,
                SemanticBackfillStoragePlan {
                    tier: TierKind::Fast,
                    db_fingerprint: fingerprint.clone(),
                    model_revision: "hash".into(),
                    max_conversations,
                },
            )
        };
        let published = run(&mut manifest, 2)?;
        assert!(published.published);
        let index = FsVectorIndex::open(&published.index_path)?;
        let expected: Vec<_> = (0..index.record_count())
            .map(|row| Ok((index.doc_id_at(row)?.to_owned(), index.vector_at_f32(row)?)))
            .collect::<Result<_>>()?;
        drop(index);
        let mut legacy = FsVectorIndex::create_with_revision(
            &published.index_path,
            indexer.embedder_id(),
            "1.0",
            indexer.embedder_dimension(),
            FsQuantization::F16,
        )?;
        // Same canonical IDs with deliberately wrong old-space values catch
        // relabeling or reuse without recomputing the embeddings.
        let mut old_vector = vec![0.0; indexer.embedder_dimension()];
        old_vector[0] = 1.0;
        for (id, expected_vector) in &expected {
            assert_ne!(&old_vector, expected_vector);
            legacy.write_record(id, &old_vector)?;
        }
        legacy.finish()?;
        let prior_bytes = fs::read(&published.index_path)?;
        // The rewritten builder is an actual legacy generation, not a change
        // to the independently sealed current generation created above.
        let mut artifact = manifest.fast_tier.clone().context("initial artifact")?;
        artifact.index_path = published
            .index_path
            .strip_prefix(temp.path())?
            .to_string_lossy()
            .into_owned();
        artifact.size_bytes = u64::try_from(prior_bytes.len())?;
        manifest.publish_artifact(artifact);
        manifest.save(temp.path())?;
        assert!(!manifest.coverage.contains_key(indexer.embedder_id()));
        let first = run(&mut manifest, 1)?;
        assert_eq!(first.embedded_docs, 1);
        assert!(first.checkpoint_saved);
        assert!(!first.published);
        assert!(!manifest.fast_tier.as_ref().unwrap().ready);
        assert_eq!(fs::read(&published.index_path)?, prior_bytes);
        let second = run(&mut manifest, 1)?;
        assert_eq!(second.embedded_docs, 1);
        assert!(second.published);
        assert!(manifest.fast_tier.as_ref().unwrap().ready);
        let rebuilt = FsVectorIndex::open(&second.index_path)?;
        assert_eq!(rebuilt.embedder_revision(), HASH_VECTOR_SPACE_REVISION);
        assert_eq!(rebuilt.record_count(), expected.len());
        let actual: HashMap<_, _> = (0..rebuilt.record_count())
            .map(|row| {
                Ok((
                    rebuilt.doc_id_at(row)?.to_owned(),
                    rebuilt.vector_at_f32(row)?,
                ))
            })
            .collect::<Result<_>>()?;
        assert_eq!(actual, expected.into_iter().collect());
        Ok(())
    }

    #[test]
    fn gh458_backfill_keeps_vector_space_fences_across_identity_generations() -> Result<()> {
        let temp = tempdir()?;
        let storage = FrankenStorage::open(&temp.path().join("agent_search.db"))?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        for name in ["first", "second", "third"] {
            storage.insert_conversation_tree(agent_id, None, &test_conversation(name, name))?;
        }
        let indexer = SemanticIndexer::new("hash", None)?;
        let mut manifest = SemanticManifest::default();
        let fingerprint = crate::indexer::lexical_storage_fingerprint_for_storage(&storage)?;
        let first = indexer.run_backfill_from_storage(
            &storage,
            temp.path(),
            &mut manifest,
            SemanticBackfillStoragePlan {
                tier: TierKind::Fast,
                db_fingerprint: fingerprint.clone(),
                model_revision: "hash".into(),
                max_conversations: 1,
            },
        )?;
        assert_eq!(first.embedded_docs, 1);
        assert!(first.checkpoint_saved);
        let prior_bytes = fs::read(&first.index_path)?;
        let migrated_plan = SemanticBackfillStoragePlan {
            tier: TierKind::Fast,
            db_fingerprint: format!("identity-v1:changed-generation:{fingerprint}"),
            model_revision: "hash".into(),
            max_conversations: 1,
        };
        assert_eq!(
            indexer.reusable_backfill_candidate(temp.path(), &manifest, &migrated_plan),
            Some(first.index_path.clone())
        );
        // A fingerprint of another kind says nothing about the canonical rows.
        let foreign_plan = SemanticBackfillStoragePlan {
            db_fingerprint: "legacy-fingerprint".into(),
            ..migrated_plan.clone()
        };
        assert!(
            indexer
                .reusable_backfill_candidate(temp.path(), &manifest, &foreign_plan)
                .is_none()
        );
        let migrated = indexer.run_backfill_from_storage(
            &storage,
            temp.path(),
            &mut manifest,
            migrated_plan.clone(),
        )?;
        assert_eq!(migrated.embedded_docs, 1);
        assert_eq!(manifest.checkpoint.as_ref().unwrap().docs_embedded, 2);
        assert_eq!(fs::read(&first.index_path)?, prior_bytes);
        let manifest_before = fs::read(SemanticManifest::path(temp.path()))?;
        let index = FsVectorIndex::open(&migrated.index_path)?;
        let id = index.doc_id_at(0)?.to_owned();
        let vector = index.vector_at_f32(0)?;
        drop(index);
        // A real, readable FSVI with an incompatible vector space must not be
        // mistaken for reusable progress merely because the manifest matches.
        let mut writer = FsVectorIndex::create_with_revision(
            &migrated.index_path,
            indexer.embedder_id(),
            "incompatible-model-revision",
            indexer.embedder_dimension(),
            FsQuantization::F16,
        )?;
        writer.write_record(&id, &vector)?;
        writer.finish()?;
        let incompatible_bytes = fs::read(&migrated.index_path)?;
        let error = indexer
            .run_backfill_from_storage(&storage, temp.path(), &mut manifest, migrated_plan)
            .expect_err("an incompatible model must not reuse a checkpoint");
        assert!(error.to_string().contains("incompatible vector space"));
        assert_eq!(fs::read(&migrated.index_path)?, incompatible_bytes);
        assert_eq!(
            fs::read(SemanticManifest::path(temp.path()))?,
            manifest_before
        );
        assert!(manifest.fast_tier.is_none());
        Ok(())
    }

    /// GH #622: 30 edited messages of 684,328 cost a re-embed of all of them.
    #[test]
    fn gh622_a_new_identity_generation_embeds_only_what_changed() -> Result<()> {
        let temp = tempdir()?;
        let storage = FrankenStorage::open(&temp.path().join("agent_search.db"))?;
        let agent = |slug: &str| {
            storage.ensure_agent(&Agent {
                id: None,
                slug: slug.into(),
                name: slug.into(),
                version: None,
                kind: AgentKind::Cli,
            })
        };
        let agent_id = agent("codex")?;
        for name in ["edited", "moved", "third", "fourth", "fifth"] {
            storage.insert_conversation_tree(agent_id, None, &test_conversation(name, name))?;
        }
        let indexer = SemanticIndexer::new("hash", None)?;
        let mut manifest = SemanticManifest::default();
        let content = crate::indexer::lexical_storage_fingerprint_for_storage(&storage)?;
        let run = |manifest: &mut SemanticManifest, generation: &str, max_conversations| {
            indexer.run_backfill_from_storage(
                &storage,
                temp.path(),
                manifest,
                SemanticBackfillStoragePlan {
                    tier: TierKind::Fast,
                    db_fingerprint: format!("{generation}{content}"),
                    model_revision: "hash".into(),
                    max_conversations,
                },
            )
        };
        let edit = |conversation: i64, text: &str| {
            storage.raw().execute_compat(
                "UPDATE messages SET content = ?1 WHERE conversation_id = ?2",
                &[ParamValue::from(text), ParamValue::from(conversation)],
            )
        };
        let vectors = |path: &Path| -> Result<HashMap<String, Vec<f32>>> {
            let index = FsVectorIndex::open(path)?;
            (0..index.record_count())
                .map(|row| Ok((index.doc_id_at(row)?.to_owned(), index.vector_at_f32(row)?)))
                .collect()
        };
        let canonical = || -> Result<HashSet<String>> {
            Ok(packet_embedding_inputs_from_storage(&storage)?
                .iter()
                .filter_map(semantic_doc_id_for_input)
                .collect())
        };
        let first = run(&mut manifest, "", 9)?;
        assert!(first.published);
        assert_eq!(first.embedded_docs, 5);
        let before = vectors(&first.index_path)?;

        // An edited text and another agent. The counts of the archive stay.
        edit(1, "replacement")?;
        storage.raw().execute_compat(
            "UPDATE conversations SET agent_id = ?1 WHERE id = 2",
            &[ParamValue::from(agent("claude_code")?)],
        )?;
        assert_eq!(
            crate::indexer::lexical_storage_fingerprint_for_storage(&storage)?,
            content
        );
        let changed = run(&mut manifest, "identity-v1:second:", 9)?;
        assert!(changed.published);
        assert_eq!(changed.embedded_docs, 2, "three vectors are still exact");
        let after = vectors(&changed.index_path)?;
        assert_eq!(after.keys().cloned().collect::<HashSet<_>>(), canonical()?);
        let kept = before
            .iter()
            .filter(|&(id, vector)| after.get(id) == Some(vector))
            .count();
        assert_eq!(kept, 3);

        // The generation changes again while its index is built in two parts, and
        // the message whose vector is already in the first part changes too.
        edit(1, "first part")?;
        edit(2, "second part")?;
        let part = run(&mut manifest, "identity-v1:third:", 1)?;
        assert!(!part.published);
        assert_eq!(part.embedded_docs, 1);
        edit(1, "after the first part")?;
        let part = run(&mut manifest, "identity-v1:fourth:", 1)?;
        assert!(!part.published);
        assert_eq!(part.embedded_docs, 1);
        let last = run(&mut manifest, "identity-v1:fourth:", 1)?;
        assert!(last.published);
        assert_eq!(last.embedded_docs, 1);
        assert_eq!(
            vectors(&last.index_path)?
                .into_keys()
                .collect::<HashSet<_>>(),
            canonical()?,
            "no vector of a replaced text may survive"
        );
        Ok(())
    }

    #[test]
    fn canonical_embedding_batch_uses_conversation_packet_semantic_projection() -> Result<()> {
        let temp = tempdir().unwrap();
        let db_path = temp.path().join("agent_search.db");
        let storage = FrankenStorage::open(&db_path)?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation_with_messages(
                "packet-projection",
                vec![
                    Message {
                        id: None,
                        idx: 0,
                        role: MessageRole::User,
                        author: None,
                        created_at: Some(1_700_000_000_500),
                        content: "user semantic text".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 1,
                        role: MessageRole::Tool,
                        author: None,
                        created_at: Some(1_700_000_000_600),
                        content: "tool semantic text".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 2,
                        role: MessageRole::System,
                        author: None,
                        created_at: Some(1_700_000_000_700),
                        content: String::new(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                ],
            ),
        )?;

        let batch = fetch_canonical_embedding_batch(&storage, 0, 1)?;

        assert_eq!(batch.conversations_in_batch, 1);
        assert_eq!(batch.inputs.len(), 2);
        assert_eq!(batch.inputs[0].content, "user semantic text");
        assert_eq!(batch.inputs[1].content, "tool semantic text");
        assert_eq!(batch.inputs[0].role, role_code_from_str("user").unwrap());
        assert_eq!(batch.inputs[1].role, role_code_from_str("tool").unwrap());
        let normalized_source_id =
            normalized_index_source_id(Some("remote-laptop"), None, Some("builder-host"));
        let expected_hash = crc32fast::hash(normalized_source_id.as_bytes());
        assert_eq!(batch.inputs[0].source_id, expected_hash);
        assert_eq!(batch.inputs[1].source_id, expected_hash);
        Ok(())
    }

    #[test]
    fn canonical_embedding_batch_pushes_last_message_id_filter_into_selection() -> Result<()> {
        let temp = tempdir().unwrap();
        let db_path = temp.path().join("agent_search.db");
        let storage = FrankenStorage::open(&db_path)?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation("before-watermark", "old semantic message"),
        )?;
        let watermark: i64 = storage.raw().query_row_map(
            "SELECT MAX(id) FROM messages",
            &[] as &[ParamValue],
            |row| row.get_typed(0),
        )?;
        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation("after-watermark", "new semantic message"),
        )?;

        let batch = fetch_canonical_embedding_batch_inner(&storage, 0, 8, Some(watermark))?;

        assert_eq!(
            batch.conversations_in_batch, 1,
            "last_message_id must be pushed into candidate selection so old conversations are not counted in the batch"
        );
        assert_eq!(batch.total_conversations, 2);
        anyhow::ensure!(
            batch.cursor_exhausted,
            "message-cursor selection should exhaust the remaining cursor"
        );
        assert_eq!(batch.inputs.len(), 1);
        assert_eq!(batch.inputs[0].content, "new semantic message");
        assert!(
            i64::try_from(batch.inputs[0].message_id).unwrap_or(i64::MAX) > watermark,
            "selected semantic input must be strictly newer than the checkpoint message id"
        );
        Ok(())
    }

    #[test]
    fn semantic_conversation_total_uses_the_production_schema_aggregate() -> Result<()> {
        let temp = tempdir()?;
        let db_path = temp.path().join("agent_search.db");
        let storage = FrankenStorage::open(&db_path)?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation("counted-first", "first counted semantic message"),
        )?;
        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation("counted-second", "second counted semantic message"),
        )?;
        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation_with_messages("empty-not-counted", Vec::new()),
        )?;

        // Legacy imports may have messages without either tail cache. Preserve
        // exactness by forcing one populated conversation through the residual
        // indexed point-probe path.
        let first_conversation_id: i64 = storage.raw().query_row_map(
            "SELECT MIN(id) FROM conversations",
            &[] as &[ParamValue],
            |row| row.get_typed(0),
        )?;
        let params = [ParamValue::from(first_conversation_id)];
        storage.raw().execute_compat(
            "UPDATE conversations SET last_message_idx = NULL WHERE id = ?1",
            &params,
        )?;
        storage.raw().execute_compat(
            "UPDATE conversation_tail_state
             SET last_message_idx = NULL
             WHERE conversation_id = ?1",
            &params,
        )?;

        let production_columns: Vec<String> = storage.raw().query_map_collect(
            "PRAGMA table_info(conversations)",
            &[] as &[ParamValue],
            |row| row.get_typed(1),
        )?;
        assert!(
            !production_columns
                .iter()
                .any(|name| name == "message_count"),
            "the regression fixture must use the production schema without conversations.message_count"
        );
        assert_eq!(total_semantic_conversations(&storage)?, 2);
        Ok(())
    }

    #[test]
    fn semantic_total_cache_is_scoped_to_the_active_build_identity() {
        let mut manifest = SemanticManifest {
            checkpoint: Some(BuildCheckpoint {
                tier: TierKind::Fast,
                embedder_id: "fnv1a-384".to_string(),
                last_offset: 91,
                docs_embedded: 1_247,
                conversations_processed: 91,
                total_conversations: 15_246,
                db_fingerprint: "content-v1:432504:1:432504".to_string(),
                schema_version: SEMANTIC_SCHEMA_VERSION,
                chunking_version: CHUNKING_STRATEGY_VERSION,
                saved_at_ms: 1,
                last_message_id: Some(1_250),
                cursor_exhausted: false,
            }),
            ..SemanticManifest::default()
        };

        assert_eq!(
            cached_semantic_total_conversations(
                &manifest,
                TierKind::Fast,
                "fnv1a-384",
                "content-v1:432504:1:432504"
            ),
            Some((15_246, "checkpoint"))
        );
        assert_eq!(
            cached_semantic_total_conversations(
                &manifest,
                TierKind::Quality,
                "minilm-384",
                "content-v1:432504:1:432504"
            ),
            None,
            "a different tier/embedder must not inherit an unrelated checkpoint total"
        );
        assert_eq!(
            cached_semantic_total_conversations(
                &manifest,
                TierKind::Fast,
                "fnv1a-384",
                "content-v1:432505:1:432505"
            ),
            None,
            "a changed DB fingerprint must force a fresh aggregate"
        );
        manifest
            .checkpoint
            .as_mut()
            .expect("checkpoint")
            .schema_version = SEMANTIC_SCHEMA_VERSION.saturating_add(1);
        assert_eq!(
            cached_semantic_total_conversations(
                &manifest,
                TierKind::Fast,
                "fnv1a-384",
                "content-v1:432504:1:432504"
            ),
            None,
            "an incompatible semantic schema must invalidate the cached total"
        );
    }

    #[test]
    fn resumed_semantic_candidate_selection_is_cursor_bounded() -> Result<()> {
        let temp = tempdir()?;
        let db_path = temp.path().join("agent_search.db");
        let storage = FrankenStorage::open(&db_path)?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        for index in 0..192 {
            storage.insert_conversation_tree(
                agent_id,
                None,
                &test_conversation(
                    &format!("resume-before-{index}"),
                    &format!("old semantic message {index}"),
                ),
            )?;
        }
        let checkpoint_conversation_id: i64 = storage.raw().query_row_map(
            "SELECT MAX(id) FROM conversations",
            &[] as &[ParamValue],
            |row| row.get_typed(0),
        )?;
        let checkpoint_message_id: i64 = storage.raw().query_row_map(
            "SELECT MAX(id) FROM messages",
            &[] as &[ParamValue],
            |row| row.get_typed(0),
        )?;
        for index in 0..128 {
            storage.insert_conversation_tree(
                agent_id,
                None,
                &test_conversation(
                    &format!("resume-after-{index}"),
                    &format!("new semantic message {index}"),
                ),
            )?;
        }

        let total = total_semantic_conversations(&storage)?;
        assert_eq!(total, 320);
        let started = Instant::now();
        let batch = fetch_canonical_embedding_batch_inner_with_caps_and_total(
            &storage,
            checkpoint_conversation_id,
            64,
            Some(checkpoint_message_id),
            SemanticCheckpointCaps::unlimited(),
            total,
            None,
        )?;

        assert_eq!(batch.conversations_in_batch, 64);
        assert_eq!(batch.inputs.len(), 64);
        assert_eq!(batch.total_conversations, 320);
        assert!(!batch.cursor_exhausted);
        assert!(
            batch.inputs.iter().all(|input| {
                i64::try_from(input.message_id).unwrap_or(i64::MAX) > checkpoint_message_id
            }),
            "every selected message must advance past the durable message cursor"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "a 64-conversation resume must not replay the whole canonical corpus"
        );
        Ok(())
    }

    #[test]
    fn resumed_semantic_candidate_selection_streams_across_sparse_parent_gap() -> Result<()> {
        const CHECKPOINT_CONVERSATION_ID: i64 = 1;
        const CHECKPOINT_MESSAGE_ID: i64 = 6_669;
        const FIRST_ELIGIBLE_CONVERSATION_ID: i64 = 6_670;
        const SECOND_ELIGIBLE_CONVERSATION_ID: i64 = 6_671;
        const EARLY_MESSAGE_LATE_CONVERSATION_ID: i64 = 6_672;

        fn linux_rss_bytes() -> Option<u64> {
            let status = std::fs::read_to_string("/proc/self/status").ok()?;
            let rss_kib = status.lines().find_map(|line| {
                line.strip_prefix("VmRSS:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })?;
            rss_kib.checked_mul(1_024)
        }

        let temp = tempdir()?;
        let db_path = temp.path().join("agent_search.db");
        let bootstrap_storage = FrankenStorage::open(&db_path)?;
        let agent_id = bootstrap_storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        // Reproduce #348's production shape without spending the test budget
        // on fixture construction through thousands of individual commits.
        // Conversations 2..=6,669 are newer parents whose messages are all at
        // or below the durable message cursor: 6,668 consecutive misses before
        // the first eligible conversation in conversation-id order.
        // Seed through FrankenSQLite itself (the project's sole SQLite engine).
        // Multi-row statements are chunked so fixture construction stays
        // parser-bounded while one outer transaction avoids thousands of
        // fsyncs. Every interpolated value below is an integer controlled by
        // this test; no external string enters the SQL.
        use std::fmt::Write as _;
        const SEED_ROWS_PER_STATEMENT: i64 = 256;
        let mut seed_sql = String::from("BEGIN IMMEDIATE;");
        let mut chunk_start = CHECKPOINT_CONVERSATION_ID;
        while chunk_start <= EARLY_MESSAGE_LATE_CONVERSATION_ID {
            let chunk_end =
                (chunk_start + SEED_ROWS_PER_STATEMENT - 1).min(EARLY_MESSAGE_LATE_CONVERSATION_ID);
            seed_sql.push_str(
                "INSERT INTO conversations(
                     id, agent_id, source_id, external_id, source_path
                 ) VALUES",
            );
            for conversation_id in chunk_start..=chunk_end {
                if conversation_id > chunk_start {
                    seed_sql.push(',');
                }
                write!(
                    seed_sql,
                    "({conversation_id},{agent_id},'local','cass-348-sparse-{conversation_id}',\
                     '/tmp/cass-348/{conversation_id}.jsonl')"
                )
                .expect("writing fixture SQL to String cannot fail");
            }
            seed_sql.push(';');

            seed_sql.push_str(
                "INSERT INTO conversation_tail_state(conversation_id, last_message_idx) VALUES",
            );
            for conversation_id in chunk_start..=chunk_end {
                if conversation_id > chunk_start {
                    seed_sql.push(',');
                }
                write!(seed_sql, "({conversation_id},0)")
                    .expect("writing fixture SQL to String cannot fail");
            }
            seed_sql.push(';');
            chunk_start = chunk_end + 1;
        }

        let mut message_chunk_start = 2_i64;
        while message_chunk_start < FIRST_ELIGIBLE_CONVERSATION_ID {
            let message_chunk_end = (message_chunk_start + SEED_ROWS_PER_STATEMENT - 1)
                .min(FIRST_ELIGIBLE_CONVERSATION_ID - 1);
            seed_sql.push_str(
                "INSERT INTO messages(
                     id, conversation_id, idx, role, content
                 ) VALUES",
            );
            for conversation_id in message_chunk_start..=message_chunk_end {
                if conversation_id > message_chunk_start {
                    seed_sql.push(',');
                }
                let message_id = conversation_id - 1;
                write!(
                    seed_sql,
                    "({message_id},{conversation_id},0,'user','sparse semantic resume row')"
                )
                .expect("writing fixture SQL to String cannot fail");
            }
            seed_sql.push(';');
            message_chunk_start = message_chunk_end + 1;
        }

        // Global message order intentionally disagrees with conversation
        // order. A correct bounded selector must evict 6,672 and return
        // 6,670/6,671, otherwise advancing the conversation checkpoint would
        // permanently skip an older eligible conversation.
        write!(
            seed_sql,
            "INSERT INTO messages(id, conversation_id, idx, role, content) VALUES
             ({CHECKPOINT_MESSAGE_ID},{CHECKPOINT_CONVERSATION_ID},0,'user','checkpoint row'),
             ({},{EARLY_MESSAGE_LATE_CONVERSATION_ID},0,'user','eligible row'),
             ({},{FIRST_ELIGIBLE_CONVERSATION_ID},0,'user','eligible row'),
             ({},{SECOND_ELIGIBLE_CONVERSATION_ID},0,'user','eligible row');COMMIT;",
            CHECKPOINT_MESSAGE_ID + 1,
            CHECKPOINT_MESSAGE_ID + 2,
            CHECKPOINT_MESSAGE_ID + 3,
        )
        .expect("writing fixture SQL to String cannot fail");
        bootstrap_storage.raw().execute_batch(&seed_sql)?;
        drop(bootstrap_storage);

        let storage = FrankenStorage::open(&db_path)?;
        let rss_before = linux_rss_bytes();
        let started = Instant::now();
        let (selected, eligible_message_rows_scanned) =
            fetch_bounded_semantic_candidate_conversation_ids(
                &storage,
                CHECKPOINT_CONVERSATION_ID,
                Some(CHECKPOINT_MESSAGE_ID),
                2,
            )?;
        let elapsed = started.elapsed();
        let rss_after = linux_rss_bytes();

        assert_eq!(
            selected,
            [
                FIRST_ELIGIBLE_CONVERSATION_ID,
                SECOND_ELIGIBLE_CONVERSATION_ID
            ]
        );
        assert_eq!(
            eligible_message_rows_scanned, 3,
            "the selector should stream only eligible post-cursor messages, not execute 6,668 parent probes"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "sparse-gap selection took {elapsed:?}"
        );
        if let (Some(before), Some(after)) = (rss_before, rss_after) {
            assert!(
                after.saturating_sub(before) < 256 * 1024 * 1024,
                "sparse-gap selection grew RSS by {} bytes",
                after.saturating_sub(before)
            );
        }
        Ok(())
    }

    /// #383: the tail-state fast path must answer the has-message-after-cursor
    /// question from `conversation_tail_state` + one exact `(conversation_id,
    /// idx)` point lookup, and must decline (None) when the tail row or its
    /// message is absent so the caller can fall back to the exhaustive probe.
    #[test]
    fn tail_state_fast_path_answers_message_after_cursor() -> Result<()> {
        let temp = tempdir()?;
        let db_path = temp.path().join("agent_search.db");
        let storage = FrankenStorage::open(&db_path)?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        storage.raw().execute_batch(&format!(
            "BEGIN;
             INSERT INTO conversations(id, agent_id, source_id, external_id, source_path)
             VALUES (1,{agent_id},'local','cass-383-a','/tmp/cass-383/a.jsonl'),
                    (2,{agent_id},'local','cass-383-b','/tmp/cass-383/b.jsonl'),
                    (3,{agent_id},'local','cass-383-c','/tmp/cass-383/c.jsonl');
             INSERT INTO messages(id, conversation_id, idx, role, content)
             VALUES (10,1,0,'user','a0'),(11,1,1,'assistant','a1'),
                    (20,2,0,'user','b0'),(21,2,1,'assistant','b1');
             INSERT INTO conversation_tail_state(conversation_id, last_message_idx)
             VALUES (1,1),(2,1),(3,7);
             COMMIT;"
        ))?;

        // Tail message id 11 vs cursors on both sides.
        assert_eq!(
            semantic_tail_state_has_message_after(&storage, 1, 10)?,
            Some(true),
            "tail id 11 > cursor 10 must report a pending message"
        );
        assert_eq!(
            semantic_tail_state_has_message_after(&storage, 1, 11)?,
            Some(false),
            "tail id 11 <= cursor 11 must report the conversation as covered"
        );
        // Conversation 3 has a tail row pointing at a missing message: the
        // fast path must decline rather than guess.
        assert_eq!(
            semantic_tail_state_has_message_after(&storage, 3, 0)?,
            None,
            "missing tail message must fall back to the exhaustive probe"
        );
        // No tail row at all (id 99): decline as well.
        assert_eq!(
            semantic_tail_state_has_message_after(&storage, 99, 0)?,
            None
        );

        // The public probe agrees with the fast path and with the fallback.
        assert!(semantic_conversation_has_message_after(
            &storage,
            2,
            Some(20)
        )?);
        assert!(!semantic_conversation_has_message_after(
            &storage,
            2,
            Some(21)
        )?);
        assert!(!semantic_conversation_has_message_after(
            &storage,
            3,
            Some(0)
        )?);
        Ok(())
    }

    #[test]
    #[ignore = "large 15,246-conversation / 432,504-message acceptance proof for cass#343"]
    fn resumed_semantic_selection_matches_large_production_shape() -> Result<()> {
        const CONVERSATION_COUNT: i64 = 15_246;
        const MESSAGE_COUNT: i64 = 432_504;
        const CONVERSATIONS_WITH_EXTRA_MESSAGE: i64 = MESSAGE_COUNT - (CONVERSATION_COUNT * 28);

        fn linux_rss_bytes() -> Option<u64> {
            let status = std::fs::read_to_string("/proc/self/status").ok()?;
            let rss_kib = status.lines().find_map(|line| {
                line.strip_prefix("VmRSS:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })?;
            rss_kib.checked_mul(1_024)
        }

        let temp = tempdir()?;
        let db_path = temp.path().join("agent_search.db");
        let bootstrap_storage = FrankenStorage::open(&db_path)?;
        let agent_id = bootstrap_storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        drop(bootstrap_storage);

        // Fixture construction is deliberately outside the measured region.
        // Use the repo's existing C-SQLite interop dependency and prepared
        // statements so creating 432k rows does not dominate this ignored
        // acceptance test. The actual count and selection proof below reopens
        // the database through FrankenStorage/FrankenSQLite.
        let mut sqlite = rusqlite::Connection::open(&db_path)?;
        let tx = sqlite.transaction()?;
        let mut message_id = 1_i64;
        {
            let mut insert_conversation = tx.prepare(
                "INSERT INTO conversations(
                     id, agent_id, source_id, external_id, source_path
                 ) VALUES(?1, ?2, 'local', ?3, ?4)",
            )?;
            let mut insert_message = tx.prepare(
                "INSERT INTO messages(
                     id, conversation_id, idx, role, content
                 ) VALUES(?1, ?2, ?3, 'user', 'semantic acceptance row')",
            )?;
            let mut insert_tail = tx.prepare(
                "INSERT INTO conversation_tail_state(conversation_id, last_message_idx)
                 VALUES(?1, ?2)",
            )?;
            for conversation_id in 1..=CONVERSATION_COUNT {
                let external_id = format!("cass-343-large-{conversation_id}");
                let source_path = format!("/tmp/cass-343/{conversation_id}.jsonl");
                insert_conversation.execute(rusqlite::params![
                    conversation_id,
                    agent_id,
                    external_id,
                    source_path
                ])?;
                let messages_in_conversation =
                    28 + i64::from(conversation_id <= CONVERSATIONS_WITH_EXTRA_MESSAGE);
                for message_index in 0..messages_in_conversation {
                    insert_message.execute(rusqlite::params![
                        message_id,
                        conversation_id,
                        message_index
                    ])?;
                    message_id = message_id.saturating_add(1);
                }
                insert_tail.execute(rusqlite::params![
                    conversation_id,
                    messages_in_conversation - 1
                ])?;
            }
        }
        tx.commit()?;
        drop(sqlite);
        assert_eq!(message_id - 1, MESSAGE_COUNT);

        let storage = FrankenStorage::open(&db_path)?;
        let count_started = Instant::now();
        let total = total_semantic_conversations(&storage)?;
        let count_elapsed = count_started.elapsed();
        assert_eq!(total, u64::try_from(CONVERSATION_COUNT)?);

        let rss_before = linux_rss_bytes();
        let selection_started = Instant::now();
        let batch = fetch_canonical_embedding_batch_inner_with_caps_and_total(
            &storage,
            91,
            64,
            Some(1_250),
            SemanticCheckpointCaps::unlimited(),
            total,
            None,
        )?;
        let selection_elapsed = selection_started.elapsed();
        let rss_after = linux_rss_bytes();

        eprintln!(
            "CASS_343_LARGE_SELECTION conversations={CONVERSATION_COUNT} messages={MESSAGE_COUNT} count_ms={} selection_ms={} rss_before={rss_before:?} rss_after={rss_after:?}",
            count_elapsed.as_millis(),
            selection_elapsed.as_millis()
        );
        assert_eq!(batch.conversations_in_batch, 64);
        assert_eq!(batch.inputs.len(), 64 * 29);
        assert_eq!(batch.total_conversations, 15_246);
        assert!(!batch.cursor_exhausted);
        assert!(
            batch.inputs.iter().all(|input| input.message_id > 1_250),
            "the durable nonzero message cursor must be applied before materialization"
        );
        assert!(
            count_elapsed < std::time::Duration::from_secs(30),
            "production-schema aggregate must not clone/execute and materialize per outer row"
        );
        assert!(
            selection_elapsed < std::time::Duration::from_secs(30),
            "64-conversation candidate selection must stay bounded on the 432k-message shape"
        );
        if let (Some(before), Some(after)) = (rss_before, rss_after) {
            assert!(
                after.saturating_sub(before) < 256 * 1024 * 1024,
                "bounded resume selection grew RSS by {} bytes",
                after.saturating_sub(before)
            );
        }
        Ok(())
    }

    #[test]
    fn canonical_embedding_batch_reports_unexhausted_cursor_at_sql_limit() -> Result<()> {
        let temp = tempdir()?;
        let db_path = temp.path().join("agent_search.db");
        let storage = FrankenStorage::open(&db_path)?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation("limit-first", "first limit semantic message"),
        )?;
        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation("limit-second", "second limit semantic message"),
        )?;

        let first = fetch_canonical_embedding_batch_inner(&storage, 0, 1, None)?;
        anyhow::ensure!(
            first.conversations_in_batch == 1,
            "wanted first batch to select 1 conversation, got {}",
            first.conversations_in_batch
        );
        anyhow::ensure!(
            !first.cursor_exhausted,
            "over-fetching one candidate should prove another conversation remains"
        );

        let second =
            fetch_canonical_embedding_batch_inner(&storage, first.last_conversation_id, 1, None)?;
        anyhow::ensure!(
            second.conversations_in_batch == 1,
            "wanted second batch to select 1 conversation, got {}",
            second.conversations_in_batch
        );
        anyhow::ensure!(
            second.cursor_exhausted,
            "the final page should report cursor exhaustion even when it exactly fills the requested limit"
        );
        Ok(())
    }

    #[test]
    fn canonical_embedding_visitor_replays_every_bounded_page() -> Result<()> {
        let temp = tempdir()?;
        let db_path = temp.path().join("agent_search.db");
        let storage = FrankenStorage::open(&db_path)?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation("visitor-first", "first visitor semantic message"),
        )?;
        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation("visitor-second", "second visitor semantic message"),
        )?;

        let mut contents = Vec::new();
        visit_packet_embedding_inputs_from_storage_with_limits(
            &storage,
            1,
            SemanticCheckpointCaps {
                max_messages: 1,
                max_bytes: 1,
            },
            |input| {
                contents.push(input.content);
                Ok(())
            },
        )?;

        assert_eq!(
            contents,
            [
                "first visitor semantic message",
                "second visitor semantic message"
            ]
        );
        Ok(())
    }

    #[test]
    fn checkpoint_caps_stop_at_whole_conversation_boundary() -> Result<()> {
        let temp = tempdir().unwrap();
        let db_path = temp.path().join("agent_search.db");
        let storage = FrankenStorage::open(&db_path)?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        for external_id in ["cap-first", "cap-second", "cap-third"] {
            storage.insert_conversation_tree(
                agent_id,
                None,
                &test_conversation_with_messages(
                    external_id,
                    vec![
                        Message {
                            id: None,
                            idx: 0,
                            role: MessageRole::User,
                            author: None,
                            created_at: Some(1_700_000_000_500),
                            content: format!("{external_id} user semantic text"),
                            extra_json: json!({}),
                            snippets: Vec::new(),
                        },
                        Message {
                            id: None,
                            idx: 1,
                            role: MessageRole::Agent,
                            author: None,
                            created_at: Some(1_700_000_000_600),
                            content: format!("{external_id} assistant semantic text"),
                            extra_json: json!({}),
                            snippets: Vec::new(),
                        },
                    ],
                ),
            )?;
        }

        let first_conversation_id: i64 = storage.raw().query_row_map(
            "SELECT MIN(id) FROM conversations",
            &[] as &[ParamValue],
            |row| row.get_typed(0),
        )?;
        let batch = fetch_canonical_embedding_batch_inner_with_caps(
            &storage,
            0,
            8,
            None,
            SemanticCheckpointCaps {
                max_messages: 3,
                max_bytes: 0,
            },
        )?;

        assert_eq!(batch.conversations_in_batch, 1);
        anyhow::ensure!(
            !batch.cursor_exhausted,
            "checkpoint caps that stop before the next whole conversation must not publish"
        );
        assert_eq!(batch.last_conversation_id, first_conversation_id);
        assert_eq!(batch.inputs.len(), 2);
        assert!(
            batch
                .inputs
                .iter()
                .all(|input| input.content.contains("cap-first"))
        );
        assert_eq!(batch.total_conversations, 3);
        Ok(())
    }

    #[test]
    fn semantic_catch_up_conversation_discovery_seeks_after_watermark() -> Result<()> {
        let temp = tempdir()?;
        let storage = FrankenStorage::open(&temp.path().join("semantic-catch-up.db"))?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        storage.raw().execute("PRAGMA foreign_keys = OFF")?;
        storage.raw().execute(&format!(
            "INSERT INTO conversations(id, agent_id, source_id, external_id, source_path)
             VALUES (10, {agent_id}, 'local', 'delta-first', '/tmp/delta-first.jsonl'),
                    (20, {agent_id}, 'local', 'delta-second', '/tmp/delta-second.jsonl'),
                    (30, {agent_id}, 'local', 'history-only', '/tmp/history-only.jsonl')"
        ))?;
        storage.raw().execute(
            "INSERT INTO messages(id, conversation_id, idx, role, content) VALUES
             (1, 30, 0, 'user', 'historical conversation'),
             (1000, 10, 0, 'user', 'at the watermark'),
             (1001, 20, 0, 'user', 'first appended prompt'),
             (1003, 10, 1, 'assistant', 'appended assistant answer'),
             (1004, 20, 1, 'tool', 'appended tool evidence'),
             (1005, 20, 2, 'system', ''),
             (1007, 999, 0, 'user', 'orphan must not become semantic evidence')",
        )?;

        let watermark = 1000_i64;
        let previous_sql = "SELECT DISTINCT m.conversation_id FROM messages m
                            WHERE m.id > ?1 ORDER BY m.conversation_id ASC";
        let previous_ids: Vec<i64> = storage.raw().query_map_collect(
            previous_sql,
            &[ParamValue::from(watermark)],
            |row| row.get_typed(0),
        )?;
        let selected = semantic_catch_up_conversation_ids(&storage, watermark)?;
        assert_eq!(selected, vec![10, 20, 999]);
        assert_eq!(
            selected, previous_ids,
            "discovery preserves ordered unique IDs"
        );

        let explain = |sql: &str| -> Result<Vec<(String, i64, i64)>> {
            Ok(storage.raw().query_map_collect(
                &format!("EXPLAIN {sql}"),
                &[ParamValue::from(watermark)],
                |row| Ok((row.get_typed(1)?, row.get_typed(2)?, row.get_typed(3)?)),
            )?)
        };
        let rootpage: i64 = storage.raw().query_row_map(
            "SELECT rootpage FROM sqlite_master WHERE name = 'messages'",
            &[],
            |row| row.get_typed(0),
        )?;
        let message_cursor = |opcodes: &[(String, i64, i64)]| {
            opcodes
                .iter()
                .find_map(|(op, p1, p2)| (op == "OpenRead" && *p2 == rootpage).then_some(*p1))
                .expect("discovery must open the canonical messages table")
        };
        let previous_plan = explain(previous_sql)?;
        let previous_cursor = message_cursor(&previous_plan);
        assert!(
            previous_plan
                .iter()
                .any(|(op, p1, _)| op == "Rewind" && *p1 == previous_cursor),
            "negative control must demonstrate the old historical scan: {previous_plan:?}"
        );

        let plan = explain(SEMANTIC_CATCH_UP_CONVERSATION_IDS_SQL)?;
        let cursor = message_cursor(&plan);
        assert!(
            plan.iter()
                .any(|(op, p1, _)| op == "SeekGT" && *p1 == cursor),
            "discovery must seek strictly past the watermark: {plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|(op, p1, _)| matches!(op.as_str(), "Rewind" | "Last") && *p1 == cursor),
            "discovery must not traverse historical messages: {plan:?}"
        );
        assert!(
            !plan.iter().any(|(op, _, _)| matches!(
                op.as_str(),
                "SorterOpen" | "OpenEphemeral" | "OpenAutoindex"
            )),
            "discovery must not materialize a SQL sort or DISTINCT table: {plan:?}"
        );

        let batch = packet_embedding_inputs_from_storage_since(&storage, watermark)?;
        // Discovery counts touched IDs as before; hydration excludes the orphan
        // and semantic projection excludes empty content, but retains its cursor.
        assert_eq!(batch.conversations_in_batch, 3);
        assert_eq!(batch.raw_max_message_id, Some(1005));
        assert_eq!(
            batch
                .inputs
                .iter()
                .map(|input| (input.message_id, input.chunk_idx))
                .collect::<Vec<_>>(),
            vec![(1003, 0), (1001, 0), (1004, 0)]
        );
        assert_eq!(
            batch
                .inputs
                .iter()
                .map(|input| (input.content.as_str(), input.role))
                .collect::<Vec<_>>(),
            vec![
                (
                    "appended assistant answer",
                    role_code_from_str("assistant").unwrap()
                ),
                ("first appended prompt", role_code_from_str("user").unwrap()),
                (
                    "appended tool evidence",
                    role_code_from_str("tool").unwrap()
                ),
            ]
        );
        assert!(
            batch
                .inputs
                .iter()
                .all(|input| input.agent_id == saturating_u32_from_i64(agent_id)
                    && input.source_id == crc32fast::hash(b"local"))
        );
        let empty = packet_embedding_inputs_from_storage_since(&storage, 1007)?;
        assert!(empty.inputs.is_empty());
        assert_eq!(empty.conversations_in_batch, 0);
        assert_eq!(empty.raw_max_message_id, None);

        storage.raw().execute_with_params(
            "INSERT INTO messages(id, conversation_id, idx, role, content)
             VALUES (?1, 20, 3, 'user', 'last representable message')",
            &[SqliteValue::Integer(i64::MAX)],
        )?;
        assert_eq!(
            semantic_catch_up_conversation_ids(&storage, i64::MAX - 1)?,
            vec![20]
        );
        assert!(semantic_catch_up_conversation_ids(&storage, i64::MAX)?.is_empty());
        let last = packet_embedding_inputs_from_storage_since(&storage, i64::MAX - 1)?;
        assert_eq!(last.conversations_in_batch, 1);
        assert_eq!(last.raw_max_message_id, Some(i64::MAX));
        assert_eq!(last.inputs.len(), 1);
        assert_eq!(last.inputs[0].message_id, i64::MAX as u64);
        assert_eq!(last.inputs[0].content, "last representable message");
        let past_last = packet_embedding_inputs_from_storage_since(&storage, i64::MAX)?;
        assert!(past_last.inputs.is_empty());
        assert_eq!(past_last.conversations_in_batch, 0);
        assert_eq!(past_last.raw_max_message_id, None);
        Ok(())
    }

    #[test]
    fn packet_embedding_inputs_from_storage_since_only_emits_new_canonical_messages() -> Result<()>
    {
        let temp = tempdir().unwrap();
        let db_path = temp.path().join("agent_search.db");
        let storage = FrankenStorage::open(&db_path)?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation_with_messages(
                "packet-delta",
                vec![
                    Message {
                        id: None,
                        idx: 0,
                        role: MessageRole::User,
                        author: None,
                        created_at: Some(1_700_000_000_500),
                        content: "existing semantic text".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 1,
                        role: MessageRole::Agent,
                        author: None,
                        created_at: Some(1_700_000_000_600),
                        content: "existing assistant text".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                ],
            ),
        )?;
        let watermark: i64 = storage.raw().query_row_map(
            "SELECT MAX(id) FROM messages",
            &[] as &[ParamValue],
            |row| row.get_typed(0),
        )?;

        storage.insert_conversation_tree(
            agent_id,
            None,
            &test_conversation_with_messages(
                "packet-delta",
                vec![
                    Message {
                        id: None,
                        idx: 0,
                        role: MessageRole::User,
                        author: None,
                        created_at: Some(1_700_000_000_500),
                        content: "existing semantic text".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 1,
                        role: MessageRole::Agent,
                        author: None,
                        created_at: Some(1_700_000_000_600),
                        content: "existing assistant text".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 2,
                        role: MessageRole::Agent,
                        author: None,
                        created_at: Some(1_700_000_000_700),
                        content: "new packet semantic text".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 3,
                        role: MessageRole::System,
                        author: None,
                        created_at: Some(1_700_000_000_800),
                        content: String::new(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                ],
            ),
        )?;

        let batch = packet_embedding_inputs_from_storage_since(&storage, watermark)?;

        assert_eq!(batch.conversations_in_batch, 1);
        assert_eq!(batch.inputs.len(), 1);
        assert_eq!(batch.inputs[0].content, "new packet semantic text");
        assert_eq!(
            batch.inputs[0].role,
            role_code_from_str("assistant").unwrap()
        );
        let normalized_source_id =
            normalized_index_source_id(Some("remote-laptop"), None, Some("builder-host"));
        assert_eq!(
            batch.inputs[0].source_id,
            crc32fast::hash(normalized_source_id.as_bytes())
        );
        let expected_raw_max_id: i64 = storage.raw().query_row_map(
            "SELECT MAX(id) FROM messages",
            &[] as &[ParamValue],
            |row| row.get_typed(0),
        )?;
        assert_eq!(batch.raw_max_message_id, Some(expected_raw_max_id));
        Ok(())
    }

    #[test]
    fn packet_catch_up_emits_expected_semantic_docs_after_watermark() -> Result<()> {
        let temp = tempdir().unwrap();
        let db_path = temp.path().join("agent_search.db");
        let storage = FrankenStorage::open(&db_path)?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let workspace_id = storage.ensure_workspace(Path::new("/tmp/workspace"), None)?;

        storage.insert_conversation_tree(
            agent_id,
            Some(workspace_id),
            &test_conversation_with_messages(
                "legacy-packet-semantics",
                vec![
                    Message {
                        id: None,
                        idx: 0,
                        role: MessageRole::User,
                        author: None,
                        created_at: Some(1_700_000_000_500),
                        content: "before watermark".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 1,
                        role: MessageRole::Agent,
                        author: None,
                        created_at: Some(1_700_000_000_600),
                        content: "before watermark assistant".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                ],
            ),
        )?;

        let watermark: i64 = storage.raw().query_row_map(
            "SELECT MAX(id) FROM messages",
            &[] as &[ParamValue],
            |row| row.get_typed(0),
        )?;

        storage.insert_conversation_tree(
            agent_id,
            Some(workspace_id),
            &test_conversation_with_messages(
                "legacy-packet-semantics",
                vec![
                    Message {
                        id: None,
                        idx: 0,
                        role: MessageRole::User,
                        author: None,
                        created_at: Some(1_700_000_000_500),
                        content: "before watermark".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 1,
                        role: MessageRole::Agent,
                        author: None,
                        created_at: Some(1_700_000_000_600),
                        content: "before watermark assistant".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 2,
                        role: MessageRole::Agent,
                        author: None,
                        created_at: Some(1_700_000_000_700),
                        content: "after watermark assistant".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 3,
                        role: MessageRole::System,
                        author: None,
                        created_at: Some(1_700_000_000_800),
                        content: String::new(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                ],
            ),
        )?;
        storage.insert_conversation_tree(
            agent_id,
            Some(workspace_id),
            &test_conversation_with_messages(
                "legacy-packet-semantics-second-conv",
                vec![
                    Message {
                        id: None,
                        idx: 0,
                        role: MessageRole::Tool,
                        author: None,
                        created_at: Some(1_700_000_000_900),
                        content: "after watermark tool".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 1,
                        role: MessageRole::System,
                        author: None,
                        created_at: Some(1_700_000_001_000),
                        content: String::new(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                ],
            ),
        )?;

        let packet_batch = packet_embedding_inputs_from_storage_since(&storage, watermark)?;
        let normalized_source_id =
            normalized_index_source_id(Some("remote-laptop"), None, Some("builder-host"));
        let source_id_hash = crc32fast::hash(normalized_source_id.as_bytes());
        let expected = vec![
            ComparableSemanticInput {
                message_id: u64::try_from(watermark + 1).unwrap(),
                created_at_ms: 1_700_000_000_700,
                agent_id: u32::try_from(agent_id).unwrap(),
                workspace_id: u32::try_from(workspace_id).unwrap(),
                source_id: source_id_hash,
                role: role_code_from_str("assistant").unwrap(),
                content: "after watermark assistant".to_string(),
            },
            ComparableSemanticInput {
                message_id: u64::try_from(watermark + 3).unwrap(),
                created_at_ms: 1_700_000_000_900,
                agent_id: u32::try_from(agent_id).unwrap(),
                workspace_id: u32::try_from(workspace_id).unwrap(),
                source_id: source_id_hash,
                role: role_code_from_str("tool").unwrap(),
                content: "after watermark tool".to_string(),
            },
        ];

        assert_eq!(comparable_semantic_inputs(packet_batch.inputs), expected);
        assert_eq!(packet_batch.conversations_in_batch, 2);
        assert_eq!(packet_batch.raw_max_message_id, Some(watermark + 4));
        Ok(())
    }

    #[test]
    fn packet_embedding_inputs_for_message_ids_matches_since_selection() -> Result<()> {
        let temp = tempdir().unwrap();
        let db_path = temp.path().join("agent_search.db");
        let storage = FrankenStorage::open(&db_path)?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let workspace_id = storage.ensure_workspace(Path::new("/tmp/workspace"), None)?;

        storage.insert_conversation_tree(
            agent_id,
            Some(workspace_id),
            &test_conversation_with_messages(
                "selected-vs-since",
                vec![
                    Message {
                        id: None,
                        idx: 0,
                        role: MessageRole::User,
                        author: None,
                        created_at: Some(1_700_000_100_100),
                        content: "before watermark".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 1,
                        role: MessageRole::Agent,
                        author: None,
                        created_at: Some(1_700_000_100_200),
                        content: "before watermark assistant".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                ],
            ),
        )?;

        let watermark: i64 = storage.raw().query_row_map(
            "SELECT MAX(id) FROM messages",
            &[] as &[ParamValue],
            |row| row.get_typed(0),
        )?;

        storage.insert_conversation_tree(
            agent_id,
            Some(workspace_id),
            &test_conversation_with_messages(
                "selected-vs-since",
                vec![
                    Message {
                        id: None,
                        idx: 0,
                        role: MessageRole::User,
                        author: None,
                        created_at: Some(1_700_000_100_100),
                        content: "before watermark".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 1,
                        role: MessageRole::Agent,
                        author: None,
                        created_at: Some(1_700_000_100_200),
                        content: "before watermark assistant".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 2,
                        role: MessageRole::Tool,
                        author: None,
                        created_at: Some(1_700_000_100_300),
                        content: "after watermark tool".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 3,
                        role: MessageRole::System,
                        author: None,
                        created_at: Some(1_700_000_100_400),
                        content: String::new(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                ],
            ),
        )?;
        storage.insert_conversation_tree(
            agent_id,
            Some(workspace_id),
            &test_conversation_with_messages(
                "selected-vs-since-second",
                vec![Message {
                    id: None,
                    idx: 0,
                    role: MessageRole::Agent,
                    author: None,
                    created_at: Some(1_700_000_100_500),
                    content: "after watermark assistant".to_string(),
                    extra_json: json!({}),
                    snippets: Vec::new(),
                }],
            ),
        )?;

        let since_batch = packet_embedding_inputs_from_storage_since(&storage, watermark)?;
        let conversation_ids: Vec<i64> = storage.raw().query_map_collect(
            "SELECT DISTINCT conversation_id
             FROM messages
             WHERE id > ?1
             ORDER BY conversation_id ASC",
            &[ParamValue::from(watermark)],
            |row| row.get_typed(0),
        )?;
        let selected_message_ids: HashSet<i64> = storage
            .raw()
            .query_map_collect(
                "SELECT id
                 FROM messages
                 WHERE id > ?1
                 ORDER BY id ASC",
                &[ParamValue::from(watermark)],
                |row| row.get_typed(0),
            )?
            .into_iter()
            .collect();
        let selected_inputs = packet_embedding_inputs_from_storage_for_message_ids(
            &storage,
            &conversation_ids,
            &selected_message_ids,
        )?;

        assert_eq!(
            comparable_semantic_inputs(selected_inputs),
            comparable_semantic_inputs(since_batch.inputs)
        );
        Ok(())
    }

    #[test]
    fn default_batch_size_uses_new_value() {
        // The test setup must not leak a caller-provided CASS_SEMANTIC_BATCH_SIZE
        // override, which would mask the constant bump we're asserting on.
        let _guard = EnvVarGuard::remove("CASS_SEMANTIC_BATCH_SIZE");
        let indexer = SemanticIndexer::new("hash", None).unwrap();
        assert_eq!(indexer.batch_size(), DEFAULT_SEMANTIC_BATCH_SIZE);
    }

    #[test]
    fn semantic_watchdog_and_checkpoint_caps_have_derived_defaults() {
        let _warn = EnvVarGuard::remove("CASS_SEMANTIC_EMBED_BATCH_WARN_AFTER_MS");
        let _fail = EnvVarGuard::remove("CASS_SEMANTIC_EMBED_BATCH_FAIL_AFTER_MS");
        let _messages = EnvVarGuard::remove("CASS_SEMANTIC_MAX_MESSAGES_PER_CHECKPOINT");
        let _bytes = EnvVarGuard::remove("CASS_SEMANTIC_MAX_BYTES_PER_CHECKPOINT");

        assert_eq!(
            resolved_semantic_embed_batch_warn_after_ms(),
            DEFAULT_SEMANTIC_EMBED_BATCH_WARN_AFTER_MS
        );
        assert_eq!(
            resolved_semantic_embed_batch_fail_after_ms(),
            DEFAULT_SEMANTIC_EMBED_BATCH_FAIL_AFTER_MS
        );
        assert_eq!(
            SemanticCheckpointCaps::from_env(),
            SemanticCheckpointCaps {
                max_messages: DEFAULT_SEMANTIC_MAX_MESSAGES_PER_CHECKPOINT,
                max_bytes: DEFAULT_SEMANTIC_MAX_BYTES_PER_CHECKPOINT,
            }
        );
    }

    #[test]
    fn gh599_embed_batch_char_budget_disables_onnx_cap_for_external_by_default() {
        let _budget = EnvVarGuard::remove("CASS_SEMANTIC_EMBED_BATCH_CHAR_BUDGET");
        let external_id = format!("external-v1-384-{}", "a".repeat(64));

        assert_eq!(
            resolved_semantic_embed_batch_char_budget_for_embedder("minilm-384"),
            DEFAULT_SEMANTIC_EMBED_BATCH_CHAR_BUDGET
        );
        assert_eq!(
            resolved_semantic_embed_batch_char_budget_for_embedder("fnv1a-384"),
            DEFAULT_SEMANTIC_EMBED_BATCH_CHAR_BUDGET
        );
        assert_eq!(
            resolved_semantic_embed_batch_char_budget_for_embedder(&external_id),
            0,
            "external HTTP embedders must not default to the local-ONNX 16 KiB char cap"
        );

        let _override = EnvVarGuard::set("CASS_SEMANTIC_EMBED_BATCH_CHAR_BUDGET", "4096");
        assert_eq!(
            resolved_semantic_embed_batch_char_budget_for_embedder(&external_id),
            4096,
            "explicit CASS_SEMANTIC_EMBED_BATCH_CHAR_BUDGET overrides must still apply"
        );
        assert_eq!(
            resolved_semantic_embed_batch_char_budget_for_embedder("minilm-384"),
            4096
        );
    }

    #[test]
    fn parallel_prep_enabled_reuses_truthy_env_parser() {
        for (value, expected) in [
            ("1", true),
            ("true", true),
            (" YeS ", true),
            ("on", true),
            ("0", false),
            ("false", false),
            ("off", false),
        ] {
            let _guard = EnvVarGuard::set("CASS_SEMANTIC_PREP_PARALLEL", value);
            assert_eq!(parallel_prep_enabled(), expected, "env value {value:?}");
        }

        let _guard = EnvVarGuard::remove("CASS_SEMANTIC_PREP_PARALLEL");
        assert!(!parallel_prep_enabled());
    }

    #[test]
    fn saturating_u64_from_usize_covers_bounds() {
        assert_eq!(saturating_u64_from_usize(0), 0);
        assert_eq!(saturating_u64_from_usize(42), 42);
        assert_eq!(
            saturating_u64_from_usize(usize::MAX),
            u64::try_from(usize::MAX).unwrap_or(u64::MAX)
        );
    }

    /// `coding_agent_session_search-ibuuh.32` (sink #3 equivalence gate):
    /// the packet-driven `semantic_inputs_from_packets` helper must
    /// produce the same `EmbeddingInput` list a fresh storage replay
    /// returns for the same canonical corpus. Once this passes, callers
    /// that already hold packets (rebuild pipeline, salvage replay,
    /// repair flows) can drive the semantic preparation consumer
    /// without a second canonical-row round-trip.
    #[test]
    fn issue_342_semantic_replay_reports_progress_and_matches_packets() -> Result<()> {
        let temp = tempdir().unwrap();
        let db_path = temp.path().join("agent_search.db");
        let storage = FrankenStorage::open(&db_path)?;

        let agent_id_codex = storage.ensure_agent(&Agent {
            id: None,
            slug: "codex".to_string(),
            name: "Codex".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let agent_id_claude = storage.ensure_agent(&Agent {
            id: None,
            slug: "claude_code".to_string(),
            name: "Claude Code".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let workspace_id =
            storage.ensure_workspace(Path::new("/tmp/semantic-equivalence-ws"), None)?;

        // Two conversations on different agents, mixed roles, including
        // an empty-content system message that the semantic projection
        // must filter (matches the legacy storage replay).
        storage.insert_conversation_tree(
            agent_id_codex,
            Some(workspace_id),
            &test_conversation_with_messages(
                "packet-equiv-1",
                vec![
                    Message {
                        id: None,
                        idx: 0,
                        role: MessageRole::User,
                        author: None,
                        created_at: Some(1_700_000_000_500),
                        content: "first user prompt".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 1,
                        role: MessageRole::Agent,
                        author: None,
                        created_at: Some(1_700_000_000_600),
                        content: "first assistant reply".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 2,
                        role: MessageRole::System,
                        author: None,
                        created_at: Some(1_700_000_000_700),
                        // Empty content is filtered by both paths.
                        content: String::new(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                ],
            ),
        )?;
        storage.insert_conversation_tree(
            agent_id_claude,
            Some(workspace_id),
            &test_conversation_with_messages(
                "packet-equiv-2",
                vec![
                    Message {
                        id: None,
                        idx: 0,
                        role: MessageRole::Tool,
                        author: Some("ripgrep".to_string()),
                        created_at: Some(1_700_000_001_500),
                        content: "tool output line".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 1,
                        role: MessageRole::Agent,
                        author: None,
                        created_at: Some(1_700_000_001_600),
                        content: "second assistant reply".to_string(),
                        extra_json: json!({}),
                        snippets: Vec::new(),
                    },
                ],
            ),
        )?;

        // Legacy path: the storage-driven replay that the rebuild
        // pipeline currently uses.
        let mut replay_progress = Vec::new();
        let storage_inputs =
            packet_embedding_inputs_from_storage_with_progress(&storage, |current, total| {
                replay_progress.push((current, total))
            })?;
        assert_eq!(replay_progress.last(), Some(&(2, 2)));

        // Packet-driven path: re-fetch the canonical envelopes (so we
        // get the storage-internal agent/workspace ids the rebuild path
        // would normally pair with packets), then convert those rows
        // into ConversationPackets via canonical replay and feed them
        // through `semantic_inputs_from_packets`.
        let conversation_ids: Vec<i64> = storage.raw().query_map_collect(
            "SELECT DISTINCT m.conversation_id
             FROM messages m
             JOIN conversations c ON c.id = m.conversation_id
             ORDER BY m.conversation_id ASC",
            &[] as &[ParamValue],
            |row| row.get_typed(0),
        )?;
        let envelopes = fetch_canonical_embedding_conversations(&storage, &conversation_ids)?;
        let mut grouped_messages =
            storage.fetch_messages_for_lexical_rebuild_batch(&conversation_ids, None, None)?;
        let mut packets: Vec<ConversationPacket> = Vec::with_capacity(envelopes.len());
        let mut contexts: Vec<SemanticPacketContext> = Vec::with_capacity(envelopes.len());
        for envelope in &envelopes {
            let messages = grouped_messages
                .remove(&envelope.conversation_id)
                .unwrap_or_default();
            let provenance = canonical_embedding_packet_provenance(envelope);
            let canonical = canonical_embedding_conversation(envelope, &provenance, messages);
            packets.push(ConversationPacket::from_canonical_replay(
                &canonical, provenance,
            ));
            contexts.push(SemanticPacketContext {
                conversation_id: envelope.conversation_id,
                agent_id: saturating_u32_from_i64(envelope.agent_id),
                workspace_id: saturating_u32_from_i64(envelope.workspace_id.unwrap_or(0)),
            });
        }
        let packet_inputs = semantic_inputs_from_packets(&packets, &contexts)?;

        // The two paths must produce the same EmbeddingInput list
        // (sortable comparison normalizes ordering across the two
        // helpers' iteration orders).
        assert!(
            !storage_inputs.is_empty(),
            "fixture should produce non-empty semantic inputs (sanity)"
        );
        assert_eq!(
            comparable_semantic_inputs(storage_inputs.clone()),
            comparable_semantic_inputs(packet_inputs.clone()),
            "packet-driven semantic preparation must match storage replay byte-for-byte"
        );

        // Sanity-pin a couple of contract details so a regression in
        // either path (e.g. role normalization or empty-content
        // filtering) trips a clear assertion rather than a generic
        // length mismatch.
        let storage_count = storage_inputs.len();
        let packet_count = packet_inputs.len();
        assert_eq!(
            storage_count, packet_count,
            "storage and packet semantic input counts must agree exactly"
        );
        // Empty-content system message must NOT appear in the output.
        assert!(
            packet_inputs.iter().all(|input| !input.content.is_empty()),
            "empty content must be filtered by the packet semantic projection"
        );
        // The remote-host source_id pins the cross-path provenance hash.
        let normalized_source_id =
            normalized_index_source_id(Some("remote-laptop"), None, Some("builder-host"));
        let expected_hash = crc32fast::hash(normalized_source_id.as_bytes());
        assert!(
            packet_inputs
                .iter()
                .all(|input| input.source_id == expected_hash),
            "every emitted EmbeddingInput must hash provenance via the packet's normalized source_id"
        );

        Ok(())
    }

    /// Length-mismatch defense: if a caller hands `semantic_inputs_from_packets`
    /// a packet/context slice pair of different lengths, the helper must
    /// return an error rather than silently mis-correlating ids. Pinning
    /// this is part of the bead's "shadow / compare mode plus explicit
    /// kill-switch" acceptance language.
    #[test]
    fn semantic_inputs_from_packets_rejects_length_mismatch() {
        let provenance = ConversationPacketProvenance::local();
        let canonical = test_conversation("packet-mismatch", "hello");
        let packet = ConversationPacket::from_canonical_replay(&canonical, provenance);
        let result = semantic_inputs_from_packets(&[packet], &[]);
        assert!(
            result.is_err(),
            "expected error on packet/context length mismatch"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("length mismatch"),
            "error should mention length mismatch, got: {err}"
        );
    }
}

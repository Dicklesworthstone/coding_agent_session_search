//! Durable lexical recovery across ordinary canonical archive growth (GH #496).
//!
//! A saved cursor is not evidence that an old conversation is unchanged. Pin
//! the candidate's native committed snapshot, stream the canonical archive in
//! bounded batches, and compare every retained document's complete projection.
//! Only missing identities are indexed. Every old live document must be seen
//! exactly once; an edit, deletion or identity move refuses this candidate.
//! The expensive index work survives another interruption, while the next
//! attempt repeats the bounded audit instead of trusting a stale cursor.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::sync_channel;
use std::time::Instant;
#[cfg(unix)]
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, ensure};
use frankensearch::quill::cass::CassDocumentRef;
use rayon::{ThreadPool, ThreadPoolBuilder, prelude::*};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::lexical_reconcile::canary::exact::{ContentMatch, PublishedSnapshot};
use super::lexical_reconcile::snapshot::CanonicalSnapshot;
use super::{
    IndexingProgress, LexicalRebuildConversationPacket, LexicalRebuildEquivalenceAccumulator,
    LexicalRebuildExecutionMode, LexicalRebuildOutcome, LexicalRebuildPipelineRuntimeSnapshot,
    LexicalRebuildState, StreamingBatchFlowReservation, StreamingByteLimiter,
};
use crate::connectors::source_dependencies::observation::file_observation;
use crate::model::types::Message;
use crate::search::tantivy::{SCHEMA_HASH, TantivyIndex};
use crate::sources::provenance::SourceKind;
use crate::storage::sqlite::{FrankenStorage, LexicalRebuildConversationRow};

const BINDING_VERSION: u32 = 1;
const MAX_BATCH_MESSAGES: usize = 16_384;
const MAX_BATCH_BYTES: usize = 64 * 1024 * 1024;
/// Batches a read-only audit may queue between reading and checking. Their
/// text is bounded separately, by the size of one batch.
const MAX_BATCHES_READ_AHEAD: usize = 32;
const MAX_COMPLETED_ARTIFACT_BYTES: u64 = 1024 * 1024;

/// Separate stable archive identity from its changing DB/WAL write epoch.
/// Budgets may change on retry; projection semantics may not.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    version: u32,
    archive_identity: Value,
    schema_hash: String,
    packet_version: u32,
    content_cap_bytes: usize,
}

/// Every check of a saved binding against a fresh capture compares through
/// this. The Unix device number alone may differ (GH #615): btrfs gives a
/// subvolume a new anonymous device number each time it is mounted, and other
/// mounts can be renumbered too, so a reboot made a verified index
/// incompatible and every `search --no-maintenance` refuse. GH #536 made the
/// same call for source observations. The inode and birth time still pin the
/// file: an archive restored or copied to the path has a new inode or a new
/// birth time. Without a recorded birth time the device stays part of the
/// identity.
impl PartialEq for Binding {
    fn eq(&self, other: &Self) -> bool {
        self.version == other.version
            && self.schema_hash == other.schema_hash
            && self.packet_version == other.packet_version
            && self.content_cap_bytes == other.content_cap_bytes
            && same_archive(&self.archive_identity, &other.archive_identity)
    }
}

impl Eq for Binding {}

fn same_archive(left: &Value, right: &Value) -> bool {
    if left == right {
        return true;
    }
    let without_device = |identity: &Value| {
        let mut identity = identity.as_object()?.clone();
        identity.remove("device")?;
        (identity.get("platform")?.as_str()? == "unix" && identity.get("created_ns")?.is_string())
            .then_some(identity)
    };
    without_device(left).is_some_and(|left| without_device(right) == Some(left))
}

impl Binding {
    pub(super) fn capture(db_path: &Path) -> Result<Option<Self>> {
        let path = crate::normalize_path_identity(db_path);
        let metadata = fs::metadata(&path).with_context(|| {
            format!(
                "reading lexical recovery archive identity {}",
                path.display()
            )
        })?;
        ensure!(
            metadata.is_file(),
            "lexical recovery archive is not a regular file"
        );
        #[cfg(unix)]
        let archive_identity = {
            use std::os::unix::fs::MetadataExt;
            let created = metadata
                .created()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|time| time.as_nanos().to_string());
            Some(serde_json::json!({
                "platform": "unix", "device": metadata.dev(), "inode": metadata.ino(),
                "created_ns": created,
            }))
        };
        #[cfg(windows)]
        let archive_identity = file_observation(&path).and_then(|observation| {
            let native = observation.get("windows")?;
            Some(serde_json::json!({
                "platform": "windows",
                "volume_serial": native.get("volume_serial")?.as_u64()?,
                "file_id": native.get("file_id")?.as_str()?,
                "creation_time_100ns": native.get("creation_time_100ns")?.as_str()?,
            }))
        });
        #[cfg(not(any(unix, windows)))]
        let archive_identity: Option<Value> = None;
        Ok(archive_identity.map(|archive_identity| Self {
            version: BINDING_VERSION,
            archive_identity,
            schema_hash: SCHEMA_HASH.to_string(),
            packet_version: super::LEXICAL_REBUILD_PACKET_VERSION,
            content_cap_bytes: crate::storage::sqlite::lexical_max_message_content_bytes()
                .min(i32::MAX as usize),
        }))
    }

    pub(super) fn matches(&self, db_path: &Path) -> bool {
        Self::capture(db_path).ok().flatten().as_ref() == Some(self)
    }
}

/// Missing evidence never authorizes a cursor. Explicit v3 staged candidates
/// from older versions may be adopted only by the same complete native audit.
/// Their prior file lineage is unknown; the audit proves equivalence to the
/// current archive before that identity is bound for subsequent retries.
pub(super) fn eligible(state: &LexicalRebuildState, db_path: &Path) -> bool {
    checked_eligible(state, db_path).unwrap_or(false)
}

/// Mutation-capable admission must distinguish incompatible evidence from an
/// unavailable source. The conservative boolean wrapper is only for preflight;
/// treating a temporary stat failure as incompatibility would quarantine a
/// perfectly reusable candidate before the archive could be restored.
pub(super) fn checked_eligible(state: &LexicalRebuildState, db_path: &Path) -> Result<bool> {
    if !state.is_incomplete()
        || state.version != super::LEXICAL_REBUILD_STATE_VERSION
        || state.schema_hash != SCHEMA_HASH
        || !super::lexical_rebuild_page_size_is_compatible(state.page_size)
        || !matches!(
            state.effective_execution_mode(),
            LexicalRebuildExecutionMode::StagedSingleIndex
                | LexicalRebuildExecutionMode::StagedVerifiedReplay
        )
        || (state.resume_binding.is_none()
            && state.execution_mode != Some(LexicalRebuildExecutionMode::StagedSingleIndex))
    {
        return Ok(false);
    }
    // Establish source availability before comparing normalized paths. A
    // missing or unreadable symlink target can otherwise appear to change
    // archive identity.
    let current_binding = Binding::capture(db_path)?
        .context("stable archive identity is unavailable; candidate retained")?;
    Ok(
        crate::stored_path_identity_matches(&state.db.db_path, db_path)
            && state
                .resume_binding
                .as_ref()
                .is_none_or(|saved| saved == &current_binding),
    )
}

/// Only this class permits the caller to quarantine and rebuild once. I/O
/// errors and a moving canonical epoch retain the candidate for another try.
#[derive(Debug, thiserror::Error)]
#[error("lexical recovery candidate is incompatible: {reason}")]
pub(super) struct Incompatible {
    reason: String,
}

fn incompatible(reason: impl Into<String>) -> anyhow::Error {
    Incompatible {
        reason: reason.into(),
    }
    .into()
}

fn candidate_failure(error: anyhow::Error, context: &str) -> anyhow::Error {
    // Missing/truncated/corrupt durable evidence cannot authorize reuse. A
    // permission, lock, device or allocation failure says nothing about that
    // evidence and must leave it available for another attempt.
    if super::error_is_out_of_memory(&error)
        || error.chain().any(|cause| {
            cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
                !matches!(
                    io.kind(),
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::InvalidData
                        | std::io::ErrorKind::UnexpectedEof
                )
            })
        })
    {
        return error.context(format!("{context}; candidate retained"));
    }
    incompatible(format!("{context}: {error:#}"))
}

#[derive(Debug, thiserror::Error)]
#[error("canonical archive changed during lexical recovery; durable candidate retained for retry")]
pub(super) struct SourceChanged;

/// A concurrent native publication does not prove the retained candidate is
/// corrupt. Keep it for another complete audit, without attaching this run's
/// content proof to a generation that this run never examined.
#[derive(Debug, thiserror::Error)]
#[error("native lexical generation changed during recovery; durable candidate retained for retry")]
pub(super) struct CandidateChanged;

fn verify_candidate_generation(index_path: &Path, fingerprint: &str) -> Result<()> {
    if super::index_meta_fingerprint(index_path)?.as_deref() != Some(fingerprint) {
        return Err(CandidateChanged.into());
    }
    Ok(())
}

/// Physical write evidence brackets the source snapshot and publication.
/// Exclude SHM: ordinary readers legitimately update that coordination file.
/// Completed checkpoints persist this evidence to refuse reuse after even a
/// same-count edit. It never authorizes skipping the next incomplete audit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArchiveEpoch {
    database: Value,
    wal: Value,
}

impl ArchiveEpoch {
    pub(crate) fn capture(db_path: &Path) -> Result<Self> {
        let db_path = crate::normalize_path_identity(db_path);
        let database = epoch_file_observation(&db_path)
            .context("cannot establish canonical archive write epoch; candidate retained")?;
        ensure!(
            database.get("absent").and_then(Value::as_bool) != Some(true),
            "canonical archive is missing; candidate retained"
        );
        let wal = epoch_file_observation(&crate::storage::sqlite::database_sidecar_path(
            &db_path, "-wal",
        ))
        .context("cannot establish canonical WAL write epoch; candidate retained")?;
        Ok(Self { database, wal })
    }

    pub(crate) fn verify(&self, db_path: &Path) -> Result<()> {
        if *self != Self::capture(db_path)? {
            return Err(SourceChanged.into());
        }
        Ok(())
    }
}

fn epoch_file_observation(path: &Path) -> Option<Value> {
    if path.to_str().is_some() {
        return file_observation(path);
    }
    // The shared source-ledger helper needs a JSON path string and refuses
    // non-Unicode names. Epoch evidence is always checked against the same
    // caller's archive path, so its Unix fallback needs only native metadata.
    // Never collapse distinct names through a lossy string conversion.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match fs::metadata(path) {
            Ok(metadata) => Some(serde_json::json!({
                "size": metadata.len(),
                "mtime_ns": metadata.modified().ok()?.duration_since(UNIX_EPOCH)
                    .ok()?.as_nanos().to_string(),
                "device": metadata.dev(),
                "inode": metadata.ino(),
                "ctime": [metadata.ctime(), metadata.ctime_nsec()],
            })),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Some(serde_json::json!({"absent": true}))
            }
            Err(_) => None,
        }
    }
    #[cfg(not(unix))]
    None
}

/// Deterministic in-process fault/visibility seams, also useful to tests that
/// mutate canonical storage without sharing the indexer's own write lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) enum Event {
    BeforeCandidateAdmission,
    CanonicalMessage {
        conversation_id: i64,
        message_idx: i64,
    },
    CommittedBatch {
        indexed_docs: usize,
    },
    CandidateReleased,
    BeforePublication,
}

pub(super) fn run(
    db_path: &Path,
    data_dir: &Path,
    index_path: &Path,
    state: LexicalRebuildState,
    progress: Option<Arc<IndexingProgress>>,
    progress_bump: Option<Arc<AtomicI64>>,
) -> Result<LexicalRebuildOutcome> {
    run_inner(
        db_path,
        data_dir,
        index_path,
        state,
        progress,
        progress_bump,
        &mut |_| Ok(()),
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn run_with_observer(
    db_path: &Path,
    data_dir: &Path,
    index_path: &Path,
    state: LexicalRebuildState,
    progress: Option<Arc<IndexingProgress>>,
    progress_bump: Option<Arc<AtomicI64>>,
    mut observer: impl FnMut(Event) -> Result<()>,
) -> Result<LexicalRebuildOutcome> {
    run_inner(
        db_path,
        data_dir,
        index_path,
        state,
        progress,
        progress_bump,
        &mut observer,
    )
}

/// Reuse completed work only through unchanged source/native evidence or a
/// full read-only equivalence audit. Bookkeeping and WAL relocation may change
/// a physical epoch without changing indexed content: audit that content,
/// never renew an epoch across an unverified write interval.
pub(super) fn revalidate_completed(
    db_path: &Path,
    index_path: &Path,
    state: LexicalRebuildState,
    progress: Option<Arc<IndexingProgress>>,
    progress_bump: Option<Arc<AtomicI64>>,
) -> Result<Option<LexicalRebuildOutcome>> {
    completed_audit_result(revalidate_completed_inner(
        db_path,
        index_path,
        state,
        progress,
        progress_bump,
        &mut |_| Ok(()),
    ))
}

/// Certify the generation only after the index run has finished every database
/// write and its final WAL checkpoint. Even metadata-only writes invalidate a
/// physical epoch; copying that newer epoch into a count-only checkpoint would
/// also hide same-count canonical edits. Reuse the complete read-only audit to
/// bind the settled archive to the actual published documents instead.
///
/// The caller must release its lexical writer and close its canonical storage
/// first. Incomplete rebuilds keep their recovery state and are never promoted
/// by this finalization step.
pub(super) fn certify_after_index(
    db_path: &Path,
    index_path: &Path,
    allow_full_audit: bool,
    progress: Option<Arc<IndexingProgress>>,
    progress_bump: Option<Arc<AtomicI64>>,
) -> Result<bool> {
    certify_after_index_outcome(
        db_path,
        index_path,
        allow_full_audit,
        progress,
        progress_bump,
    )
    .map(Certification::is_certified)
}

/// How [`certify_after_index`] left the completed generation, so an index run
/// can report why its lexical status is (or is not) certified (GH #603).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Certification {
    /// No completed generation exists to certify.
    NoCompletedGeneration,
    /// The archive's physical epoch still matches the certified one.
    Current,
    /// The archive changed; the read-only content audit ran and renewed it.
    Renewed,
    /// The archive changed; the content audit ran but did not renew it.
    AuditNotRenewed,
    /// The archive changed and the caller's policy skipped the content audit.
    AuditSkipped,
}

impl Certification {
    pub(super) fn is_certified(self) -> bool {
        matches!(self, Self::Current | Self::Renewed)
    }
}

pub(super) fn certify_after_index_outcome(
    db_path: &Path,
    index_path: &Path,
    allow_full_audit: bool,
    progress: Option<Arc<IndexingProgress>>,
    progress_bump: Option<Arc<AtomicI64>>,
) -> Result<Certification> {
    let Some(state) = super::load_lexical_rebuild_state(index_path)? else {
        return Ok(Certification::NoCompletedGeneration);
    };
    if !state.completed {
        return Ok(Certification::NoCompletedGeneration);
    }
    if super::completed_lexical_checkpoint_freshness_for_state(index_path, db_path, &state)?
        == super::LexicalCheckpointFreshness::Current
    {
        return Ok(Certification::Current);
    }
    // Routine indexing on a large archive must retain its existing bounded
    // maintenance policy. A deferred audit leaves freshness unverified; it
    // never copies the current epoch onto unexamined content.
    if !allow_full_audit {
        return Ok(Certification::AuditSkipped);
    }
    Ok(
        if revalidate_completed(db_path, index_path, state, progress, progress_bump)?.is_some() {
            Certification::Renewed
        } else {
            Certification::AuditNotRenewed
        },
    )
}

#[cfg(test)]
pub(super) fn revalidate_completed_with_observer(
    db_path: &Path,
    index_path: &Path,
    state: LexicalRebuildState,
    progress: Option<Arc<IndexingProgress>>,
    progress_bump: Option<Arc<AtomicI64>>,
    mut observer: impl FnMut(Event) -> Result<()>,
) -> Result<Option<LexicalRebuildOutcome>> {
    completed_audit_result(revalidate_completed_inner(
        db_path,
        index_path,
        state,
        progress,
        progress_bump,
        &mut observer,
    ))
}

fn completed_audit_result(
    result: Result<Option<LexicalRebuildOutcome>>,
) -> Result<Option<LexicalRebuildOutcome>> {
    match result {
        Err(error) if error.is::<Incompatible>() => {
            tracing::info!(reason = %format!("{error:#}"),
                "completed lexical generation differs from canonical content; fresh rebuild required");
            Ok(None)
        }
        other => other,
    }
}

/// These small sidecars must agree before a completed checkpoint can use the
/// unchanged-source shortcut. Missing, malformed or oversized sidecars ask for
/// a full audit, whose verified evidence repairs the pair before completion.
/// Do not let a corrupt artifact turn admission into an unbounded allocation
/// or a blocking special-file read.
pub(crate) fn read_completed_artifact<T: serde::de::DeserializeOwned>(
    path: &Path,
) -> Result<Option<T>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("inspecting completed lexical artifact {}", path.display())
            });
        }
    };
    if !metadata.is_file() || metadata.len() > MAX_COMPLETED_ARTIFACT_BYTES {
        return Ok(None);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("opening completed lexical artifact {}", path.display()));
        }
    };
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(MAX_COMPLETED_ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading completed lexical artifact {}", path.display()))?;
    if bytes.len() as u64 > MAX_COMPLETED_ARTIFACT_BYTES {
        return Ok(None);
    }
    Ok(serde_json::from_slice(&bytes).ok())
}

fn completed_artifacts_match(index_path: &Path, state: &LexicalRebuildState) -> Result<bool> {
    use super::lexical_generation::{
        LEXICAL_GENERATION_MANIFEST_VERSION, LexicalGenerationBuildState,
        LexicalGenerationManifest, LexicalGenerationPublishState,
    };

    let Some(manifest): Option<LexicalGenerationManifest> =
        read_completed_artifact(&super::lexical_generation::manifest_path(index_path))?
    else {
        return Ok(false);
    };
    let Some(evidence): Option<super::LexicalRebuildEquivalenceEvidence> = read_completed_artifact(
        &super::lexical_rebuild_equivalence_evidence_path(index_path),
    )?
    else {
        return Ok(false);
    };
    Ok(
        manifest.manifest_version == LEXICAL_GENERATION_MANIFEST_VERSION
            && manifest.build_state == LexicalGenerationBuildState::Validated
            && manifest.publish_state == LexicalGenerationPublishState::Published
            && !manifest.generation_id.is_empty()
            && !manifest.attempt_id.is_empty()
            && manifest.source_db_fingerprint == state.db.storage_fingerprint
            && manifest.conversation_count == state.db.total_conversations as u64
            && manifest.message_count == state.db.total_messages as u64
            && manifest.indexed_doc_count == state.indexed_docs as u64
            && evidence.document_count == state.indexed_docs as u64
            && !evidence.manifest_fingerprint.is_empty()
            && manifest.equivalence_manifest_fingerprint.as_ref()
                == Some(&evidence.manifest_fingerprint),
    )
}

fn revalidate_completed_inner(
    db_path: &Path,
    index_path: &Path,
    state: LexicalRebuildState,
    progress: Option<Arc<IndexingProgress>>,
    progress_bump: Option<Arc<AtomicI64>>,
    observer: &mut dyn FnMut(Event) -> Result<()>,
) -> Result<Option<LexicalRebuildOutcome>> {
    if !super::lexical_state_can_certify_publication(&state)
        || !crate::stored_path_identity_matches(&state.db.db_path, db_path)
    {
        return Ok(None);
    }
    let epoch = ArchiveEpoch::capture(db_path)?;
    let Some(binding) = Binding::capture(db_path)? else {
        return Ok(None);
    };
    if state
        .resume_binding
        .as_ref()
        .is_some_and(|saved| saved != &binding)
    {
        return Ok(None);
    }
    if crate::search::tantivy::searchable_index_live_docs(index_path).is_some_and(|live| {
        live.manifest_source
            == crate::search::quill_bridge::QuillManifestSource::PreviousAfterCorruptCurrent
    }) {
        return Ok(None);
    }
    let native_fingerprint = super::index_meta_fingerprint(index_path)?;
    if native_fingerprint.is_none() {
        return Ok(None);
    }
    // Capture the authority before admission and check it again afterwards.
    // The strict native open both validates the contract and supplies the exact
    // content-audit owner, avoiding a second hash of every live segment (#558).
    let keeper = crate::search::tantivy::open_validated_lexical_snapshot(index_path)
        .map_err(|error| candidate_failure(error, "completed lexical contract is unreadable"))?;
    let published = PublishedSnapshot::from_keeper(keeper)
        .map_err(|error| candidate_failure(error, "completed lexical generation is unreadable"))?;
    let original_docs = usize::try_from(published.doc_count())
        .context("completed lexical document count exceeds usize")?;
    epoch.verify(db_path)?;
    ensure!(
        super::index_meta_fingerprint(index_path)? == native_fingerprint,
        "native lexical generation changed during completed admission; existing evidence retained"
    );
    let checkpoint_before = state.clone();
    if state.resume_binding.as_ref() == Some(&binding)
        && state.completed_source_epoch.as_ref() == Some(&epoch)
        && state.committed_meta_fingerprint == native_fingerprint
        && state.indexed_docs == original_docs
        && completed_artifacts_match(index_path, &state)?
    {
        ensure!(
            super::load_lexical_rebuild_state(index_path)?.as_ref() == Some(&checkpoint_before),
            "lexical checkpoint changed during completed admission; newer evidence retained"
        );
        (observer)(Event::BeforePublication)?;
        ensure!(
            super::index_meta_fingerprint(index_path)? == native_fingerprint,
            "native lexical generation changed during completed admission; existing evidence retained"
        );
        if !binding.matches(db_path) {
            return Err(SourceChanged.into());
        }
        // Sidecar parsing and checkpoint admission happen after the initial
        // epoch check. A raw writer during those reads must invalidate even
        // this unchanged-generation shortcut; never capture a newer epoch.
        epoch.verify(db_path)?;
        finish_audit_progress(progress.as_ref(), state.processed_conversations);
        return Ok(Some(LexicalRebuildOutcome {
            observed_conversations: state.processed_conversations,
            indexed_docs: original_docs,
            observed_messages: Some(state.db.total_messages),
            exact_checkpoint_persisted: false,
            equivalence: None,
        }));
    }

    let storage = FrankenStorage::open_strict_readonly(db_path)
        .context("opening canonical archive for completed lexical verification")?;
    let snapshot = CanonicalSnapshot::begin(storage.raw())?;
    let total_conversations = super::count_total_conversations_exact(&storage)?;
    let total_messages = super::count_total_messages_exact(&storage)?;
    let db_state = super::lexical_rebuild_db_state_with_exact_totals(
        &storage,
        db_path,
        total_conversations,
        total_messages,
    )?;
    let descriptor_identity = storage.raw().file_identity()?;
    let path_identity = crate::franken_sync::FileIdentity::from_file(&File::open(db_path)?)?;
    ensure!(
        descriptor_identity.is_some() && descriptor_identity == path_identity,
        "canonical archive pathname changed while admitting completed verification"
    );
    epoch.verify(db_path)?;
    if !binding.matches(db_path) {
        return Err(SourceChanged.into());
    }
    let limits = ReplayLimits::capture();
    if let Some(progress) = &progress {
        progress.phase.store(2, Ordering::Relaxed);
        progress.is_rebuilding.store(true, Ordering::Relaxed);
        progress.current.store(0, Ordering::Relaxed);
        progress.total.store(total_conversations, Ordering::Relaxed);
        progress.total_is_final.store(true, Ordering::Relaxed);
    }
    tracing::info!(
        original_docs,
        total_conversations,
        total_messages,
        "verifying completed lexical content after source epoch or publication evidence changed"
    );
    let mut replay = Replay {
        live: index_path,
        candidate: index_path,
        state,
        index: None,
        check: Check::new(published, classification_pool()),
        original_docs,
        inserted_docs: 0,
        pending_docs: 0,
        pending_bytes: 0,
        pending_conversations: 0,
        pending_last_conversation_id: None,
        commit_max_messages: limits.messages,
        commit_max_bytes: limits.bytes,
        commit_max_conversations: limits.conversations,
        processed_conversations: 0,
        last_conversation_id: None,
        progress,
        progress_bump,
        observer,
        runtime: LexicalRebuildPipelineRuntimeSnapshot::default(),
    };
    replay.scan(&storage, limits.page_size)?;
    let indexed_docs = replay.verify_coverage(total_conversations, total_messages)?;
    snapshot.release()?;
    storage.close_without_checkpoint()?;
    (replay.observer)(Event::BeforePublication)?;
    epoch.verify(db_path)?;
    if !binding.matches(db_path) {
        return Err(SourceChanged.into());
    }
    ensure!(
        super::index_meta_fingerprint(index_path)? == native_fingerprint,
        "native lexical generation changed during completed verification; existing evidence retained"
    );
    ensure!(
        super::load_lexical_rebuild_state(index_path)?.as_ref() == Some(&checkpoint_before),
        "lexical checkpoint changed during completed verification; newer evidence retained"
    );
    let evidence = replay.check.equivalence.finalize();
    ensure!(
        evidence.document_count == indexed_docs as u64,
        "completed lexical verification evidence omits canonical documents"
    );
    tracing::info!(
        document_count = evidence.document_count,
        manifest_fingerprint = evidence.manifest_fingerprint.as_str(),
        total_conversations,
        total_messages,
        "completed lexical content audit matched the canonical archive"
    );
    // GH457: generation metadata and its paired evidence must be durable
    // before a completed checkpoint certifies them. This also repairs legacy
    // missing sidecars and refreshes counts after verified inline growth,
    // without rewriting any native index artifact or inventing build timings.
    let manifest = super::persist_lexical_generation_artifacts(
        index_path,
        &db_state.storage_fingerprint,
        total_conversations,
        total_messages,
        indexed_docs,
        &evidence,
    )?;
    epoch.verify(db_path)?;
    ensure!(
        super::index_meta_fingerprint(index_path)? == native_fingerprint,
        "native lexical generation changed while persisting completed verification artifacts"
    );
    ensure!(
        super::load_lexical_rebuild_state(index_path)?.as_ref() == Some(&checkpoint_before),
        "lexical checkpoint changed while persisting completed verification artifacts"
    );
    let state = &mut replay.state;
    state.db = db_state;
    state.resume_binding = Some(binding);
    state.completed_source_epoch = Some(epoch.clone());
    state.processed_conversations = total_conversations;
    state.committed_offset = i64::try_from(total_conversations)
        .context("completed lexical verification cursor overflow")?;
    state.committed_conversation_id = replay.last_conversation_id;
    state.indexed_docs = indexed_docs;
    state.mark_completed(native_fingerprint.clone());
    // Keep the epoch captured BEFORE the audit. A writer arriving after the
    // final check invalidates this old epoch; it cannot be silently absorbed
    // by capturing a newer epoch after an unverified interval.
    super::persist_lexical_rebuild_state(index_path, state)?;
    super::persist_lexical_publication_receipt(index_path, state)?;
    epoch.verify(db_path)?;
    ensure!(
        super::index_meta_fingerprint(index_path)? == native_fingerprint,
        "native lexical generation changed while persisting completed verification"
    );
    super::log_lexical_generation_manifest_published(&manifest, &evidence);
    finish_audit_progress(replay.progress.as_ref(), total_conversations);
    Ok(Some(LexicalRebuildOutcome {
        observed_conversations: total_conversations,
        indexed_docs,
        observed_messages: Some(total_messages),
        exact_checkpoint_persisted: true,
        equivalence: Some(evidence),
    }))
}

fn finish_audit_progress(progress: Option<&Arc<IndexingProgress>>, total_conversations: usize) {
    if let Some(progress) = progress {
        progress
            .current
            .store(total_conversations, Ordering::Relaxed);
        progress.total.store(total_conversations, Ordering::Relaxed);
        progress.total_is_final.store(true, Ordering::Relaxed);
        progress.phase.store(0, Ordering::Relaxed);
        progress.is_rebuilding.store(false, Ordering::Relaxed);
    }
}

struct Replay<'a> {
    live: &'a Path,
    candidate: &'a Path,
    state: LexicalRebuildState,
    /// None is a read-only equivalence audit of the already published index.
    index: Option<TantivyIndex>,
    check: Check,
    original_docs: usize,
    inserted_docs: usize,
    pending_docs: usize,
    pending_bytes: usize,
    pending_conversations: usize,
    pending_last_conversation_id: Option<i64>,
    commit_max_messages: usize,
    commit_max_bytes: usize,
    commit_max_conversations: usize,
    processed_conversations: usize,
    last_conversation_id: Option<i64>,
    progress: Option<Arc<IndexingProgress>>,
    progress_bump: Option<Arc<AtomicI64>>,
    observer: &'a mut dyn FnMut(Event) -> Result<()>,
    runtime: LexicalRebuildPipelineRuntimeSnapshot,
}

type SourceLookup = HashMap<String, (SourceKind, Option<String>)>;

fn source_lookup(storage: &FrankenStorage) -> Result<SourceLookup> {
    Ok(storage
        .list_sources()?
        .into_iter()
        .map(|source| (source.id, (source.kind, source.host_label)))
        .collect())
}

/// The part of an audit that never touches the archive: what the batches read
/// so far contain, and whether the published documents match them.
struct Check {
    published: PublishedSnapshot,
    /// None classifies retained documents on the calling thread, and keeps a
    /// read-only audit from reading ahead of its checks.
    classify_pool: Option<ThreadPool>,
    retained_docs: usize,
    expected_docs: usize,
    observed_messages: usize,
    equivalence: LexicalRebuildEquivalenceAccumulator,
}

impl Check {
    fn new(published: PublishedSnapshot, classify_pool: Option<ThreadPool>) -> Self {
        Self {
            published,
            classify_pool,
            retained_docs: 0,
            expected_docs: 0,
            observed_messages: 0,
            equivalence: LexicalRebuildEquivalenceAccumulator::new(),
        }
    }

    /// Compare one batch with the published documents. Returns the documents
    /// the index lacks; one that differs from the index is an error.
    fn batch<'p>(
        &mut self,
        packet: &'p LexicalRebuildConversationPacket,
    ) -> Result<Vec<CassDocumentRef<'p>>> {
        self.observed_messages = self
            .observed_messages
            .checked_add(packet.message_count)
            .context("lexical recovery canonical message count overflow")?;
        self.equivalence.absorb_packet(packet);
        let documents = packet.prebuilt_docs();
        self.expected_docs = self
            .expected_docs
            .checked_add(documents.len())
            .context("lexical recovery expected document count overflow")?;
        let mut pooled = match &self.classify_pool {
            Some(pool) if documents.len() > 1 => {
                Some(classify_batch(&self.published, pool, &documents).into_iter())
            }
            _ => None,
        };
        let mut missing = Vec::new();
        for document in documents {
            let outcome = pooled
                .as_mut()
                .and_then(Iterator::next)
                .unwrap_or_else(|| self.published.classify_content_ref(document));
            match outcome
                .map_err(|error| candidate_failure(error, "reading candidate content witness"))?
            {
                ContentMatch::Matching => {
                    self.retained_docs = self
                        .retained_docs
                        .checked_add(1)
                        .context("lexical recovery retained document count overflow")?;
                }
                ContentMatch::Missing => missing.push(document),
                ContentMatch::Different => {
                    // A mismatch exits before another outcome is applied.
                    return Err(incompatible(format!(
                        // ubs:ignore[rust.perf.string-alloc-in-loop] -- one error allocation.
                        "canonical projection changed for conversation {} message {}",
                        document.conversation_id.unwrap_or_default(),
                        document.msg_idx,
                    )));
                }
            }
        }
        Ok(missing)
    }
}

/// A read-only audit cannot add what the index lacks.
fn nothing_missing(missing: &[CassDocumentRef<'_>]) -> Result<()> {
    if missing.is_empty() {
        Ok(())
    } else {
        Err(incompatible(
            "published lexical generation is missing canonical documents",
        ))
    }
}

/// The audit hands its pool one conversation at a time, and each time the
/// idle threads wake to look for work. Past a few threads that costs more
/// than it saves: 56 took longer than 8 on every archive shape timed, and up
/// to nine times the CPU.
const MAX_CLASSIFICATION_THREADS: usize = 8;

/// Retained-document classification only reads the pinned immutable
/// snapshot, so the audit may spread it over a few threads, never more than
/// a rebuild may use. A pool that cannot be built leaves the sequential audit
/// in place; it is never a new reason to refuse or retry recovery.
pub(super) fn classification_pool() -> Option<ThreadPool> {
    let threads = super::responsiveness::effective_worker_count(
        super::lexical_rebuild_worker_parallelism().min(MAX_CLASSIFICATION_THREADS),
    );
    if threads <= 1 {
        return None;
    }
    ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|idx| format!("cass-lexical-audit-{idx}"))
        .build()
        .inspect_err(|error| {
            tracing::debug!(%error, "lexical recovery classifies retained documents sequentially");
        })
        .ok()
}

/// Classify one bounded batch on `pool`. The result keeps document order;
/// the caller applies it exactly as it applies sequential outcomes.
pub(super) fn classify_batch(
    published: &PublishedSnapshot,
    pool: &ThreadPool,
    documents: &[CassDocumentRef<'_>],
) -> Vec<Result<ContentMatch>> {
    pool.install(|| {
        documents
            .par_iter()
            .map(|document| published.classify_content_ref(*document))
            .collect()
    })
}

struct ReplayLimits {
    bytes: usize,
    messages: usize,
    conversations: usize,
    page_size: i64,
}

impl ReplayLimits {
    fn capture() -> Self {
        let settings = super::lexical_rebuild_pipeline_settings_snapshot();
        let (startup_bytes, steady_bytes) =
            super::lexical_rebuild_page_fetch_message_bytes(&settings);
        Self {
            bytes: startup_bytes
                .min(steady_bytes)
                .min(settings.pipeline_max_message_bytes_in_flight / 2)
                .min(settings.startup_commit_every_message_bytes)
                .min(settings.steady_commit_every_message_bytes)
                .clamp(1, MAX_BATCH_BYTES),
            messages: settings
                .startup_commit_every_messages
                .min(settings.steady_commit_every_messages)
                .clamp(1, MAX_BATCH_MESSAGES),
            conversations: settings
                .startup_commit_every_conversations
                .min(settings.steady_commit_every_conversations)
                .max(1),
            page_size: settings
                .startup_batch_fetch_conversations
                .min(settings.steady_batch_fetch_conversations)
                .max(1)
                .min(super::LEXICAL_REBUILD_PAGE_SIZE as usize) as i64,
        }
    }
}

impl Replay<'_> {
    fn tick(&self) -> Result<()> {
        if let Some(progress) = &self.progress {
            progress.check_stop()?;
            progress.tick_activity();
        }
        super::bump_index_run_lock_progress_if_present(self.progress_bump.as_ref());
        Ok(())
    }

    fn scan(&mut self, storage: &FrankenStorage, page_size: i64) -> Result<()> {
        let sources = source_lookup(storage)?;
        if self.index.is_none() && self.check.classify_pool.is_some() {
            return self.scan_ahead(storage, page_size, &sources);
        }
        self.read(storage, page_size, &mut |replay, row, messages| {
            replay.consume(row, messages, &sources)
        })
    }

    /// Read the next batches while a second thread checks the earlier ones.
    /// Batches are checked in archive order, so the audit reports the same
    /// first difference as one that checks each batch before reading on.
    fn scan_ahead(
        &mut self,
        storage: &FrankenStorage,
        page_size: i64,
        sources: &SourceLookup,
    ) -> Result<()> {
        let room = StreamingByteLimiter::new(self.commit_max_bytes);
        let idle = Check::new(self.check.published.clone(), None);
        let mut check = std::mem::replace(&mut self.check, idle);
        let (read, checked) = std::thread::scope(|scope| {
            let (send, receive) = sync_channel(MAX_BATCHES_READ_AHEAD);
            // When a check fails, dropping `receive` drops every queued batch
            // and with it the reservation a waiting reader needs to go on and
            // find the channel closed.
            let checker = scope.spawn(move || {
                for (row, messages, _reservation) in receive {
                    let packet = LexicalRebuildConversationPacket::from_canonical_replay_messages(
                        row, messages, sources,
                    )?;
                    nothing_missing(&check.batch(&packet)?)?;
                }
                anyhow::Ok(check)
            });
            let read = self.read(storage, page_size, &mut |_, row, messages| {
                let bytes = messages.iter().map(|message| message.content.len()).sum();
                let reservation =
                    StreamingBatchFlowReservation::new(Some(&room), room.acquire(bytes)?);
                send.send((row.clone(), std::mem::take(messages), reservation))
                    .map_err(|_| anyhow::anyhow!("the lexical audit stopped checking"))
            });
            drop(send);
            (read, checker.join())
        });
        // A failed check is about an earlier batch than a failed read.
        self.check = checked.unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
        read
    }

    /// Stream the archive in conversation order, handing over one bounded
    /// batch of one conversation at a time.
    fn read(
        &mut self,
        storage: &FrankenStorage,
        page_size: i64,
        deliver: &mut impl FnMut(
            &mut Self,
            &LexicalRebuildConversationRow,
            &mut Vec<Message>,
        ) -> Result<()>,
    ) -> Result<()> {
        let (agents, workspaces) = storage.build_lexical_rebuild_lookups()?;
        loop {
            self.tick()?;
            let rows = storage.list_conversations_for_lexical_rebuild_after_id(
                page_size,
                self.last_conversation_id.unwrap_or(0),
                &agents,
                &workspaces,
            )?;
            if rows.is_empty() {
                return Ok(());
            }
            for row in rows {
                let conversation_id = row
                    .id
                    .context("lexical recovery conversation has no identity")?;
                ensure!(
                    conversation_id > self.last_conversation_id.unwrap_or(0),
                    "canonical lexical recovery conversation order is not strictly increasing"
                );
                let mut messages = Vec::new();
                let mut bytes = 0usize;
                let mut previous_idx = None;
                let mut had_messages = false;
                let complete =
                    storage.for_each_lexical_rebuild_message(conversation_id, None, |message| {
                        self.tick()?;
                        ensure!(
                            message.idx >= 0 && previous_idx.is_none_or(|idx| message.idx > idx),
                            "canonical lexical recovery message indices are negative or repeated"
                        );
                        previous_idx = Some(message.idx);
                        had_messages = true;
                        (self.observer)(Event::CanonicalMessage {
                            conversation_id,
                            message_idx: message.idx,
                        })?;
                        let effective_bytes = super::responsiveness::effective_inflight_byte_limit(
                            self.commit_max_bytes,
                        )
                        .min(self.commit_max_bytes)
                        .max(1);
                        if !messages.is_empty()
                            && (messages.len() >= self.commit_max_messages
                                || message.content.len() > effective_bytes.saturating_sub(bytes))
                        {
                            deliver(self, &row, &mut messages)?;
                            bytes = 0;
                        }
                        bytes = bytes
                            .checked_add(message.content.len())
                            .context("lexical recovery batch byte count overflow")?;
                        messages.push(message);
                        // A single oversized message remains bounded by the
                        // canonical per-message cap, like the chunked producer.
                        if bytes >= effective_bytes || messages.len() >= self.commit_max_messages {
                            deliver(self, &row, &mut messages)?;
                            bytes = 0;
                        }
                        Ok(true)
                    })?;
                ensure!(complete, "canonical lexical recovery stream ended early");
                if !messages.is_empty() || !had_messages {
                    deliver(self, &row, &mut messages)?;
                }
                self.last_conversation_id = Some(conversation_id);
                self.processed_conversations = self
                    .processed_conversations
                    .checked_add(1)
                    .context("lexical recovery conversation count overflow")?;
                if let Some(progress) = &self.progress {
                    progress
                        .current
                        .store(self.processed_conversations, Ordering::Relaxed);
                }
            }
        }
    }

    fn verify_coverage(&self, total_conversations: usize, total_messages: usize) -> Result<usize> {
        if self.check.retained_docs != self.original_docs {
            return Err(incompatible(format!(
                "{} of {} retained documents still exist in the canonical projection; a message, conversation or identity was removed",
                self.check.retained_docs, self.original_docs,
            )));
        }
        ensure!(
            self.processed_conversations == total_conversations
                && self.check.observed_messages == total_messages,
            "canonical lexical recovery coverage disagrees with the pinned source totals"
        );
        let indexed_docs = self
            .original_docs
            .checked_add(self.inserted_docs)
            .context("lexical recovery final document count overflow")?;
        ensure!(
            self.check.expected_docs == indexed_docs,
            "canonical lexical recovery document set is incomplete"
        );
        Ok(indexed_docs)
    }

    fn commit_pending(&mut self) -> Result<()> {
        if self.pending_docs == 0 {
            return Ok(());
        }
        self.tick()?;
        let indexed_docs = self
            .original_docs
            .checked_add(self.inserted_docs)
            .context("lexical recovery indexed document count overflow")?;
        // A commit may end inside a giant conversation. Audit mode never
        // uses this cursor to skip source rows, so every bounded batch can
        // become durable without waiting for the whole conversation.
        super::commit_lexical_rebuild_progress(
            self.live,
            self.candidate,
            &mut self.state,
            self.last_conversation_id,
            self.processed_conversations,
            indexed_docs,
            &self.runtime,
            self.index
                .as_mut()
                .context("read-only lexical audit cannot commit missing documents")?,
            true,
            None,
        )?;
        self.pending_docs = 0;
        self.pending_bytes = 0;
        self.pending_conversations = 0;
        self.pending_last_conversation_id = None;
        (self.observer)(Event::CommittedBatch { indexed_docs })
    }

    fn consume(
        &mut self,
        row: &LexicalRebuildConversationRow,
        messages: &mut Vec<Message>,
        sources: &SourceLookup,
    ) -> Result<()> {
        self.tick()?;
        let packet = LexicalRebuildConversationPacket::from_canonical_replay_messages(
            row.clone(),
            std::mem::take(messages),
            sources,
        )?;
        let missing = self.check.batch(&packet)?;
        if self.index.is_none() {
            return nothing_missing(&missing);
        }
        if !missing.is_empty() {
            let missing_bytes = missing.iter().try_fold(0usize, |bytes, document| {
                bytes
                    .checked_add(document.content.len())
                    .context("lexical recovery pending byte count overflow")
            })?;
            let effective_bytes =
                super::responsiveness::effective_inflight_byte_limit(self.commit_max_bytes)
                    .min(self.commit_max_bytes)
                    .max(1);
            // Aggregate small conversations without retaining their source
            // buffers. Engine writes remain within the existing commit caps;
            // only one canonical-capped oversized message may exceed bytes.
            if self.pending_docs > 0
                && (missing.len() > self.commit_max_messages.saturating_sub(self.pending_docs)
                    || missing_bytes > effective_bytes.saturating_sub(self.pending_bytes)
                    || (self.pending_last_conversation_id != row.id
                        && self.pending_conversations >= self.commit_max_conversations))
            {
                self.commit_pending()?;
            }
            super::ensure_lexical_rebuild_free_space(self.candidate)?;
            let inserted = self
                .index
                .as_mut()
                .context("lexical recovery writer disappeared")?
                .add_prebuilt_document_refs_slice(&missing)?;
            ensure!(
                inserted == missing.len(),
                "lexical recovery sink did not accept every missing identity"
            );
            self.inserted_docs = self
                .inserted_docs
                .checked_add(inserted)
                .context("lexical recovery inserted document count overflow")?;
            self.pending_docs = self
                .pending_docs
                .checked_add(inserted)
                .context("lexical recovery pending document count overflow")?;
            self.pending_bytes = self
                .pending_bytes
                .checked_add(missing_bytes)
                .context("lexical recovery pending byte count overflow")?;
            if self.pending_last_conversation_id != row.id {
                self.pending_conversations = self
                    .pending_conversations
                    .checked_add(1)
                    .context("lexical recovery pending conversation count overflow")?;
                self.pending_last_conversation_id = row.id;
            }
            if self.pending_docs >= self.commit_max_messages
                || self.pending_bytes >= effective_bytes
                || self.pending_conversations >= self.commit_max_conversations
            {
                self.commit_pending()?;
            }
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn run_inner(
    db_path: &Path,
    _data_dir: &Path,
    index_path: &Path,
    state: LexicalRebuildState,
    progress: Option<Arc<IndexingProgress>>,
    progress_bump: Option<Arc<AtomicI64>>,
    observer: &mut dyn FnMut(Event) -> Result<()>,
) -> Result<LexicalRebuildOutcome> {
    let started = Instant::now();
    if !checked_eligible(&state, db_path)? {
        return Err(incompatible(
            "checkpoint archive identity or lexical contract changed",
        ));
    }
    let candidate_path = super::lexical_rebuild_resume_content_path(index_path, &state)
        .map_err(|error| candidate_failure(error, "staged generation unavailable"))?;
    if candidate_path == index_path {
        return Err(incompatible(
            "checkpoint does not name an off-live candidate",
        ));
    }
    crate::search::tantivy::validate_searchable_index_contract(&candidate_path)
        .map_err(|error| candidate_failure(error, "staged lexical contract is unreadable"))?;
    if let Some(progress) = &progress {
        progress.check_stop()?;
        progress.tick_activity();
    }
    super::bump_index_run_lock_progress_if_present(progress_bump.as_ref());
    observer(Event::BeforeCandidateAdmission)?;
    // Quill writer admission precedes its interrupted-publish recovery and GC.
    // Pin that writer's actual admitted generation, not a lock-free reader that
    // could describe an older generation by the time this admission completes.
    // The shared view also avoids hashing/mapping every retained segment twice.
    let mut index = if let Some(heartbeat) = super::lexical_index_heartbeat(progress.as_ref()) {
        crate::search::quill_bridge::run_with_liveness_ticks(
            vec![candidate_path.clone()],
            heartbeat,
            || super::open_lexical_candidate_with_heartbeat(&candidate_path, progress.as_ref()),
        )?
    } else {
        super::open_lexical_candidate_with_heartbeat(&candidate_path, progress.as_ref())?
    };
    if let Some(progress) = &progress {
        progress.check_stop()?;
    }
    index.configure_bulk_load_merge_policy();
    let mut state = super::reconcile_pending_lexical_commit(index_path, state)?;
    let published = PublishedSnapshot::from_keeper(index.committed_snapshot()?)
        .map_err(|error| candidate_failure(error, "staged lexical generation is unreadable"))?;
    let original_docs = usize::try_from(published.doc_count())
        .context("lexical recovery candidate document count exceeds usize")?;
    if original_docs != state.indexed_docs {
        return Err(incompatible(format!(
            "candidate has {original_docs} documents, reconciled checkpoint requires {}",
            state.indexed_docs,
        )));
    }
    super::lexical_publish::retain_unclaimed_manifest(index_path, &index)?;

    let epoch = ArchiveEpoch::capture(db_path)?;
    let current_binding = Binding::capture(db_path)?
        .context("stable archive identity is unavailable; candidate retained")?;
    let storage = FrankenStorage::open_strict_readonly(db_path)
        .context("opening canonical archive for verified lexical recovery")?;
    let snapshot = CanonicalSnapshot::begin(storage.raw())?;
    let total_conversations = super::count_total_conversations_exact(&storage)?;
    let total_messages = super::count_total_messages_exact(&storage)?;
    let db_state = super::lexical_rebuild_db_state_with_exact_totals(
        &storage,
        db_path,
        total_conversations,
        total_messages,
    )?;
    let descriptor_identity = storage.raw().file_identity()?;
    let path_identity = crate::franken_sync::FileIdentity::from_file(&File::open(db_path)?)?;
    ensure!(
        descriptor_identity.is_some() && descriptor_identity == path_identity,
        "canonical archive pathname no longer identifies the pinned reader; candidate retained"
    );
    epoch.verify(db_path)?;
    if !current_binding.matches(db_path)
        || state
            .resume_binding
            .as_ref()
            .is_some_and(|binding| binding != &current_binding)
    {
        return Err(SourceChanged.into());
    }
    let ReplayLimits {
        bytes: max_bytes,
        messages: max_messages,
        conversations: max_conversations,
        page_size,
    } = ReplayLimits::capture();
    state.db = db_state;
    state.committed_offset = 0;
    state.committed_conversation_id = None;
    state.processed_conversations = 0;
    state.pending = None;
    state.completed = false;
    state.completed_source_epoch = None;
    // An audited candidate is no longer only what a forced pass built.
    state.forced_rebuild_origin = None;
    state.clear_runtime();
    state.resume_binding = Some(current_binding);
    state.set_execution_mode(LexicalRebuildExecutionMode::StagedVerifiedReplay);
    super::persist_lexical_rebuild_state_for_active_run_start(index_path, &state)?;
    if let Some(progress) = &progress {
        progress.phase.store(2, Ordering::Relaxed);
        progress.is_rebuilding.store(true, Ordering::Relaxed);
        progress.current.store(0, Ordering::Relaxed);
        progress.total.store(total_conversations, Ordering::Relaxed);
        progress.total_is_final.store(true, Ordering::Relaxed);
    }
    tracing::info!(
        retained_candidate_docs = original_docs,
        total_conversations,
        total_messages,
        batch_messages = max_messages,
        batch_bytes = max_bytes,
        "auditing durable lexical candidate against canonical content before incremental reuse"
    );
    let mut replay = Replay {
        live: index_path,
        candidate: &candidate_path,
        state,
        index: Some(index),
        check: Check::new(published, classification_pool()),
        original_docs,
        inserted_docs: 0,
        pending_docs: 0,
        pending_bytes: 0,
        pending_conversations: 0,
        pending_last_conversation_id: None,
        commit_max_messages: max_messages,
        commit_max_bytes: max_bytes,
        commit_max_conversations: max_conversations,
        processed_conversations: 0,
        last_conversation_id: None,
        progress,
        progress_bump,
        observer,
        runtime: LexicalRebuildPipelineRuntimeSnapshot {
            page_prep_workers: 1,
            max_message_bytes_in_flight: max_bytes,
            controller_mode: "verified_replay".to_string(),
            controller_reason: "bounded_single_reader_recovery".to_string(),
            ..LexicalRebuildPipelineRuntimeSnapshot::default()
        },
    };
    replay.scan(&storage, page_size)?;
    let indexed_docs = replay.verify_coverage(total_conversations, total_messages)?;
    epoch.verify(db_path)?;
    // Complete the same pending -> engine -> checkpoint protocol for the
    // aggregate tail before a merge can rewrite the candidate manifest.
    replay.commit_pending()?;
    let Replay {
        mut state,
        index,
        check:
            Check {
                published,
                retained_docs,
                observed_messages,
                equivalence,
                ..
            },
        inserted_docs,
        processed_conversations,
        last_conversation_id,
        progress,
        observer,
        ..
    } = replay;
    let mut index = index.context("incremental lexical recovery requires its staged writer")?;
    // Do not retain the old native reader while the bounded merge and final
    // validation reader run. Release the canonical transaction before closing
    // its handle; the physical epoch is checked again at publication.
    drop(published);
    snapshot.release()?;
    storage.close_without_checkpoint()?;
    let publication = super::lexical_publish::Finalization::new(
        index_path,
        &candidate_path,
        indexed_docs,
        processed_conversations,
    );
    if !super::lexical_post_run_maintenance_skipped_for_test()
        && super::lexical_rebuild_fold_shortfall(&candidate_path).is_none()
        && let Err(error) = index.force_merge()
    {
        tracing::warn!(error = %format!("{error:#}"),
            "bounded lexical recovery fold failed; preserving the unmerged candidate");
    }
    publication.run("checkpoint_recovered_candidate", || {
        super::commit_lexical_rebuild_progress(
            index_path,
            &candidate_path,
            &mut state,
            last_conversation_id,
            processed_conversations,
            indexed_docs,
            &LexicalRebuildPipelineRuntimeSnapshot::default(),
            &mut index,
            true,
            None,
        )
    })?;
    // This checkpoint fingerprint was captured after our final native commit,
    // while the writer still held the candidate's exclusive admission. Never
    // replace it with a later observation after releasing that admission: a
    // same-count native rewrite would otherwise inherit an unrelated proof.
    let verified_fingerprint = state
        .committed_meta_fingerprint
        .clone()
        .context("recovered lexical generation has no committed fingerprint")?;
    drop(index);
    observer(Event::CandidateReleased)?;
    publication.run("validate_recovered_candidate", || {
        verify_candidate_generation(&candidate_path, &verified_fingerprint)?;
        super::validate_and_verify_published_lexical_doc_count(
            &candidate_path,
            indexed_docs,
            "verified_replay",
        )?;
        verify_candidate_generation(&candidate_path, &verified_fingerprint)
    })?;
    epoch.verify(db_path)?;
    let lexical_duration = started.elapsed();
    let publish_started = Instant::now();
    let evidence = equivalence.finalize();
    ensure!(
        evidence.document_count == indexed_docs as u64,
        "lexical recovery evidence omits retained documents"
    );
    // The same manifest write can fail on initial publication or a retry.
    // Keep its phase stable in the CLI and the durable failure report.
    let manifest = publication.run("persist_generation_manifest", || {
        super::persist_lexical_rebuild_generation_artifacts(
            &candidate_path,
            &state.db.storage_fingerprint,
            processed_conversations,
            total_conversations,
            observed_messages,
            indexed_docs,
            &evidence,
        )
        .context("certifying the recovered lexical generation")
    })?;
    state.db.total_conversations = total_conversations;
    state.db.total_messages = observed_messages;
    state.processed_conversations = processed_conversations;
    state.committed_offset = i64::try_from(processed_conversations)
        .context("lexical recovery completed cursor overflow")?;
    state.committed_conversation_id = last_conversation_id;
    state.indexed_docs = indexed_docs;
    state.completed_source_epoch = Some(epoch.clone());
    state.mark_completed(Some(verified_fingerprint.clone()));
    publication.run("persist_recovered_receipt", || {
        super::persist_lexical_rebuild_state(&candidate_path, &state)?;
        super::persist_lexical_publication_receipt(&candidate_path, &state)?;
        super::sync_parent_directory(&super::lexical_rebuild_state_path(&candidate_path))
    })?;
    observer(Event::BeforePublication)?;
    epoch.verify(db_path)?;
    if !state
        .resume_binding
        .as_ref()
        .is_some_and(|binding| binding.matches(db_path))
    {
        return Err(SourceChanged.into());
    }
    verify_candidate_generation(&candidate_path, &verified_fingerprint)?;
    publication.run("publish_recovered_generation", || {
        super::publish_staged_lexical_index(&candidate_path, index_path)
    })?;
    publication.run("validate_recovered_publication", || {
        verify_candidate_generation(index_path, &verified_fingerprint)?;
        super::validate_and_verify_published_lexical_doc_count(
            index_path,
            indexed_docs,
            "verified_replay",
        )?;
        verify_candidate_generation(index_path, &verified_fingerprint)
    })?;
    super::log_lexical_generation_manifest_published(&manifest, &evidence);
    let ledger = super::build_authoritative_lexical_refresh_ledger(
        super::AuthoritativeLexicalRefreshLedgerInput {
            publish_mode: "atomic_verified_replay",
            lexical_duration,
            publish_duration: publish_started.elapsed(),
            processed_conversations,
            total_conversations,
            final_observed_messages: observed_messages,
            indexed_docs,
            equivalence_evidence: &evidence,
        },
    );
    publication.run("persist_recovered_ledger", || {
        super::persist_lexical_refresh_ledger(index_path, &ledger)
    })?;
    super::log_lexical_refresh_ledger_published(&ledger);
    tracing::info!(
        retained_docs,
        inserted_docs,
        indexed_docs,
        processed_conversations,
        "verified incremental lexical recovery published atomically"
    );
    if let Some(progress) = &progress {
        progress
            .current
            .store(total_conversations, Ordering::Relaxed);
        progress.total.store(total_conversations, Ordering::Relaxed);
        progress.total_is_final.store(true, Ordering::Relaxed);
        progress.phase.store(0, Ordering::Relaxed);
        progress.is_rebuilding.store(false, Ordering::Relaxed);
    }
    Ok(LexicalRebuildOutcome {
        observed_conversations: total_conversations,
        indexed_docs,
        observed_messages: Some(observed_messages),
        exact_checkpoint_persisted: true,
        equivalence: Some(evidence),
    })
}

/// The production read-only audit (`scan` -> `consume`) of `published`
/// against the canonical archive, with an explicit classification pool, so a
/// test can run the sequential path (`None`) and the pooled, read-ahead path
/// on the same pinned snapshot. Returns (retained, expected, observed messages).
/// `read_ahead: false` holds a pooled audit to one batch at a time, as before
/// hwkmt, so the A/B can time both in one process.
#[cfg(test)]
pub(super) fn audit_with_classify_pool(
    db_path: &Path,
    index_path: &Path,
    published: PublishedSnapshot,
    classify_pool: Option<ThreadPool>,
    read_ahead: bool,
) -> Result<(usize, usize, usize)> {
    let storage = FrankenStorage::open_strict_readonly(db_path)?;
    let snapshot = CanonicalSnapshot::begin(storage.raw())?;
    let state = LexicalRebuildState::new(
        super::lexical_rebuild_db_state(&storage, db_path)?,
        super::LEXICAL_REBUILD_PAGE_SIZE,
    );
    let limits = ReplayLimits::capture();
    let original_docs = usize::try_from(published.doc_count())?;
    let mut observer = |_: Event| Ok(());
    let mut replay = Replay {
        live: index_path,
        candidate: index_path,
        state,
        index: None,
        check: Check::new(published, classify_pool),
        original_docs,
        inserted_docs: 0,
        pending_docs: 0,
        pending_bytes: 0,
        pending_conversations: 0,
        pending_last_conversation_id: None,
        commit_max_messages: limits.messages,
        commit_max_bytes: limits.bytes,
        commit_max_conversations: limits.conversations,
        processed_conversations: 0,
        last_conversation_id: None,
        progress: None,
        progress_bump: None,
        observer: &mut observer,
        runtime: LexicalRebuildPipelineRuntimeSnapshot::default(),
    };
    let scanned = if read_ahead {
        replay.scan(&storage, limits.page_size)
    } else {
        let sources = source_lookup(&storage)?;
        replay.read(&storage, limits.page_size, &mut |replay, row, messages| {
            replay.consume(row, messages, &sources)
        })
    };
    snapshot.release()?;
    storage.close_without_checkpoint()?;
    scanned?;
    Ok((
        replay.check.retained_docs,
        replay.check.expected_docs,
        replay.check.observed_messages,
    ))
}

//! Preserve the UFCS API without a Deref escape around artifact ownership.
//! Full rebuilds own unpublished scratch until native generation installation;
//! a rejected input must never reach cleanup at the published destination.

use super::*;
use anyhow::{Context, ensure};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use frankensearch::index::{Quantization, VectorIndex, next_generation, wal_path_for};

use crate::search::semantic_manifest::TierKind;
use crate::search::vector_index::{SemanticDocId, vector_index_path};

mod append;
mod hnsw;
mod rebuild;
mod reconcile;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SemanticStorageBuildPhase {
    Replay,
    Embedding,
    VectorPublish,
}

#[derive(Debug, Default)]
pub(crate) struct SemanticStorageBuildOutcome {
    pub input_passages: usize,
    pub embedded_docs: usize,
    pub last_message_id: Option<i64>,
    pub coverage: Option<engine::SemanticBuildSnapshot>,
    pub document_digest: Option<String>,
    pub canonical_boundary: Option<(crate::storage::sqlite::SemanticArchiveState, i64)>,
}

/// Canonical identities and the exact replacement count selected before a
/// fallible replay begins. This describes input coverage, not serving readiness.
pub(crate) struct CanonicalReconciliationPlan<'a> {
    pub tier: TierKind,
    pub db_fingerprint: &'a str,
    pub current_doc_ids: &'a HashSet<String>,
    pub replacement_count: usize,
}

const DIRECT_EMBED_MAX_INPUTS: usize = 512;
const DIRECT_EMBED_MAX_INPUT_BYTES: usize = 1024 * 1024;

/// Keep ordinary catch-up below the atomic append preparation ceiling before
/// collecting text or running inference. The extra allowance covers document
/// keys/entries and vector capacity slack; native append still checks actual
/// retained capacities. A zero input allowance is valid: blank deltas can
/// advance, while nonempty deltas take resumable reconciliation.
pub(crate) fn semantic_delta_selection_limits(
    dimension: usize,
) -> Result<super::replay::SemanticDeltaSelectionLimits> {
    let append_max_bytes = append::configured_max_bytes()?;
    let per_input_bytes = dimension
        .checked_mul(std::mem::size_of::<f32>())
        .and_then(|bytes| bytes.checked_add(1024))
        .context("semantic delta preparation allowance overflow")?;
    let max_inputs = 32_768.min(append_max_bytes / per_input_bytes);
    Ok(super::replay::SemanticDeltaSelectionLimits {
        max_messages: max_inputs.saturating_mul(2).clamp(512, 65_536),
        max_inputs,
        max_content_bytes: append_max_bytes.min(32 * 1024 * 1024),
    })
}

impl SemanticIndexer {
    pub fn batch_size(&self) -> usize {
        self.inner.batch_size()
    }

    pub fn embedder_id(&self) -> &str {
        self.inner.embedder_id()
    }

    pub fn embedder_dimension(&self) -> usize {
        self.inner.embedder_dimension()
    }

    pub fn embed_messages(&self, messages: &[EmbeddingInput]) -> Result<Vec<EmbeddedMessage>> {
        self.inner.embed_messages(messages)
    }

    pub fn embed_messages_with_sink(
        &self,
        messages: &[EmbeddingInput],
        sink: &SemanticProgressSink,
    ) -> Result<Vec<EmbeddedMessage>> {
        self.inner.embed_messages_with_sink(messages, sink)
    }

    pub(crate) fn embed_messages_with_progress<F>(
        &self,
        messages: &[EmbeddingInput],
        on_progress: F,
    ) -> Result<Vec<EmbeddedMessage>>
    where
        F: FnMut(usize, usize),
    {
        self.inner
            .embed_messages_with_progress(messages, on_progress)
    }

    /// Build in private scratch and publish only a complete, usable generation.
    /// Existing WAL entries require canonical reconciliation; an FEC sidecar
    /// requires owner-aware retirement. Unreadable destination headers are
    /// retained for explicit recovery, not overwritten.
    pub fn build_and_save_index<I>(
        &self,
        embedded_messages: I,
        data_dir: &Path,
    ) -> Result<VectorIndex>
    where
        I: IntoIterator<Item = EmbeddedMessage>,
    {
        self.publish_full_rebuild(embedded_messages, data_dir, None::<fn(usize)>)
    }

    #[cfg(test)]
    pub(crate) fn build_and_save_index_with_progress<I, F>(
        &self,
        embedded_messages: I,
        data_dir: &Path,
        on_progress: F,
    ) -> Result<VectorIndex>
    where
        I: IntoIterator<Item = EmbeddedMessage>,
        F: FnMut(usize),
    {
        self.publish_full_rebuild(embedded_messages, data_dir, Some(on_progress))
    }

    /// The maintenance lock still spans selection through publication. Both
    /// first builds and replacements use cancellable, private preparation.
    fn publish_full_rebuild<I, F>(
        &self,
        embedded_messages: I,
        data_dir: &Path,
        on_progress: Option<F>,
    ) -> Result<VectorIndex>
    where
        I: IntoIterator<Item = EmbeddedMessage>,
        F: FnMut(usize),
    {
        rebuild::run(self, embedded_messages, data_dir, on_progress, || {
            self.inner.check_external_cancelled()
        })
    }

    pub(crate) fn build_and_save_index_with_producer<F, P>(
        &self,
        data_dir: &Path,
        produce: F,
        on_progress: P,
    ) -> Result<VectorIndex>
    where
        F: FnOnce(&mut dyn FnMut(EmbeddedMessage) -> Result<()>) -> Result<()>,
        P: FnMut(usize),
    {
        rebuild::run_with_producer(self, data_dir, produce, on_progress, || {
            self.inner.check_external_cancelled()
        })
    }

    /// Keep caller-owned cancellation live through candidate validation and
    /// the final installation fence, including for local embedding models.
    pub(crate) fn build_and_save_index_with_producer_and_cancel<F, P, C>(
        &self,
        data_dir: &Path,
        produce: F,
        on_progress: P,
        mut check_cancelled: C,
    ) -> Result<VectorIndex>
    where
        F: FnOnce(&mut dyn FnMut(EmbeddedMessage) -> Result<()>) -> Result<()>,
        P: FnMut(usize),
        C: FnMut() -> Result<()>,
    {
        rebuild::run_with_producer(self, data_dir, produce, on_progress, || {
            self.inner.check_external_cancelled()?;
            check_cancelled()
        })
    }

    /// Replay and embed bounded text batches directly into an unpublished
    /// candidate. Only the native writer retains corpus-sized vectors: CASS
    /// keeps no second complete text or embedding collection. Native writer,
    /// model, and database allocations remain outside this batch bound.
    pub(crate) fn build_and_save_index_from_storage_with_progress<F>(
        &self,
        storage: &FrankenStorage,
        data_dir: &Path,
        on_progress: F,
    ) -> Result<SemanticStorageBuildOutcome>
    where
        F: FnMut(SemanticStorageBuildPhase, usize, usize),
    {
        let on_progress = RefCell::new(on_progress);
        let max_inputs = self
            .batch_size()
            .saturating_mul(4)
            .clamp(1, DIRECT_EMBED_MAX_INPUTS);
        let mut outcome = SemanticStorageBuildOutcome::default();
        let mut coverage = engine::SemanticBuildSnapshot::capture(storage, self.embedder_id())?;
        outcome.canonical_boundary = if let Some(snapshot) = &coverage {
            Some((snapshot.state.clone(), snapshot.max_message_id))
        } else {
            storage
                .semantic_archive_state()?
                .map(|state| {
                    storage
                        .max_message_id()
                        .map(|maximum| (state, maximum.unwrap_or(0)))
                })
                .transpose()?
        };
        if let Some(snapshot) = &mut coverage {
            snapshot.prepare_parents(storage, data_dir)?;
        }
        let mut doc_hasher = engine::CanonicalDocumentDigestHasher::new();
        let published = self.build_and_save_index_with_producer(
            data_dir,
            |emit| {
                let mut pending = Vec::with_capacity(max_inputs);
                let mut pending_bytes = 0usize;
                outcome.last_message_id =
                    super::replay::visit_packet_embedding_inputs_from_storage_with_progress(
                        storage,
                        |input| {
                            self.inner.check_external_cancelled()?;
                            doc_hasher.update_input(&input);
                            outcome.input_passages = outcome.input_passages.saturating_add(1);
                            if crate::search::canonicalize::is_hard_message_noise(
                                crate::indexer::semantic_role_name(input.role),
                                &input.content,
                            ) {
                                return Ok(());
                            }
                            let bytes = input.content.len();
                            if !pending.is_empty()
                                && pending_bytes.saturating_add(bytes)
                                    > DIRECT_EMBED_MAX_INPUT_BYTES
                            {
                                outcome.embedded_docs = outcome.embedded_docs.saturating_add(
                                    write_storage_embedding_batch(
                                        self,
                                        &mut pending,
                                        emit,
                                        &on_progress,
                                    )?,
                                );
                                pending_bytes = 0;
                            }
                            pending_bytes = pending_bytes.saturating_add(bytes);
                            pending.push(input);
                            if pending.len() >= max_inputs
                                || pending_bytes >= DIRECT_EMBED_MAX_INPUT_BYTES
                            {
                                outcome.embedded_docs = outcome.embedded_docs.saturating_add(
                                    write_storage_embedding_batch(
                                        self,
                                        &mut pending,
                                        emit,
                                        &on_progress,
                                    )?,
                                );
                                pending_bytes = 0;
                            }
                            Ok(())
                        },
                        |current, total| {
                            (on_progress.borrow_mut())(
                                SemanticStorageBuildPhase::Replay,
                                current,
                                total,
                            );
                        },
                    )?;
                outcome.embedded_docs =
                    outcome
                        .embedded_docs
                        .saturating_add(write_storage_embedding_batch(
                            self,
                            &mut pending,
                            emit,
                            &on_progress,
                        )?);
                self.inner.check_external_cancelled()?;
                let doc_digest = std::mem::replace(
                    &mut doc_hasher,
                    engine::CanonicalDocumentDigestHasher::new(),
                )
                .finish();
                if let Some(snapshot) = &mut coverage {
                    snapshot.bind_canonical_document_digest(doc_digest);
                    snapshot.verify(storage)?;
                }
                (on_progress.borrow_mut())(
                    SemanticStorageBuildPhase::VectorPublish,
                    0,
                    outcome.embedded_docs,
                );
                Ok(())
            },
            |_| {},
        )?;
        if let Some((_, maximum)) = &outcome.canonical_boundary
            && let Some(last_selected) = outcome.last_message_id
        {
            ensure!(
                last_selected <= *maximum,
                "semantic replay crossed its captured message boundary"
            );
        }
        if let Some(snapshot) = &coverage {
            snapshot.verify(storage)?;
            outcome.document_digest = Some(engine::semantic_index_document_digest(&published)?);
        }
        outcome.coverage = coverage;
        // Close the installed reader before the caller updates manifest or
        // watermark state, including on Windows. No callbacks run after commit.
        drop(published);
        Ok(outcome)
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
        // Preserve argument-only rejection before creating a lock or archive.
        // The engine retains its own checks and remains the sole publisher.
        ensure!(
            !plan.db_fingerprint.trim().is_empty(),
            "semantic shard build requires a non-empty DB fingerprint"
        );
        ensure!(
            plan.max_records_per_shard > 0,
            "semantic shard build requires max_records_per_shard > 0"
        );
        self.inner.check_external_cancelled()?;
        // Unique shard filenames do not serialize the shared sidecar's
        // read/modify/write or its interaction with recovery. Hold the same
        // lease as other vector writers through the final manifest save.
        // Acquisition never sweeps unrelated scratch or assumes readiness.
        let _artifacts = super::artifacts::BackfillArtifacts::for_shard_publication(data_dir)?;
        self.inner.check_external_cancelled()?;
        self.inner
            .build_and_save_index_shards(embedded_messages, data_dir, plan)
    }

    /// Prepare one bounded, validated, last-write-wins batch before taking the
    /// live writer lock. Oversized requests are refused, never partially split.
    /// CASS_SEMANTIC_APPEND_MAX_BYTES can lower the 64 MiB retained-payload cap.
    pub fn append_to_index(
        &self,
        embedded_messages: impl IntoIterator<Item = EmbeddedMessage>,
        data_dir: &Path,
    ) -> Result<usize> {
        append::run(self, embedded_messages, data_dir)
    }

    /// The receipt is computed while the same maintenance lease still owns
    /// base admission, append, and compaction. A caller cannot certify a tail
    /// against a different prefix installed by a concurrent publisher.
    pub(crate) fn append_to_index_with_coverage_receipt(
        &self,
        embedded_messages: impl IntoIterator<Item = EmbeddedMessage>,
        data_dir: &Path,
        expected_base_sha256: Option<&str>,
    ) -> Result<(usize, String)> {
        append::run_with_coverage_receipt(self, embedded_messages, data_dir, expected_base_sha256)
    }

    /// Reconcile against the caller's authoritative canonical identity set.
    /// An exactly unchanged, log-free generation is returned as a shared
    /// query owner without replacing its file or retiring recovery protection.
    /// Changed generations are assembled directly from a retained read-only
    /// source, without copying it into a second mutable snapshot. A first
    /// publication requires complete replacement coverage and no orphan WAL.
    pub fn reconcile_index_with_canonical_documents(
        &self,
        embedded_messages: Vec<EmbeddedMessage>,
        data_dir: &Path,
        tier: TierKind,
        db_fingerprint: &str,
        current_doc_ids: &HashSet<String>,
    ) -> Result<VectorIndex> {
        reconcile::run(
            self,
            embedded_messages,
            data_dir,
            tier,
            db_fingerprint,
            current_doc_ids,
            || self.inner.check_external_cancelled(),
        )
    }

    /// Stream a planned replacement delta into private scratch while retaining
    /// the existing native main/WAL owner. Replacement embeddings outside the
    /// native writer are limited to the current inference batch. Retained
    /// source/WAL storage, canonical identity sets and native writer storage
    /// still scale with the corpus. Producer failure or caller cancellation
    /// cannot install the emitted prefix or reclaim old scratch.
    pub(crate) fn reconcile_index_with_producer_and_cancel<P, C>(
        &self,
        data_dir: &Path,
        plan: CanonicalReconciliationPlan<'_>,
        produce: P,
        mut check_cancelled: C,
    ) -> Result<VectorIndex>
    where
        P: FnOnce(&mut dyn FnMut(EmbeddedMessage) -> Result<()>) -> Result<()>,
        C: FnMut() -> Result<()>,
    {
        reconcile::run_with_producer(self, data_dir, plan, produce, || {
            self.inner.check_external_cancelled()?;
            check_cancelled()
        })
    }

    /// Return a shared, query-only owner when no vector or identity changes
    /// are necessary. Never infer this from the record count, fingerprint, or
    /// an empty embedding delta alone. Callers retain their maintenance lock
    /// and canonical-set authority; subsequent mutation needs a writer open.
    fn retain_unchanged_canonical_index(
        &self,
        destination: &Path,
        current_doc_ids: &HashSet<String>,
        check_cancelled: &mut impl FnMut() -> Result<()>,
    ) -> Result<Option<VectorIndex>> {
        check_cancelled()?;
        let before = RebuildDestination::capture(destination)?;
        if before.file.is_none() {
            return Ok(None);
        }
        let revision = expected_vector_space_revision(self.embedder_id())
            .context("canonical reconciliation has no registered vector-space revision")?;
        let source = VectorIndex::open_read_only(destination)?;
        check_cancelled()?;
        // Admission failures never authorize falling through to a mutable
        // snapshot of a source whose owner changed during the observation.
        ensure!(
            RebuildDestination::capture(destination)? == before
                && ObservedSemanticFile::capture(&wal_path_for(destination))?.is_none(),
            "semantic source changed while checking unchanged canonical coverage"
        );
        if source.embedder_id() != self.embedder_id()
            || source.embedder_revision() != revision
            || source.dimension() != self.embedder_dimension()
            || source.record_count() != current_doc_ids.len()
            || source.wal_record_count() != 0
        {
            return Ok(None);
        }

        // Borrow IDs from the caller instead of retaining a second string
        // inventory. Explicit removal also detects duplicate physical rows;
        // equal counts or adjacent-only duplicate checks are insufficient.
        let mut remaining = HashSet::new();
        remaining.try_reserve(current_doc_ids.len())?;
        for id in current_doc_ids {
            check_cancelled()?;
            remaining.insert(id.as_str());
        }
        for row in 0..source.record_count() {
            check_cancelled()?;
            if source.is_deleted(row) || !remaining.remove(source.doc_id_at(row)?) {
                return Ok(None);
            }
        }
        if !remaining.is_empty() {
            return Ok(None);
        }
        for row in 0..source.record_count() {
            check_cancelled()?;
            ensure!(
                source.is_vector_usable(row),
                "unchanged canonical coverage has an unusable stored vector at row {row}; rebuild from canonical text"
            );
        }
        ensure!(
            RebuildDestination::capture(destination)? == before
                && ObservedSemanticFile::capture(&wal_path_for(destination))?.is_none(),
            "semantic source changed during unchanged canonical validation"
        );
        check_cancelled()?;
        Ok(Some(source))
    }

    /// Serialize native graph verification/publication with backfill recovery.
    /// The caller retains canonical-source authority; this lease never reclaims
    /// its source or promotes manifest readiness.
    pub fn build_hnsw_index(
        &self,
        vector_index: &VectorIndex,
        data_dir: &Path,
        m: Option<usize>,
        ef_construction: Option<usize>,
    ) -> Result<PathBuf> {
        hnsw::run(self, vector_index, data_dir, m, ef_construction, || {
            self.inner.check_external_cancelled()
        })
    }

    pub(crate) fn completed_backfill_fingerprint(
        &self,
        storage: &FrankenStorage,
        data_dir: &Path,
        manifest: &SemanticManifest,
        tier: TierKind,
        model_revision: &str,
    ) -> Result<Option<String>> {
        self.inner
            .completed_backfill_fingerprint(storage, data_dir, manifest, tier, model_revision)
    }
}

fn write_storage_embedding_batch<F>(
    indexer: &SemanticIndexer,
    pending: &mut Vec<EmbeddingInput>,
    emit: &mut dyn FnMut(EmbeddedMessage) -> Result<()>,
    on_progress: &RefCell<F>,
) -> Result<usize>
where
    F: FnMut(SemanticStorageBuildPhase, usize, usize),
{
    if pending.is_empty() {
        return Ok(0);
    }
    indexer.inner.check_external_cancelled()?;
    (on_progress.borrow_mut())(SemanticStorageBuildPhase::Embedding, 0, pending.len());
    let embedded = indexer.embed_messages_with_progress(pending, |current, total| {
        (on_progress.borrow_mut())(SemanticStorageBuildPhase::Embedding, current, total);
    })?;
    // Release passage text before the native writer copies this batch's vectors.
    pending.clear();
    let count = embedded.len();
    for message in embedded {
        indexer.inner.check_external_cancelled()?;
        emit(message)?;
    }
    Ok(count)
}

fn refuse_publication_sidecars(destination: &Path, canonical_reconciliation: bool) -> Result<()> {
    let mut fec = destination.as_os_str().to_os_string();
    fec.push(".fec");
    // install_replacement handles WAL generation binding, but does not retire
    // an old FEC image. Never let successful replacement leave parity capable
    // of restoring the old generation. Refuse instead of deleting an entry
    // whose recovery ownership has not been admitted by this API.
    for (path, field, reason) in [
        (
            wal_path_for(destination),
            "wal_sidecar",
            "full rebuild refuses an existing WAL; reconcile acknowledged vectors before replacement",
        ),
        (
            PathBuf::from(fec),
            "fec_sidecar",
            "full rebuild refuses an existing FEC sidecar; retire recovery protection through its owner before replacement",
        ),
    ] {
        if canonical_reconciliation && field == "wal_sidecar" {
            continue;
        }
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                return Err(frankensearch::SearchError::InvalidConfig {
                    field: field.into(),
                    value: path.display().to_string(),
                    reason: reason.into(),
                }
                .into());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("inspect semantic destination sidecar"),
        }
    }
    Ok(())
}

/// Keep the inode alive while a replacement is prepared. The wrapping one-byte
/// generation alone cannot detect a different same-generation publication or
/// an in-place change. These observations supplement, not replace, the caller's
/// maintenance lock; they are not a filesystem compare-and-swap primitive.
#[derive(Debug, PartialEq, Eq)]
struct RebuildDestination {
    file: Option<ObservedSemanticFile>,
    generation: Option<u8>,
}

impl RebuildDestination {
    fn capture(path: &Path) -> Result<Self> {
        let file = ObservedSemanticFile::capture(path)?;
        let generation = if file.is_some() {
            Some(
                VectorIndex::peek_compaction_gen(path)
                    .context("inspect semantic destination generation without changing it")?,
            )
        } else {
            None
        };
        ensure!(
            ObservedSemanticFile::capture(path)? == file,
            "semantic destination changed while inspecting its generation"
        );
        Ok(Self { file, generation })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ObservedSemanticFile {
    handle: same_file::Handle,
    len: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl ObservedSemanticFile {
    fn capture(path: &Path) -> Result<Option<Self>> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => ensure!(
                metadata.file_type().is_file(),
                "semantic artifact must be a regular file, not a symlink or directory"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("inspect semantic artifact"),
        }
        let handle = same_file::Handle::from_path(path)?;
        let metadata = handle.as_file().metadata()?;
        ensure!(
            metadata.is_file(),
            "opened semantic artifact is not a regular file"
        );
        #[cfg(unix)]
        let changed = {
            use std::os::unix::fs::MetadataExt;
            (metadata.ctime(), metadata.ctime_nsec())
        };
        Ok(Some(Self {
            handle,
            len: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(unix)]
            changed,
        }))
    }
}

#[cfg(test)]
mod full_rebuild_tests {
    use super::*;

    mod cancellation;
    mod canonical;
    mod hnsw;

    fn embedded(indexer: &SemanticIndexer) -> Result<Vec<EmbeddedMessage>> {
        indexer.embed_messages(&[
            EmbeddingInput::new(1, "first compiler record"),
            EmbeddingInput::new(2, "second network record"),
            EmbeddingInput::new(3, "third checkpoint record"),
        ])
    }

    #[test]
    fn full_rebuild_progress_reports_only_accepted_rows_before_rejection() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let indexer = SemanticIndexer::new("hash", None)?;
        drop(indexer.build_and_save_index(embedded(&indexer)?, temp.path())?);
        let path = vector_index_path(temp.path(), indexer.embedder_id());
        let before = fs::read(&path)?;
        let mut replacement = embedded(&indexer)?;
        replacement[1].embedding[0] = f32::NAN;
        let mut progress = Vec::new();
        assert!(
            indexer
                .build_and_save_index_with_progress(replacement, temp.path(), |accepted| progress
                    .push(accepted),)
                .is_err()
        );
        assert_eq!(progress, vec![1]);
        assert_eq!(fs::read(path)?, before);
        Ok(())
    }

    #[test]
    fn full_rebuild_progress_unwind_preserves_the_installed_generation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let indexer = SemanticIndexer::new("hash", None)?;
        drop(indexer.build_and_save_index(embedded(&indexer)?, temp.path())?);
        let path = vector_index_path(temp.path(), indexer.embedder_id());
        let before = fs::read(&path)?;
        let replacement = embedded(&indexer)?;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = indexer.build_and_save_index_with_progress(replacement, temp.path(), |_| {
                panic!("intentional progress callback interruption");
            });
        }));
        assert!(outcome.is_err());
        assert_eq!(fs::read(&path)?, before);
        assert_eq!(VectorIndex::open_read_only(&path)?.record_count(), 3);
        Ok(())
    }

    #[test]
    fn full_rebuild_first_publication_is_invisible_until_all_callbacks_finish() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let indexer = SemanticIndexer::new("hash", None)?;
        let path = vector_index_path(temp.path(), indexer.embedder_id());
        let mut progress = Vec::new();
        let result = indexer.build_and_save_index_with_progress(
            embedded(&indexer)?,
            temp.path(),
            |accepted| {
                assert!(!path.exists(), "buffered prefix must not be published");
                progress.push(accepted);
            },
        )?;
        assert_eq!(progress, vec![1, 2, 3]);
        assert_eq!(result.path(), path);
        assert_eq!(result.record_count(), 3);
        Ok(())
    }
}

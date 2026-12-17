//! Bounded canonical identity replay for repeated backfill checkpoints.
//!
//! This is a disposable optimization, not a coverage or serving authority. A
//! hit requires the existing descriptor-bound archive/WAL stamps, the exact
//! producer/input context, and an observation outside a database transaction.
//! Every pass still reads the candidate's identities; selected text is reloaded
//! and checked against this inventory before embedding. A checksummed inventory
//! can survive process restarts while the exact archive and input contract stay
//! unchanged, including when it is too large to retain in memory. A complete
//! canonical mutation journal can refresh only changed conversations; missing
//! authority, unexplained file-stamp changes, or a producer change require
//! fresh replay. Journal deltas cover the canonical store's supported writers;
//! they never replace candidate hydration or publication correctness checks.

use super::archive_stability::{
    CanonicalArchiveBoundary, CanonicalDocumentDigestHasher, compute_canonical_document_digest,
    compute_conversation_ids_digest, main_unchanged_and_wal_empty, wal_has_valid_frames,
};
use super::*;
use crate::storage::sqlite::{SemanticArchiveState, database_sidecar_path};
use std::mem::size_of;
use std::sync::Mutex;

mod persist;

#[cfg(test)]
mod tests;

const MAX_RETAINED_BYTES: usize = 128 * 1024 * 1024;

pub(super) struct ReplaySeedKey(ReplayKey);

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ReplayKey {
    archive: BackfillFilePair,
    #[serde(default)]
    archive_wal_empty: Option<bool>,
    #[serde(default)]
    journal: Option<SemanticArchiveState>,
    embedder_id: String,
    vector_revision: String,
    model_revision: String,
    db_fingerprint: String,
    schema_version: u32,
    chunking_version: u32,
    source_ingest_contract: String,
}

impl ReplayKey {
    fn capture(
        indexer: &SemanticIndexer,
        storage: &FrankenStorage,
        plan: &SemanticBackfillStoragePlan,
    ) -> Result<Option<Self>> {
        let vector_revision = indexer.vector_space_revision()?;
        let Some(archive) = BackfillFilePair::archive(storage) else {
            return Ok(None);
        };
        let wal_frames_before = wal_has_valid_frames(&database_sidecar_path(&archive.path, "-wal"));
        // Old archives and malformed optional journal metadata retain the
        // canonical replay path. Never create authority on a read-only probe.
        let journal = match storage.semantic_archive_state() {
            Ok(state) => state,
            Err(error) => {
                tracing::debug!(%error, "semantic replay journal unavailable");
                None
            }
        };
        let current_archive = BackfillFilePair::archive(storage);
        anyhow::ensure!(
            current_archive.as_ref().is_some_and(|current| {
                *current == archive
                    || main_unchanged_and_wal_empty(&archive, wal_frames_before, current)
            }),
            "canonical archive changed while observing semantic replay; retry backfill"
        );
        Ok(Some(Self {
            archive,
            archive_wal_empty: wal_frames_before.map(|has_frames| !has_frames),
            journal,
            embedder_id: indexer.embedder_id().into(),
            vector_revision: vector_revision.into(),
            model_revision: plan.model_revision.clone(),
            db_fingerprint: plan.db_fingerprint.clone(),
            schema_version: SEMANTIC_SCHEMA_VERSION,
            chunking_version: CHUNKING_STRATEGY_VERSION,
            source_ingest_contract: env!("CASS_SOURCE_INGEST_CONTRACT").into(),
        }))
    }

    fn same_archive_or_empty_wal(&self, previous: &Self) -> bool {
        self.archive == previous.archive
            || (previous.archive_wal_empty == Some(true)
                && self.archive_wal_empty == Some(true)
                && main_unchanged_and_wal_empty(&previous.archive, Some(false), &self.archive))
    }

    /// A journal is useful only inside the same physical archive incarnation
    /// and producer contract. Equal sequence with changed stamps is deliberately
    /// a miss: a raw SQL edit must not become an exact-cache hit.
    fn reuse_from(&self, previous: &Self, storage: &FrankenStorage) -> Result<Option<ReplayReuse>> {
        if self.same_archive_or_empty_wal(previous)
            && self.journal == previous.journal
            && self.embedder_id == previous.embedder_id
            && self.vector_revision == previous.vector_revision
            && self.model_revision == previous.model_revision
            && self.db_fingerprint == previous.db_fingerprint
            && self.schema_version == previous.schema_version
            && self.chunking_version == previous.chunking_version
            && self.source_ingest_contract == previous.source_ingest_contract
        {
            return Ok(Some(ReplayReuse::Exact));
        }
        if self.archive.path != previous.archive.path
            || self.archive.main.identity != previous.archive.main.identity
            || self.embedder_id != previous.embedder_id
            || self.vector_revision != previous.vector_revision
            || self.model_revision != previous.model_revision
            || self.schema_version != previous.schema_version
            || self.chunking_version != previous.chunking_version
            || self.source_ingest_contract != previous.source_ingest_contract
            || !semantic_backfill_identity_matches(&previous.db_fingerprint, &self.db_fingerprint)
        {
            return Ok(None);
        }
        let (Some(current), Some(prior)) = (&self.journal, &previous.journal) else {
            return Ok(None);
        };
        if current.archive_id != prior.archive_id || current.mutation_seq <= prior.mutation_seq {
            return Ok(None);
        }
        let Some(changes) = storage.semantic_conversation_changes_since(prior)? else {
            return Ok(None);
        };
        if !changes.complete || changes.state != *current || changes.conversation_ids.is_empty() {
            return Ok(None);
        }
        anyhow::ensure!(
            changes.conversation_ids.iter().all(|id| *id > 0)
                && changes
                    .conversation_ids
                    .windows(2)
                    .all(|pair| pair[0] < pair[1]),
            "semantic replay journal is not strictly ordered"
        );
        Ok(Some(ReplayReuse::Journal(changes.conversation_ids)))
    }
}

enum ReplayReuse {
    Exact,
    Journal(Vec<i64>),
}

#[derive(Debug, PartialEq, Eq)]
struct DocumentIdentity {
    id: Box<str>,
    message_id: u64,
    content_bytes: usize,
}

struct ConversationIdentity {
    conversation_id: i64,
    documents: Box<[DocumentIdentity]>,
}

impl ConversationIdentity {
    // Account for string payloads, identity records, and conservative outer
    // vector growth. This is a retained-payload budget, not an allocator/RSS
    // promise. The current conversation and output sets predate this cache.
    fn retained_bytes(&self) -> Option<usize> {
        self.documents
            .iter()
            .try_fold(size_of::<Self>().checked_mul(2)?, |bytes, document| {
                bytes
                    .checked_add(size_of::<DocumentIdentity>())?
                    .checked_add(document.id.len())
            })
    }
}

struct CachedReplay {
    key: ReplayKey,
    conversations: Vec<ConversationIdentity>,
    retained_bytes: usize,
}

enum ReplayInventory {
    Memory(std::vec::IntoIter<ConversationIdentity>),
    Disk(Box<persist::InventoryReader>),
}

impl ReplayInventory {
    fn next(&mut self, indexer: &SemanticIndexer) -> Result<Option<ConversationIdentity>> {
        indexer.check_external_cancelled()?;
        match self {
            Self::Memory(conversations) => Ok(conversations.next()),
            Self::Disk(reader) => reader.next_conversation(|| indexer.check_external_cancelled()),
        }
    }
}

fn retain_conversation(
    building: &mut Option<CachedReplay>,
    conversation: ConversationIdentity,
    budget: usize,
) {
    let Some(cache) = building.as_mut() else {
        return;
    };
    let bytes = conversation
        .retained_bytes()
        .and_then(|bytes| cache.retained_bytes.checked_add(bytes));
    let Some(bytes) = bytes.filter(|bytes| *bytes <= budget) else {
        // A partial memory inventory cannot be reused. The independent disk
        // writer can still retain the complete stream without this allocation.
        *building = None;
        return;
    };
    let reserved = if cache.conversations.is_empty() {
        cache.conversations.try_reserve_exact(1)
    } else {
        cache.conversations.try_reserve(1)
    };
    if reserved.is_err() {
        *building = None;
        return;
    }
    cache.retained_bytes = bytes;
    cache.conversations.push(conversation);
}

fn stage_inventory(
    indexer: &SemanticIndexer,
    data_dir: &Path,
    path: Option<&Path>,
    key: Option<&ReplayKey>,
    budget: usize,
) -> Result<Option<persist::InventoryWriter>> {
    let (Some(path), Some(key)) = (path, key) else {
        return Ok(None);
    };
    let staged = (|| -> Result<persist::InventoryWriter> {
        fs::create_dir_all(data_dir.join(VECTOR_INDEX_DIR))?;
        persist::InventoryWriter::create(path, key, budget, || indexer.check_external_cancelled())
    })();
    indexer.check_external_cancelled()?;
    match staged {
        Ok(writer) => Ok(Some(writer)),
        Err(error) => {
            tracing::debug!(%error, "semantic replay inventory could not be staged");
            Ok(None)
        }
    }
}

/// One memory inventory per indexer, released with the indexer. The slot is taken
/// before I/O: concurrent callers may do redundant work, but cannot share a
/// mutable scan or use a partially constructed inventory.
pub(super) struct CanonicalReplayCache {
    slot: Mutex<Option<CachedReplay>>,
    max_bytes: usize,
}

impl Default for CanonicalReplayCache {
    fn default() -> Self {
        Self {
            slot: Mutex::new(None),
            max_bytes: resolved_env_usize("CASS_SEMANTIC_REPLAY_CACHE_BYTES", MAX_RETAINED_BYTES)
                .min(MAX_RETAINED_BYTES),
        }
    }
}

#[derive(Default)]
pub(super) struct ReconcileSelection {
    pub(super) retained_rows: retained_rows::RetainedRows,
    // One bit per missing (message, passage) for dense message IDs. Keep the
    // full document string only when its input belongs to this checkpoint.
    missing_blocks: HashMap<(u64, u8), u64>,
    pub(super) missing_count: usize,
    #[cfg(test)]
    current_ids: HashSet<String>,
    pub(super) selected_ids: HashSet<String>,
    pub(super) inputs: Vec<EmbeddingInput>,
    pub(super) selected_conversations: usize,
    pub(super) covered_conversations: u64,
    pub(super) last_covered_conversation: i64,
    pub(super) last_message_id: Option<i64>,
    selected_messages: usize,
    selected_bytes: u64,
    #[cfg(test)]
    pub(super) replayed_conversations: usize,
    #[cfg(not(test))]
    replayed_conversations: usize,
    loaded_selected_conversations: usize,
}

/// Keep a stable canonical archive proof through replay and the final embedding
/// batch, whether the inventory was cached or freshly read. Physical file-pair
/// equality stays the fast path; benign empty-WAL churn, WAL checkpoints, and
/// non-canonical bookkeeping writes verify against the captured canonical
/// boundary and 256-bit replay digests instead of discarding long embedding
/// runs. Any genuine canonical mutation (supported or raw SQL) or descriptor
/// swap still fails closed.
pub(super) struct ReplayProof(Option<ReplayStabilityWitness>);

struct ReplayStabilityWitness {
    boundary: CanonicalArchiveBoundary,
    documents_digest: Option<[u8; 32]>,
    conversation_ids_digest: Option<[u8; 32]>,
}

impl ReplayProof {
    fn from_boundary(boundary: Option<CanonicalArchiveBoundary>) -> Self {
        Self(boundary.map(|boundary| ReplayStabilityWitness {
            boundary,
            documents_digest: None,
            conversation_ids_digest: None,
        }))
    }

    fn bind_digests(&mut self, documents_digest: [u8; 32], conversation_ids_digest: [u8; 32]) {
        if let Some(witness) = self.0.as_mut() {
            witness.documents_digest = Some(documents_digest);
            witness.conversation_ids_digest = Some(conversation_ids_digest);
        }
    }

    pub(super) fn document_digest(&self) -> Option<[u8; 32]> {
        self.0.as_ref().and_then(|witness| witness.documents_digest)
    }

    #[cfg(test)]
    pub(super) fn verify(&self, storage: &FrankenStorage) -> Result<()> {
        self.verify_with_cancel(storage, || Ok(()))
    }

    pub(super) fn verify_with_cancel(
        &self,
        storage: &FrankenStorage,
        mut check_cancelled: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        if let Some(witness) = &self.0 {
            let Some(current) = witness.boundary.same_descriptor(storage) else {
                bail!("canonical archive changed during semantic replay; retry backfill");
            };
            if witness.boundary.physical_or_empty_wal_matches(&current) {
                return Ok(());
            }
            anyhow::ensure!(
                witness
                    .boundary
                    .canonical_metadata_matches(storage, false)?,
                "canonical archive changed during semantic replay; retry backfill"
            );
            let (Some(expected_docs), Some(expected_convs)) =
                (witness.documents_digest, witness.conversation_ids_digest)
            else {
                bail!("canonical archive changed during semantic replay; retry backfill");
            };
            check_cancelled()?;
            let actual_convs = compute_conversation_ids_digest(storage)?;
            anyhow::ensure!(
                actual_convs == expected_convs,
                "canonical archive changed during semantic replay; retry backfill"
            );
            let actual_docs = compute_canonical_document_digest(storage, &mut check_cancelled)?;
            anyhow::ensure!(
                actual_docs == expected_docs,
                "canonical archive changed during semantic replay; retry backfill"
            );
            anyhow::ensure!(
                witness.boundary.same_descriptor(storage).is_some()
                    && witness
                        .boundary
                        .canonical_metadata_matches(storage, false)?,
                "canonical archive changed during semantic replay; retry backfill"
            );
        }
        Ok(())
    }
}

fn visit_documents_with_indexed(
    indexer: &SemanticIndexer,
    storage: &FrankenStorage,
    envelope: &super::super::replay::Envelope,
    indexed: &mut bool,
    mut visit: impl FnMut(DocumentIdentity, EmbeddingInput) -> Result<()>,
) -> Result<()> {
    super::super::replay::visit_packet_embedding_inputs_for_envelope(
        storage,
        envelope,
        indexed,
        |input| {
            if let Some(id) = semantic_doc_id_for_input(&input) {
                visit(
                    DocumentIdentity {
                        id: id.into_boxed_str(),
                        message_id: input.message_id,
                        content_bytes: input.content.len(),
                    },
                    input,
                )?;
            }
            Ok(())
        },
        || indexer.check_external_cancelled(),
    )
}

fn project_envelope(
    indexer: &SemanticIndexer,
    storage: &FrankenStorage,
    envelope: &super::super::replay::Envelope,
    indexed: &mut bool,
) -> Result<ConversationIdentity> {
    let mut documents = Vec::new();
    visit_documents_with_indexed(indexer, storage, envelope, indexed, |document, _| {
        documents.push(document);
        Ok(())
    })?;
    Ok(ConversationIdentity {
        conversation_id: envelope.context.conversation_id,
        documents: documents.into_boxed_slice(),
    })
}

fn visit_documents(
    indexer: &SemanticIndexer,
    storage: &FrankenStorage,
    conversation_id: i64,
    mut visit: impl FnMut(DocumentIdentity, EmbeddingInput) -> Result<()>,
) -> Result<()> {
    super::super::replay::visit_packet_embedding_inputs_for_conversation(
        storage,
        conversation_id,
        |input| {
            if let Some(id) = semantic_doc_id_for_input(&input) {
                visit(
                    DocumentIdentity {
                        id: id.into_boxed_str(),
                        message_id: input.message_id,
                        content_bytes: input.content.len(),
                    },
                    input,
                )?;
            }
            Ok(())
        },
        || indexer.check_external_cancelled(),
    )
}

fn project_conversation_with_indexed(
    indexer: &SemanticIndexer,
    storage: &FrankenStorage,
    conversation_id: i64,
    indexed: &mut bool,
) -> Result<ConversationIdentity> {
    let mut rows = super::super::replay::envelopes(storage, &[conversation_id])?;
    let envelope = rows
        .pop()
        .context("canonical semantic replay parent disappeared")?;
    ensure!(
        rows.is_empty(),
        "single-parent semantic replay returned extra envelopes"
    );
    project_envelope(indexer, storage, &envelope, indexed)
}

impl ReconcileSelection {
    #[allow(clippy::too_many_arguments)]
    fn visit(
        &mut self,
        indexer: &SemanticIndexer,
        storage: &FrankenStorage,
        conversation: &ConversationIdentity,
        existing_ids: &reuse_ids::CandidateIds<'_>,
        plan: &SemanticBackfillStoragePlan,
        caps: SemanticCheckpointCaps,
        sink: &SemanticProgressSink,
    ) -> Result<()> {
        let mut missing_messages = HashSet::new();
        let mut missing_bytes = 0u64;
        let mut missing_positions = Vec::new();
        for (position, document) in conversation.documents.iter().enumerate() {
            let unique = if let Some(row) = existing_ids.row(&document.id)? {
                self.retained_rows.insert(row)
            } else {
                missing_positions.push(position);
                missing_messages.insert(document.message_id);
                missing_bytes =
                    missing_bytes.saturating_add(saturating_u64_from_usize(document.content_bytes));
                // An archive message owns its passage ordinals. Coordinates
                // detect duplicate missing passages but never authorize reuse.
                let identity = crate::search::vector_index::parse_semantic_doc_id(&document.id)
                    .context("invalid missing semantic document identity")?;
                ensure!(
                    identity.message_id == document.message_id,
                    "semantic replay identity has a different message ID"
                );
                let word = self
                    .missing_blocks
                    .entry((identity.message_id / 64, identity.chunk_idx))
                    .or_default();
                let bit = 1 << (identity.message_id % 64);
                let unique = *word & bit == 0;
                *word |= bit;
                self.missing_count += 1;
                #[cfg(test)]
                self.current_ids.insert(document.id.to_string());
                unique
            };
            anyhow::ensure!(
                unique,
                "canonical semantic backfill produced duplicate document {}",
                document.id
            );
        }
        // Identical to the existing whole-conversation selection policy,
        // including its first-conversation exception and later-small-item fit.
        let select = !missing_positions.is_empty()
            && self.selected_conversations < plan.max_conversations.max(1)
            && (self.selected_conversations == 0
                || ((!caps.message_limited()
                    || self
                        .selected_messages
                        .saturating_add(missing_messages.len())
                        <= caps.max_messages)
                    && (!caps.byte_limited()
                        || self.selected_bytes.saturating_add(missing_bytes) <= caps.max_bytes)));
        if missing_positions.is_empty() || select {
            self.covered_conversations = self.covered_conversations.saturating_add(1);
            self.last_covered_conversation = conversation.conversation_id;
        }
        if select {
            self.selected_conversations += 1;
            self.selected_messages = self
                .selected_messages
                .saturating_add(missing_messages.len());
            self.selected_bytes = self.selected_bytes.saturating_add(missing_bytes);
            let mut missing = missing_positions.into_iter().peekable();
            let mut position = 0;
            visit_documents(
                indexer,
                storage,
                conversation.conversation_id,
                |document, input| {
                    ensure!(
                        conversation.documents.get(position) == Some(&document),
                        "canonical semantic projection changed since cached replay; retry backfill"
                    );
                    if missing.next_if_eq(&position).is_some() {
                        let id = i64::try_from(input.message_id).unwrap_or(i64::MAX);
                        self.last_message_id =
                            Some(self.last_message_id.map_or(id, |prior| prior.max(id)));
                        self.selected_ids.insert(document.id.into_string());
                        self.inputs.push(input);
                    }
                    position += 1;
                    Ok(())
                },
            )?;
            ensure!(
                position == conversation.documents.len(),
                "canonical semantic projection lost its input binding"
            );
            self.loaded_selected_conversations += 1;
        }
        sink.emit(
            SemanticProgressEvent::PacketReplayProgress,
            SemanticProgressFields {
                last_conversation_id: Some(conversation.conversation_id),
                rows_processed: Some(saturating_u64_from_usize(
                    self.retained_rows.count + self.missing_count,
                )),
                conversations_in_batch: Some(saturating_u64_from_usize(
                    self.selected_conversations,
                )),
                ..Default::default()
            },
        );
        Ok(())
    }
}

impl CanonicalReplayCache {
    fn effective_memory_budget(&self, frame_budget: usize) -> usize {
        if frame_budget == 0 {
            return 0;
        }
        let rss_cap_mb = SemanticPolicy::compiled_defaults()
            .with_env_overrides()
            .max_backfill_rss_mb;
        if rss_cap_mb == 0 {
            return frame_budget;
        }
        let cap_bytes = rss_cap_mb.saturating_mul(1024 * 1024);
        if let Some(resident_bytes) = responsiveness::process_resident_memory_bytes()
            && resident_bytes >= cap_bytes / 2
        {
            return 0;
        }
        let cap_slice = usize::try_from(cap_bytes / 8).unwrap_or(frame_budget);
        frame_budget.min(cap_slice)
    }

    pub(super) fn capture_seed_key(
        &self,
        indexer: &SemanticIndexer,
        storage: &FrankenStorage,
        plan: &SemanticBackfillStoragePlan,
    ) -> Result<Option<ReplaySeedKey>> {
        Ok(ReplayKey::capture(indexer, storage, plan)?.map(ReplaySeedKey))
    }

    /// Seed the disposable on-disk and in-memory replay inventory from an
    /// already-projected complete single-batch initial build so the very next
    /// incremental backfill after growth gets a journal hit instead of paying
    /// a cold full-archive SQLite replay (GH #595).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn seed_from_full_build(
        &self,
        indexer: &SemanticIndexer,
        storage: &FrankenStorage,
        data_dir: &Path,
        plan: &SemanticBackfillStoragePlan,
        seed_key: Option<ReplaySeedKey>,
        inputs: &[EmbeddingInput],
        conversation_input_spans: &[(i64, usize, usize)],
    ) -> Result<()> {
        let Some(ReplaySeedKey(key)) = seed_key else {
            return Ok(());
        };
        let frame_budget = self
            .max_bytes
            .min(responsiveness::effective_inflight_byte_limit(
                self.max_bytes,
            ));
        if frame_budget == 0 {
            return Ok(());
        }
        let memory_budget = self.effective_memory_budget(frame_budget);
        let cache_path = (env!("CASS_SOURCE_INGEST_REUSE") == "true")
            .then(|| persistent_path(data_dir, plan.tier));
        let mut writer = stage_inventory(
            indexer,
            data_dir,
            cache_path.as_deref(),
            Some(&key),
            frame_budget,
        )?;
        let mut inventory = (memory_budget > 0).then(|| CachedReplay {
            key: key.clone(),
            conversations: Vec::new(),
            retained_bytes: 0,
        });
        if writer.is_none() && inventory.is_none() {
            return Ok(());
        }
        let mut span_idx = 0usize;
        let mut after_id = None;
        loop {
            indexer.check_external_cancelled()?;
            let limit = 1024_i64;
            let (sql, params) = match after_id {
                None => (
                    "SELECT id FROM conversations ORDER BY id LIMIT ?1",
                    vec![ParamValue::from(limit)],
                ),
                Some(id) => (
                    "SELECT id FROM conversations WHERE id > ?1 ORDER BY id LIMIT ?2",
                    vec![ParamValue::from(id), ParamValue::from(limit)],
                ),
            };
            let ids: Vec<i64> = storage
                .raw()
                .query_map_collect(sql, &params, |row| row.get_typed(0))?;
            if ids.is_empty() {
                break;
            }
            for id in ids {
                indexer.check_external_cancelled()?;
                if id <= 0 {
                    // Initial full builds start at `after_conversation_id = 0`,
                    // which skips nonpositive rowids. Do not seed an incomplete
                    // inventory for legacy archives with nonpositive IDs.
                    return Ok(());
                }
                if conversation_input_spans
                    .get(span_idx)
                    .is_some_and(|(conv_id, _, _)| *conv_id < id)
                {
                    // Archive shifted while seeding; abort seeding silently.
                    return Ok(());
                }
                let documents = if let Some(&(conv_id, start, end)) =
                    conversation_input_spans.get(span_idx)
                    && conv_id == id
                {
                    span_idx += 1;
                    let mut docs = Vec::with_capacity(end.saturating_sub(start));
                    for input in &inputs[start..end] {
                        if let Some(doc_id) = semantic_doc_id_for_input(input) {
                            docs.push(DocumentIdentity {
                                id: doc_id.into_boxed_str(),
                                message_id: input.message_id,
                                content_bytes: input.content.len(),
                            });
                        }
                    }
                    docs.into_boxed_slice()
                } else {
                    Box::new([])
                };
                let conversation = ConversationIdentity {
                    conversation_id: id,
                    documents,
                };
                if let Some(staged) = writer.as_mut()
                    && let Err(error) =
                        staged.push(&conversation, || indexer.check_external_cancelled())
                {
                    tracing::debug!(%error, "seeded semantic replay inventory exceeded bounds");
                    writer = None;
                    indexer.check_external_cancelled()?;
                }
                retain_conversation(&mut inventory, conversation, memory_budget);
                after_id = Some(id);
            }
        }
        if span_idx != conversation_input_spans.len() {
            return Ok(());
        }
        if ReplayKey::capture(indexer, storage, plan)?
            .as_ref()
            .is_some_and(|current| {
                current.same_archive_or_empty_wal(&key) && current.journal == key.journal
            })
        {
            if let Some(writer) = writer {
                if let Err(error) = writer.finish(|| indexer.check_external_cancelled()) {
                    tracing::debug!(%error, "seeded semantic replay inventory was not persisted");
                }
                indexer.check_external_cancelled()?;
            }
            if let Some(inventory) = inventory
                && let Ok(mut slot) = self.slot.lock()
            {
                *slot = Some(inventory);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn select(
        &self,
        indexer: &SemanticIndexer,
        storage: &FrankenStorage,
        data_dir: &Path,
        plan: &SemanticBackfillStoragePlan,
        existing_ids: &reuse_ids::CandidateIds<'_>,
        caps: SemanticCheckpointCaps,
        sink: &SemanticProgressSink,
    ) -> Result<(ReconcileSelection, ReplayProof)> {
        indexer.check_external_cancelled()?;
        let key = ReplayKey::capture(indexer, storage, plan)?;
        let budget = self
            .max_bytes
            .min(responsiveness::effective_inflight_byte_limit(
                self.max_bytes,
            ));
        let memory_budget = self.effective_memory_budget(budget);
        // Poison only disables the optimization, never canonical reconciliation.
        let cached = self
            .slot
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .filter(|cached| budget > 0 && cached.retained_bytes <= budget);
        // A local path dependency can change canonicalization without changing
        // the recorded build inputs. Keep the in-memory optimization, but never
        // trust a previous process's inventory in such development builds.
        let cache_path = (budget > 0 && env!("CASS_SOURCE_INGEST_REUSE") == "true")
            .then(|| persistent_path(data_dir, plan.tier));
        let reuse = |previous: &ReplayKey| -> Option<ReplayReuse> {
            match key.as_ref()?.reuse_from(previous, storage) {
                Ok(reuse) => reuse,
                Err(error) => {
                    tracing::debug!(%error, "semantic replay journal rejected; reading canonical archive");
                    None
                }
            }
        };
        let mut source = cached.and_then(|cached| {
            reuse(&cached.key).map(|reuse| {
                (
                    ReplayInventory::Memory(cached.conversations.into_iter()),
                    reuse,
                )
            })
        });
        if source.is_none()
            && key.is_some()
            && let Some(path) = cache_path.as_ref()
        {
            match persist::InventoryReader::open_with_key(path, budget, || {
                indexer.check_external_cancelled()
            }) {
                Ok(Some((previous, reader))) => {
                    source = reuse(&previous)
                        .map(|reuse| (ReplayInventory::Disk(Box::new(reader)), reuse));
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::debug!(%error, "semantic replay inventory unavailable; reading canonical archive");
                }
            }
            // A cancellation reported by the optional cache reader must not
            // turn into an expensive uncached replay.
            indexer.check_external_cancelled()?;
        }
        let boundary = if key.is_some() {
            CanonicalArchiveBoundary::capture(storage, false)?
        } else {
            None
        };
        let mut proof = ReplayProof::from_boundary(boundary);
        let mut selected = ReconcileSelection::default();
        let new_memory_inventory = || {
            key.clone()
                .filter(|_| memory_budget > 0)
                .map(|key| CachedReplay {
                    key,
                    conversations: Vec::new(),
                    retained_bytes: 0,
                })
        };
        let mut inventory = new_memory_inventory();
        let mut cache_hit = false;
        let mut disk_hit = false;
        let mut journal_hit = false;
        let mut writer = None;
        let mut indexed = super::super::replay::unique_conversation_index(storage);
        let mut doc_hasher = CanonicalDocumentDigestHasher::new();
        let mut conv_hasher = blake3::Hasher::new();
        conv_hasher.update(b"cass-canonical-conversation-ids-v1\0");
        let mut conv_count = 0_u64;
        let visit = |selected: &mut ReconcileSelection,
                     conversation: ConversationIdentity,
                     inventory: &mut Option<CachedReplay>,
                     writer: &mut Option<persist::InventoryWriter>,
                     doc_hasher: &mut CanonicalDocumentDigestHasher,
                     conv_hasher: &mut blake3::Hasher,
                     conv_count: &mut u64|
         -> Result<()> {
            conv_hasher.update(&conversation.conversation_id.to_le_bytes());
            *conv_count = conv_count.saturating_add(1);
            for document in &conversation.documents {
                doc_hasher.update_document(
                    &document.id,
                    document.message_id,
                    document.content_bytes,
                );
            }
            selected.visit(
                indexer,
                storage,
                &conversation,
                existing_ids,
                plan,
                caps,
                sink,
            )?;
            if let Some(staged) = writer.as_mut()
                && let Err(error) =
                    staged.push(&conversation, || indexer.check_external_cancelled())
            {
                tracing::debug!(%error, "semantic replay inventory exceeded its bounds or could not be written");
                *writer = None;
                indexer.check_external_cancelled()?;
            }
            retain_conversation(inventory, conversation, memory_budget);
            Ok(())
        };
        if let Some((mut source, reuse)) = source {
            let from_disk = matches!(&source, ReplayInventory::Disk(_));
            let (changed, from_journal) = match reuse {
                ReplayReuse::Exact => (Vec::new(), false),
                ReplayReuse::Journal(changed) => (changed, true),
            };
            if from_journal {
                writer = stage_inventory(
                    indexer,
                    data_dir,
                    cache_path.as_deref(),
                    key.as_ref(),
                    budget,
                )?;
            }
            let replayed = (|| -> Result<()> {
                let mut changed = changed.into_iter().peekable();
                let mut saved = source.next(indexer)?;
                while saved.is_some() || changed.peek().is_some() {
                    indexer.check_external_cancelled()?;
                    let use_changed = changed.peek().is_some_and(|id| {
                        saved.as_ref().is_none_or(|old| *id <= old.conversation_id)
                    });
                    let conversation = if use_changed {
                        let id = changed
                            .next()
                            .context("semantic replay lost its dirty cursor")?;
                        if saved.as_ref().is_some_and(|old| old.conversation_id == id) {
                            // Consume even discarded frames so a corrupt old
                            // inventory cannot authenticate a merged prefix.
                            saved = source.next(indexer)?;
                        }
                        let exists: i64 = storage.raw().query_row_map(
                            "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1)",
                            &[ParamValue::from(id)],
                            |row| row.get_typed(0),
                        )?;
                        if exists == 0 {
                            continue;
                        }
                        // A dirty parent may exceed caps or already be
                        // covered. Retain text only for the selected batch,
                        // just as on a full canonical replay.
                        let conversation =
                            project_conversation_with_indexed(indexer, storage, id, &mut indexed)?;
                        selected.replayed_conversations += 1;
                        conversation
                    } else {
                        let conversation = saved
                            .take()
                            .context("semantic replay lost its saved cursor")?;
                        saved = source.next(indexer)?;
                        conversation
                    };
                    visit(
                        &mut selected,
                        conversation,
                        &mut inventory,
                        &mut writer,
                        &mut doc_hasher,
                        &mut conv_hasher,
                        &mut conv_count,
                    )?;
                }
                // Disk records remain tentative until counts, checksum, and
                // EOF agree. No partially checked inputs escape this scope.
                let mut finalized_conv = conv_hasher.clone();
                finalized_conv.update(&conv_count.to_le_bytes());
                proof.bind_digests(
                    std::mem::replace(&mut doc_hasher, CanonicalDocumentDigestHasher::new())
                        .finish(),
                    *finalized_conv.finalize().as_bytes(),
                );
                proof.verify_with_cancel(storage, || indexer.check_external_cancelled())
            })();
            match replayed {
                Ok(()) => {
                    cache_hit = true;
                    disk_hit = from_disk;
                    journal_hit = from_journal;
                }
                Err(error) => {
                    indexer.check_external_cancelled()?;
                    proof.verify_with_cancel(storage, || indexer.check_external_cancelled())?;
                    tracing::debug!(%error, "semantic replay inventory rejected; discarding tentative selection");
                    selected = ReconcileSelection::default();
                    inventory = new_memory_inventory();
                    writer = None;
                    doc_hasher = CanonicalDocumentDigestHasher::new();
                    conv_hasher = blake3::Hasher::new();
                    conv_hasher.update(b"cass-canonical-conversation-ids-v1\0");
                    conv_count = 0;
                    if let Some(witness) = proof.0.as_mut() {
                        witness.documents_digest = None;
                        witness.conversation_ids_digest = None;
                    }
                }
            }
        }
        if !cache_hit {
            writer = stage_inventory(
                indexer,
                data_dir,
                cache_path.as_deref(),
                key.as_ref(),
                budget,
            )?;
            let mut after_id = None;
            loop {
                indexer.check_external_cancelled()?;
                // All signed SQLite rowids are valid canonical parents. A
                // sentinel of zero would discard nonpositive IDs; arithmetic
                // at either end of the rowid range can overflow.
                let limit = DEFAULT_SEMANTIC_RECONCILIATION_SCAN_CONVERSATIONS as i64;
                let (sql, params) = match after_id {
                    None => (
                        "SELECT id FROM conversations ORDER BY id LIMIT ?1",
                        vec![ParamValue::from(limit)],
                    ),
                    Some(id) => (
                        "SELECT id FROM conversations WHERE id > ?1 ORDER BY id LIMIT ?2",
                        vec![ParamValue::from(id), ParamValue::from(limit)],
                    ),
                };
                let ids: Vec<i64> = storage
                    .raw()
                    .query_map_collect(sql, &params, |row| row.get_typed(0))?;
                if ids.is_empty() {
                    break;
                }
                anyhow::ensure!(
                    ids.windows(2).all(|pair| pair[0] < pair[1])
                        && after_id.is_none_or(|previous| ids[0] > previous),
                    "canonical semantic replay cursor did not advance"
                );
                let envelopes = super::super::replay::envelopes(storage, &ids)?;
                for envelope in &envelopes {
                    indexer.check_external_cancelled()?;
                    let id = envelope.context.conversation_id;
                    let conversation = project_envelope(indexer, storage, envelope, &mut indexed)?;
                    selected.replayed_conversations += 1;
                    visit(
                        &mut selected,
                        conversation,
                        &mut inventory,
                        &mut writer,
                        &mut doc_hasher,
                        &mut conv_hasher,
                        &mut conv_count,
                    )?;
                    after_id = Some(id);
                }
            }
            conv_hasher.update(&conv_count.to_le_bytes());
            proof.bind_digests(doc_hasher.finish(), *conv_hasher.finalize().as_bytes());
        }
        indexer.check_external_cancelled()?;
        proof.verify_with_cancel(storage, || indexer.check_external_cancelled())?;
        let retained_bytes = inventory.as_ref().map_or(0, |cache| cache.retained_bytes);
        if let (Some(current_key), Some(expected_key)) =
            (ReplayKey::capture(indexer, storage, plan)?, key.as_ref())
            && current_key.same_archive_or_empty_wal(expected_key)
            && current_key.journal == expected_key.journal
        {
            // A cold or journal pass streamed every frame to private scratch.
            // Install only after source verification; an exact hit writes none.
            if let Some(writer) = writer {
                if let Err(error) = writer.finish(|| indexer.check_external_cancelled()) {
                    tracing::debug!(%error, "semantic replay inventory was not persisted; memory reuse remains available");
                }
                indexer.check_external_cancelled()?;
            }
            if let Some(inventory) = inventory
                && let Ok(mut slot) = self.slot.lock()
            {
                *slot = Some(inventory);
            }
        }
        // Persisting a large inventory is optional I/O, but its time still
        // belongs to this selection. Refuse a concurrent write before handing
        // inputs to an expensive embedding batch.
        proof.verify_with_cancel(storage, || indexer.check_external_cancelled())?;
        tracing::debug!(
            cache_hit,
            disk_hit,
            journal_hit,
            canonical_conversations_replayed = selected.replayed_conversations,
            selected_conversations_reloaded = selected.loaded_selected_conversations,
            retained_identity_bytes = retained_bytes,
            "canonical semantic replay selection complete"
        );
        drop(std::mem::take(&mut selected.missing_blocks));
        Ok((selected, proof))
    }
}

fn persistent_path(data_dir: &Path, tier: TierKind) -> PathBuf {
    // One replaceable cache per tier bounds disk growth. The serialized key,
    // not this pathname, binds the selected archive and producer identities.
    data_dir
        .join(VECTOR_INDEX_DIR)
        .join(format!(".canonical-replay-{}.bin", tier.as_str()))
}

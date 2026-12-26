//! Immutable canonical identity admission for legacy semantic owners. These
//! artifacts have no candidate-level coverage proof, so any later destructive
//! identity mutation invalidates the whole retained generation.

use super::*;
use crate::search::ann_index::in_protected_publication_namespace;
use crate::search::semantic_manifest::{ArtifactRecord, HnswRecord};
use crate::storage::sqlite::SemanticArchiveState;

/// Retain the exact ledger used to nominate both files through the canonical
/// freshness check. A later publication cannot authorize this selection.
pub(super) struct Monolith {
    pub(super) manifest: SemanticManifest,
    index_path: PathBuf,
    ann_path: Result<Option<PathBuf>, String>,
}

impl Monolith {
    pub(super) fn select(data_dir: &Path, embedder_id: &str) -> Result<Self, SemanticAvailability> {
        let failed = |context| SemanticAvailability::LoadFailed { context };
        let publication = SemanticManifest::load(data_dir)
            .map_err(|error| failed(format!("reading semantic artifact ledger: {error}")))?;
        let has_ledger = publication.is_some();
        let manifest = publication.unwrap_or_default();
        // Coverage was probed first. If a publisher installed a certificate
        // in between, its protected image requires the certified reader.
        if manifest.coverage.contains_key(embedder_id) {
            return Err(failed(
                "semantic coverage changed during admission; retry search".to_owned(),
            ));
        }
        let record = monolithic_record(&manifest, embedder_id);
        // Invalidation can remove a slot without unlinking the old file.
        // Only archives predating the ledger may discover it by basename.
        if has_ledger && record.is_none_or(|record| !record.ready) {
            let tier = producer_tier(embedder_id).as_str();
            // Publication writes records ready. This version clears `ready` only
            // when a backfill starts on a generation without a coverage
            // certificate (`revoke_backfill_serving`).
            let reason = if record.is_some() {
                format!(
                    "the {tier} artifact for {embedder_id} is withheld until an unfinished rebuild \
                     publishes it: without a coverage certificate (written only on Unix) a generation \
                     is not served during a rebuild; run 'cass index --semantic' to finish it"
                )
            } else {
                format!(
                    "no {tier} artifact is published for {embedder_id}; run 'cass index --semantic' to build it"
                )
            };
            return Err(SemanticAvailability::IndexStale {
                embedder_id: embedder_id.to_owned(),
                reason,
            });
        }
        let index_path = match record {
            Some(record) => {
                checked_monolithic_path(data_dir, &record.index_path).map_err(failed)?
            }
            None => vector_index_path(data_dir, embedder_id),
        };
        if !semantic_artifact_candidate_exists(&index_path).map_err(failed)? {
            return Err(SemanticAvailability::IndexMissing { index_path });
        }
        let ann_path = match record {
            Some(record) => serving_ann_path(&manifest, record, data_dir),
            None => Ok(select_existing_ann_candidate(hnsw_index_path(
                data_dir,
                embedder_id,
            ))),
        };
        Ok(Self {
            manifest,
            index_path,
            ann_path,
        })
    }

    pub(super) fn open(
        &self,
        embedder_id: &str,
        dimension: usize,
    ) -> Result<SemanticIndexArtifact, String> {
        if let Some(record) = monolithic_record(&self.manifest, embedder_id)
            && (record.dimension != dimension
                || record.schema_version != crate::search::policy::SEMANTIC_SCHEMA_VERSION
                || record.chunking_version != crate::search::policy::CHUNKING_STRATEGY_VERSION
                || record.tier != producer_tier(embedder_id))
        {
            return Err(
                "semantic artifact ledger has an incompatible producer contract".to_owned(),
            );
        }
        let ann_path = self.ann_path.as_ref().ok().cloned().flatten();
        let artifact =
            open_validated_semantic_artifact(&self.index_path, ann_path, embedder_id, dimension)?;
        Ok(if self.ann_path.is_err() {
            artifact.with_rejected_ann_path()
        } else {
            artifact
        })
    }
}

/// Open the vector source selected for explicit ANN maintenance. This uses the
/// serving reader's source checks without opening the archive, loading model
/// weights, or claiming that the generation covers today's canonical rows.
pub(crate) fn open_hnsw_maintenance_source(
    data_dir: &Path,
    manifest: &SemanticManifest,
    tier: TierKind,
    record: &ArtifactRecord,
) -> anyhow::Result<SemanticIndexArtifact> {
    if let Some(refusal) = selected_generation_owner_requirement(data_dir) {
        anyhow::bail!("{}", refusal.summary());
    }
    let id = record.embedder_id.as_str();
    let dimension = if let Some(dimension) =
        crate::search::external_embedder::external_identity_dimension(id)
    {
        dimension
    } else {
        crate::indexer::semantic_local_embedder_metadata(id)
            .filter(|(canonical, _)| canonical == id)
            .map(|(_, dimension)| dimension)
            .ok_or_else(|| anyhow::anyhow!("unknown semantic producer {id}"))?
    };
    anyhow::ensure!(
        record.ready
            && record.tier == tier
            && tier == producer_tier(id)
            && record.dimension == dimension
            && record.schema_version == crate::search::policy::SEMANTIC_SCHEMA_VERSION
            && record.chunking_version == crate::search::policy::CHUNKING_STRATEGY_VERSION
            && record.model_revision == crate::indexer::semantic_model_revision_for_embedder_id(id),
        "incompatible semantic producer contract for {id}"
    );
    if let Some(certificate) = manifest.coverage.get(id) {
        let at_publication = crate::search::vector_index::SemanticCoverageSnapshot::at_snapshot(
            certificate,
            certificate.mutation_seq,
            certificate.max_message_id,
        );
        return super::coverage::authenticate_artifact(
            data_dir,
            record,
            certificate.clone(),
            dimension,
            at_publication,
            None,
        );
    }

    let path = checked_monolithic_path(data_dir, &record.index_path).map_err(anyhow::Error::msg)?;
    let artifact =
        open_validated_semantic_artifact(&path, None, id, dimension).map_err(anyhow::Error::msg)?;
    anyhow::ensure!(
        u64::try_from(artifact.index().record_count())? == record.doc_count,
        "published vector count does not match the selected semantic artifact"
    );
    Ok(artifact)
}

/// A query may load only the ready accelerator bound to this vector's tier
/// and producer. An invalid optional path leaves exact retrieval available.
pub(super) fn serving_ann_path(
    manifest: &SemanticManifest,
    record: &ArtifactRecord,
    data_dir: &Path,
) -> Result<Option<PathBuf>, String> {
    declared_ann(manifest, record)
        .filter(|ann| ann.ready)
        .map(|ann| checked_monolithic_path(data_dir, &ann.index_path))
        .transpose()
}

/// Presence probes can stat a rejected final entry without crossing a redirected
/// parent or entering a protected publication's directory.
pub(in crate::search) fn declared_ann_path(
    manifest: &SemanticManifest,
    record: &ArtifactRecord,
    data_dir: &Path,
) -> Option<PathBuf> {
    let recorded = &declared_ann(manifest, record)?.index_path;
    let relative = Path::new(recorded);
    if !semantic_shard_artifact_path_is_safe(recorded)
        || in_protected_publication_namespace(relative)
    {
        return None;
    }
    if let Some(parent) = relative
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        checked_semantic_shard_path(data_dir, parent.to_str()?).ok()?;
    }
    Some(data_dir.join(relative))
}

fn checked_monolithic_path(data_dir: &Path, recorded: &str) -> Result<PathBuf, String> {
    if in_protected_publication_namespace(Path::new(recorded)) {
        return Err("semantic artifact path requires its publication owner".to_owned());
    }
    checked_semantic_shard_path(data_dir, recorded)
}

fn producer_tier(embedder_id: &str) -> TierKind {
    if embedder_id == HashEmbedder::default().id() {
        TierKind::Fast
    } else {
        TierKind::Quality
    }
}

pub(in crate::search) fn monolithic_record<'a>(
    manifest: &'a SemanticManifest,
    embedder_id: &str,
) -> Option<&'a ArtifactRecord> {
    let slot = match producer_tier(embedder_id) {
        TierKind::Fast => manifest.fast_tier.as_ref(),
        TierKind::Quality => manifest.quality_tier.as_ref(),
    };
    slot.filter(|record| record.embedder_id == embedder_id)
}

fn declared_ann<'a>(
    manifest: &'a SemanticManifest,
    record: &ArtifactRecord,
) -> Option<&'a HnswRecord> {
    manifest
        .hnsw
        .as_ref()
        .filter(|ann| ann.base_tier == record.tier && ann.embedder_id == record.embedder_id)
}

pub(super) fn capture(storage: &FrankenStorage) -> Result<SemanticArchiveState, String> {
    storage
        .semantic_archive_state()
        .map_err(|error| {
            format!("legacy semantic authority unavailable; rebuild semantic artifacts: {error:#}")
        })?
        .ok_or_else(|| {
            "legacy semantic authority unavailable; rebuild semantic artifacts".to_string()
        })
}

pub(super) fn validate(
    storage: &FrankenStorage,
    authority: &SemanticArchiveState,
) -> Result<(), String> {
    let invalidated = storage
        .semantic_invalidations_after(authority)
        .map_err(|error| format!("legacy semantic authority validation failed: {error:#}"))?;
    if invalidated {
        return Err("legacy semantic authority changed; rebuild semantic artifacts".to_string());
    }
    Ok(())
}

pub(super) fn seal(
    storage: &FrankenStorage,
    authority: &SemanticArchiveState,
    artifacts: Vec<SemanticIndexArtifact>,
) -> Result<Vec<SemanticIndexArtifact>, String> {
    validate(storage, authority)?;
    artifacts
        .into_iter()
        .map(|artifact| {
            if artifact.coverage_certificate().is_some() {
                Ok(artifact)
            } else {
                artifact
                    .with_legacy_authority(authority)
                    .map_err(|error| format!("legacy semantic authority binding failed: {error:#}"))
            }
        })
        .collect()
}

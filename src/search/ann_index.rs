//! Approximate nearest-neighbor (ANN) reporting and accelerator maintenance.
//!
//! cass uses frankensearch's HNSW implementation for approximate semantic search.
//! Requested maintenance verifies the persisted native graph against its source
//! before preserving it or publishing a replacement. It never loads a model or
//! generates embeddings.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use frankensearch::index::{HnswConfig, HnswIndex, VectorIndex};

use crate::search::semantic_manifest::{
    ArtifactRecord, SemanticCurrentPointerV1, SemanticManifest, SemanticShardManifest, TierKind,
    semantic_shard_artifact_path_is_safe,
};
use crate::search::vector_index::{VECTOR_INDEX_DIR, vector_index_path};

/// Why native retrieval was replaced by the complete exact cohort.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AnnExactFallbackReason {
    /// Metadata filtering removed candidates before the message page filled.
    FilteredCandidateUnderfill,
    /// Multiple chunks or duplicate messages occupied the native windows.
    MessageCandidateUnderfill,
    /// A native shard query failed after owner and query validation. Native
    /// counters cover completed shard calls only; failed-call work is unknown.
    NativeSearchFailed,
    /// Durable updates extend or supersede the main slab covered by HNSW.
    /// A main-only native page cannot certify the complete retained snapshot.
    WalDeltaRequiresExact,
    /// Equal-score chunks from different native passes or partitions lack
    /// enough row provenance to preserve the incumbent exact tie order.
    ChunkTieRequiresExact,
}

/// Work done by the complete exact cohort after native underfill, failure,
/// or an ambiguous chunk tie.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AnnExactFallbackStats {
    pub reason: AnnExactFallbackReason,
    pub shard_count: usize,
    /// Includes exact refills, not the preceding native search time.
    pub search_time_us: u64,
    /// Distinct candidates before hydration, noise filtering, and pagination.
    pub returned_messages: usize,
}

/// A shard whose optional accelerator was refused, not whose vectors were lost.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AnnExactShardFallback {
    /// Zero-based ordinal in the retained, ordered semantic cohort.
    pub shard: usize,
    pub reason: crate::search::vector_index::SemanticAnnUnavailableReason,
}

/// Exact work on only the unavailable shards, performed once before native
/// refills. Native counters do not include these vectors, hits or elapsed time.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AnnPartialExactStats {
    pub shards: Vec<AnnExactShardFallback>,
    pub search_time_us: u64,
    /// Distinct candidates retained from the exact subset before global merge.
    pub returned_messages: usize,
}

/// Statistics from an ANN search operation.
///
/// These metrics help users understand the quality/speed tradeoff of approximate search.
///
/// Native calls, canonical rescoring and exact fallback have separate counters.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct AnnSearchStats {
    /// Total vectors in the HNSW index.
    pub index_size: usize,
    /// Dimension of vectors.
    pub dimension: usize,
    /// ef parameter used for this search (higher = more accurate but slower).
    pub ef_search: usize,
    /// Number of results requested (k).
    pub k_requested: usize,
    /// Number of results returned.
    pub k_returned: usize,
    /// Native backend search time in microseconds, including its own repairs.
    /// Additional CASS exact recovery is measured in `exact_fallback`.
    pub search_time_us: u64,
    /// Estimated recall based on ef/k ratio.
    ///
    /// Formula: min(1.0, 0.9 + 0.1 * log2(ef / k))
    /// This is an empirical estimate; actual recall depends on data distribution.
    /// Zero after native failure: an incomplete cohort has no recall estimate.
    pub estimated_recall: f32,
    /// Whether the returned candidate ranking remains approximate. False when
    /// the complete retained exact cohort replaced the native candidates.
    pub is_approximate: bool,
    /// Native counters above remain measurements of native work, not counts of
    /// exact results. This receipt identifies the separate recovery operation;
    /// `estimated_recall` remains the native heuristic, not an exact certificate.
    /// For `native_search_failed`, counters include only completed shard calls;
    /// they exclude the failed call and are not totals for the complete cohort.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exact_fallback: Option<AnnExactFallbackStats>,
    /// Present for a mixed native/exact plan. This does not certify the native
    /// ranking as exact and does not replace complete-cohort recovery above.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial_exact: Option<AnnPartialExactStats>,
    /// Canonical rescoring of bounded native candidates in a mixed plan, using
    /// the retained source's exact dot kernel rather than restored ANN distances.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_rescore: Option<AnnCandidateRescoreStats>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct AnnCandidateRescoreStats {
    pub candidates: usize,
    /// Includes physical-row ordering before canonical scoring and collapse.
    pub search_time_us: u64,
}

/// Default on-disk location for the HNSW index for a given embedder.
#[must_use]
pub fn hnsw_index_path(data_dir: &Path, embedder_id: &str) -> PathBuf {
    data_dir
        .join(VECTOR_INDEX_DIR)
        .join(format!("hnsw-{embedder_id}.chsw"))
}

pub(crate) struct HnswMaintenancePath {
    pub(crate) path: PathBuf,
    pub(crate) relative_path: String,
}

fn maintenance_path_identity(path: &Path, cwd: &Path) -> Result<PathBuf> {
    let absolute = cwd.join(path);
    let mut pending: std::collections::VecDeque<_> = absolute
        .components()
        .map(|component| component.as_os_str().to_os_string())
        .collect();
    let mut resolved = PathBuf::new();
    let mut links = 0;
    // canonicalize alone cannot reserve a missing archive reached through a
    // dangling symlink. Follow existing links even when their targets are
    // absent, preserving link/.. semantics and refusing cycles or unreadable
    // identities instead of treating them as unrelated output names.
    while let Some(part) = pending.pop_front() {
        for component in Path::new(&part).components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    resolved.pop();
                }
                std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                    resolved.push(component.as_os_str());
                }
                std::path::Component::Normal(_) => {
                    resolved.push(component.as_os_str());
                    match std::fs::symlink_metadata(&resolved) {
                        Ok(metadata) if metadata.file_type().is_symlink() => {
                            anyhow::ensure!(
                                links < 40,
                                "HNSW path identity exceeds the symbolic-link resolution limit"
                            );
                            links += 1;
                            let target = std::fs::read_link(&resolved)
                                .context("reading protected HNSW path identity link")?;
                            resolved.pop();
                            for component in target.components().rev() {
                                pending.push_front(component.as_os_str().to_os_string());
                            }
                        }
                        Ok(_) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(error).context("inspecting protected HNSW path identity");
                        }
                    }
                }
            }
        }
    }
    Ok(crate::normalize_path_identity(&resolved))
}

fn portable_path_key(path: &Path, cwd: &Path) -> Result<Vec<String>> {
    Ok(maintenance_path_identity(path, cwd)?
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect())
}

/// These stores have independent owners and admission contracts.
pub(crate) fn in_protected_publication_namespace(path: &Path) -> bool {
    in_vector_namespace(path, &["titles", "served", "generations"])
}

fn in_vector_namespace(path: &Path, namespaces: &[&str]) -> bool {
    let mut components = path.components();
    components.next().is_some_and(|component| {
        component
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case("vector_index")
    }) && components.next().is_some_and(|component| {
        let component = component.as_os_str().to_string_lossy();
        namespaces
            .iter()
            .any(|namespace| component.eq_ignore_ascii_case(namespace))
    })
}

/// Maintain the accelerator selected by the same ledger as its vector source.
/// Revocation changes readiness, not ownership of the declared path. Only an
/// absent or differently bound declaration permits the conventional location.
/// This resolves paths and checks file identities without opening SQLite.
pub(crate) fn hnsw_maintenance_path(
    data_dir: &Path,
    db_path: &Path,
    manifest: &SemanticManifest,
    tier: TierKind,
    artifact: &ArtifactRecord,
) -> Result<HnswMaintenancePath> {
    anyhow::ensure!(
        artifact.tier == tier,
        "semantic artifact tier does not match its ledger slot"
    );
    let relative_path = if let Some(record) = manifest
        .hnsw
        .as_ref()
        .filter(|record| record.base_tier == tier && record.embedder_id == artifact.embedder_id)
    {
        record.index_path.clone()
    } else {
        hnsw_index_path(data_dir, &artifact.embedder_id)
            .strip_prefix(data_dir)?
            .to_string_lossy()
            .into_owned()
    };
    anyhow::ensure!(
        semantic_shard_artifact_path_is_safe(&relative_path),
        "HNSW accelerator path is not a safe relative path: {relative_path:?}"
    );
    let path = data_dir.join(&relative_path);
    // Independent title and immutable semantic publications have their own
    // writers. Historical, unselected artifacts remain protected as well.
    anyhow::ensure!(
        !in_protected_publication_namespace(Path::new(&relative_path))
            && !in_vector_namespace(Path::new(&relative_path), &["shards"]),
        "HNSW accelerator path collides with a reserved semantic publication namespace: {}",
        path.display()
    );
    anyhow::ensure!(
        crate::search::semantic_manifest::selection::optional_ann_path_is_safe(data_dir, &path),
        "HNSW accelerator path has an unsafe entry or parent: {}",
        path.display()
    );

    // A manifest controls the accelerator location, not permission to replace
    // its source vectors, canonical history, publication ledger or privacy fence.
    let cwd = std::env::current_dir()?;
    let database_identity = maintenance_path_identity(db_path, &cwd)?;
    let mut protected = vec![
        db_path.to_path_buf(),
        SemanticManifest::path(data_dir),
        SemanticCurrentPointerV1::path(data_dir),
        data_dir.join("vector_index/semantic_manifest.json.lock"),
        SemanticShardManifest::path(data_dir),
        data_dir.join("vector_index/current.lock"),
        data_dir.join("index-run.lock"),
        data_dir.join("semantic-backfill-artifacts.lock"),
        crate::search::privacy::state_path_for_database(db_path),
        crate::search::privacy::state_path_for_database(&database_identity),
    ];
    // Engines may derive sidecar names from the resolved database filename.
    // Reserve both spellings; appending a suffix to an alias alone misses the
    // target's WAL/SHM/journal when the database itself is a symbolic link.
    for database in [db_path, database_identity.as_path()] {
        // The writer lease owns its open inode. Replacing this pathname with
        // an accelerator would let another writer acquire a fresh inode while
        // the first writer still holds the original exclusive lock.
        for suffix in ["-wal", "-shm", "-journal", ".cass-index-run.lock"] {
            let mut sidecar = database.as_os_str().to_os_string();
            sidecar.push(suffix);
            protected.push(PathBuf::from(sidecar));
        }
    }
    let protect_vectors = |paths: &mut Vec<PathBuf>, vector: PathBuf| {
        paths.push(frankensearch::index::wal_path_for(&vector));
        paths.push(vector);
    };
    for record in [manifest.fast_tier.as_ref(), manifest.quality_tier.as_ref()]
        .into_iter()
        .flatten()
    {
        if semantic_shard_artifact_path_is_safe(&record.index_path) {
            protect_vectors(&mut protected, data_dir.join(&record.index_path));
        }
        protect_vectors(
            &mut protected,
            vector_index_path(data_dir, &record.embedder_id),
        );
    }
    // Shard producers normally write under vector_index/shards, which is
    // already reserved in its entirety. Retained ledgers may select other
    // paths. Their graphs and vector WALs have independent publication owners.
    let shard_ledger = SemanticShardManifest::path(data_dir);
    anyhow::ensure!(
        crate::search::semantic_manifest::selection::optional_ann_path_is_safe(
            data_dir,
            &shard_ledger
        ),
        "HNSW shard ownership ledger has an unsafe entry or parent: {}",
        shard_ledger.display()
    );
    if let Some(shards) = SemanticShardManifest::load(data_dir)
        .context("reading shard asset ownership for HNSW maintenance")?
    {
        for shard in shards.shards {
            let custom_path = |relative: &str| {
                (semantic_shard_artifact_path_is_safe(relative)
                    && !in_vector_namespace(Path::new(relative), &["shards"]))
                .then(|| data_dir.join(relative))
            };
            if let Some(path) = custom_path(&shard.index_path) {
                protect_vectors(&mut protected, path);
            }
            if let Some(path) = shard.ann_index_path.as_deref().and_then(custom_path) {
                protected.push(path);
            }
        }
    }
    for certificate in manifest.coverage.values() {
        for relative in [&certificate.artifact_path, &certificate.parent_path] {
            if semantic_shard_artifact_path_is_safe(relative) {
                protected.push(data_dir.join(relative));
            }
        }
    }
    let candidate_metadata = match std::fs::metadata(&path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("inspecting HNSW accelerator path"),
    };
    if candidate_metadata
        .as_ref()
        .is_some_and(|metadata| metadata.is_file())
    {
        let file =
            crate::search::semantic_coverage::open_semantic_proof_file(data_dir, &relative_path)?;
        let links =
            crate::search::semantic_manifest::semantic_file_link_count(&file, &file.metadata()?)?;
        anyhow::ensure!(
            links.is_none_or(|links| links == 1),
            "HNSW accelerator path is hard-linked to another artifact: {}",
            path.display()
        );
    }
    // Reserve names before they exist, including aliases through existing or
    // dangling links and case-insensitive spellings.
    let candidate_key = portable_path_key(&path, &cwd)?;
    for protected_path in protected {
        anyhow::ensure!(
            candidate_key != portable_path_key(&protected_path, &cwd)?,
            "HNSW accelerator path collides with protected archive data: {}",
            protected_path.display()
        );
        let Some(candidate) = candidate_metadata
            .as_ref()
            .filter(|metadata| metadata.is_file())
        else {
            continue;
        };
        let protected_metadata = match std::fs::metadata(&protected_path) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context("inspecting protected archive path"),
        };
        #[cfg(unix)]
        let aliases = {
            use std::os::unix::fs::MetadataExt;
            candidate.dev() == protected_metadata.dev()
                && candidate.ino() == protected_metadata.ino()
        };
        #[cfg(not(unix))]
        let aliases = {
            let _ = (candidate, protected_metadata);
            same_file::is_same_file(&path, &protected_path)?
        };
        anyhow::ensure!(
            !aliases,
            "HNSW accelerator path aliases protected archive data: {}",
            protected_path.display()
        );
    }
    Ok(HnswMaintenancePath {
        path,
        relative_path,
    })
}

/// Admissibility of the persisted accelerator, using the runtime's native-only
/// loader. A graph rebuilt in memory is never evidence of a current sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HnswAcceleratorState {
    Missing,
    InvalidEntry,
    NativeValid,
    StaleOrLegacy,
    Unreadable,
}

impl HnswAcceleratorState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::InvalidEntry => "invalid_entry",
            Self::NativeValid => "native_valid",
            Self::StaleOrLegacy => "stale_or_legacy",
            Self::Unreadable => "unreadable",
        }
    }

    pub(crate) fn is_current(self) -> bool {
        matches!(self, Self::NativeValid)
    }
}

/// Classify without writing, embedding, or rebuilding an in-memory graph.
pub(crate) fn inspect_hnsw_accelerator(
    ann_path: &Path,
    index: &VectorIndex,
) -> HnswAcceleratorState {
    load_hnsw_accelerator(ann_path, index).0
}

fn load_hnsw_accelerator(
    ann_path: &Path,
    index: &VectorIndex,
) -> (HnswAcceleratorState, Option<HnswIndex>) {
    match std::fs::symlink_metadata(ann_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (HnswAcceleratorState::Missing, None);
        }
        Err(_) => return (HnswAcceleratorState::Unreadable, None),
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return (HnswAcceleratorState::InvalidEntry, None);
        }
        Ok(_) => {}
    }
    // A standalone accelerator is current only for a finalized source. Native
    // HNSW binds the main slab, not its WAL; query-time overlay support is a
    // separate serving path and cannot certify whole-source publication here.
    if index.wal_record_count() > 0 {
        return (HnswAcceleratorState::StaleOrLegacy, None);
    }
    match HnswIndex::try_load_native(ann_path, index) {
        Ok(Some(graph)) => (HnswAcceleratorState::NativeValid, Some(graph)),
        Ok(None) => (HnswAcceleratorState::StaleOrLegacy, None),
        Err(_) => (HnswAcceleratorState::Unreadable, None),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HnswMaintenance {
    pub(crate) before: HnswAcceleratorState,
    pub(crate) rebuilt: bool,
    pub(crate) reason: &'static str,
}

impl HnswMaintenance {
    pub(crate) fn action(self) -> &'static str {
        if self.rebuilt { "rebuilt" } else { "unchanged" }
    }
}

/// Keep a matching native graph or build and read back its replacement.
///
/// Callers serialize this mutation with their existing index/backfill lock and
/// publish HnswRecord only after success. Both operations still validate the
/// complete source and load the graph; unchanged is not an O(1) readiness probe.
/// Changed vectors currently require a full graph rebuild, not incremental ANN
/// insertion. Source FSVI bytes and the canonical archive remain untouched.
pub(crate) fn maintain_hnsw_accelerator(
    ann_path: &Path,
    index: &VectorIndex,
    config: HnswConfig,
    force: bool,
) -> Result<HnswMaintenance> {
    if index.wal_record_count() > 0 {
        bail!(
            "cannot publish a current HNSW accelerator while semantic vectors contain a pending WAL; complete 'cass index --semantic' before building HNSW"
        );
    }
    let (before, graph) = load_hnsw_accelerator(ann_path, index);
    if before == HnswAcceleratorState::InvalidEntry {
        bail!(
            "HNSW accelerator path {} is not a regular non-symlink file",
            ann_path.display()
        );
    }
    let reason = if force {
        "forced"
    } else if let Some(graph) = &graph {
        if graph.config() == config {
            tracing::info!(
                path = %ann_path.display(),
                vector_count = index.record_count(),
                action = "unchanged",
                reason = "native_current",
                "HNSW accelerator maintenance complete"
            );
            return Ok(HnswMaintenance {
                before,
                rebuilt: false,
                reason: "native_current",
            });
        }
        "config_changed"
    } else {
        before.as_str()
    };
    // Do not hold the prior full graph while constructing its replacement.
    drop(graph);

    if let Some(parent) = ann_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating HNSW directory {}", parent.display()))?;
    }
    let graph = HnswIndex::build_from_vector_index(index, config)
        .context("building HNSW accelerator from current vectors")?;
    graph
        .save(ann_path)
        .with_context(|| format!("saving HNSW accelerator {}", ann_path.display()))?;
    drop(graph);
    let after = inspect_hnsw_accelerator(ann_path, index);
    if !after.is_current() {
        bail!(
            "HNSW accelerator was written but does not load back as the native graph for its source (state: {}); the semantic manifest must remain unchanged",
            after.as_str()
        );
    }
    tracing::info!(
        path = %ann_path.display(),
        vector_count = index.record_count(),
        action = "rebuilt",
        reason,
        "HNSW accelerator maintenance complete"
    );
    Ok(HnswMaintenance {
        before,
        rebuilt: true,
        reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;
    use std::time::SystemTime;

    fn write_index(path: &Path, rows: &[(&str, [f32; 3])]) -> Result<VectorIndex> {
        let mut writer = VectorIndex::create_with_revision(
            path,
            "maintenance-test",
            "source-v1",
            3,
            frankensearch::index::Quantization::F16,
        )?;
        for (id, vector) in rows {
            writer.write_record(id, vector)?;
        }
        writer.finish()?;
        Ok(VectorIndex::open_read_only(path)?)
    }

    fn file_snapshot(root: &Path) -> Result<BTreeMap<PathBuf, (Vec<u8>, SystemTime)>> {
        let mut snapshot = BTreeMap::new();
        for entry in walkdir::WalkDir::new(root) {
            let entry = entry?;
            if entry.file_type().is_file() {
                snapshot.insert(
                    entry.path().strip_prefix(root)?.to_path_buf(),
                    (fs::read(entry.path())?, entry.metadata()?.modified()?),
                );
            }
        }
        Ok(snapshot)
    }

    #[test]
    fn hnsw_index_path_uses_expected_layout() {
        let p = hnsw_index_path(Path::new("/tmp/cass"), "minilm-384");
        assert!(p.ends_with("vector_index/hnsw-minilm-384.chsw"));
    }

    #[test]
    #[cfg(unix)]
    fn protected_path_identity_follows_missing_targets_and_relative_link_chains() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::create_dir(root.join("data"))?;
        let target = root.join("data/uncreated/archive.sqlite3");
        let directory_alias = root.join("directory-alias");
        std::os::unix::fs::symlink("data/uncreated", &directory_alias)?;
        let leaf_alias = root.join("leaf-alias");
        std::os::unix::fs::symlink("directory-alias/archive.sqlite3", &leaf_alias)?;
        let chain_alias = root.join("chain-alias");
        std::os::unix::fs::symlink(&leaf_alias, &chain_alias)?;
        let expected = portable_path_key(&target, root)?;
        for alias in [
            directory_alias.join("archive.sqlite3"),
            leaf_alias,
            chain_alias,
            root.join("not-created/../leaf-alias"),
        ] {
            assert_eq!(portable_path_key(&alias, root)?, expected);
        }
        assert_ne!(
            portable_path_key(&root.join("other.sqlite3"), root)?,
            expected
        );
        fs::create_dir_all(root.join("different/nested"))?;
        std::os::unix::fs::symlink("different/nested", root.join("existing-link"))?;
        assert_eq!(
            portable_path_key(&root.join("existing-link/../missing.sqlite3"), root)?,
            portable_path_key(&root.join("different/missing.sqlite3"), root)?
        );
        assert!(!target.exists());
        fs::create_dir(root.join("data/uncreated"))?;
        fs::write(&target, b"canonical archive control")?;
        assert_eq!(portable_path_key(&target, root)?, expected);
        assert_eq!(
            portable_path_key(&root.join("chain-alias"), root)?,
            expected
        );
        assert_eq!(fs::read(target)?, b"canonical archive control");
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn protected_path_identity_refuses_symbolic_link_cycles() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        std::os::unix::fs::symlink(&second, &first)?;
        std::os::unix::fs::symlink(&first, &second)?;
        let error = portable_path_key(&first, temp.path()).expect_err("cycle must be refused");
        assert!(error.to_string().contains("resolution limit"));
        assert!(portable_path_key(&first.join("missing.sqlite3"), temp.path()).is_err());
        assert!(fs::symlink_metadata(first)?.file_type().is_symlink());
        assert!(fs::symlink_metadata(second)?.file_type().is_symlink());
        Ok(())
    }

    #[test]
    fn maintenance_preserves_current_native_files_and_honors_configuration() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = write_index(
            &temp.path().join("source.fsvi"),
            &[("first", [1.0, 0.0, 0.0]), ("second", [0.0, 1.0, 0.0])],
        )?;
        let ann = temp.path().join("accelerator.chsw");
        let config = HnswConfig::default();
        let built = maintain_hnsw_accelerator(&ann, &source, config, false)?;
        assert_eq!(built.before, HnswAcceleratorState::Missing);
        assert!(built.rebuilt);
        assert_eq!(built.reason, "missing");
        let before = file_snapshot(temp.path())?;
        let unchanged = maintain_hnsw_accelerator(&ann, &source, config, false)?;
        assert_eq!(unchanged.before, HnswAcceleratorState::NativeValid);
        assert!(!unchanged.rebuilt);
        assert_eq!(unchanged.reason, "native_current");
        assert_eq!(file_snapshot(temp.path())?, before);

        let changed_config = HnswConfig { m: 8, ..config };
        let changed = maintain_hnsw_accelerator(&ann, &source, changed_config, false)?;
        assert!(changed.rebuilt);
        assert_eq!(changed.reason, "config_changed");
        let native = HnswIndex::try_load_native(&ann, &source)?.context("native graph")?;
        assert_eq!(native.config(), changed_config);
        drop(native);
        assert!(!maintain_hnsw_accelerator(&ann, &source, changed_config, false)?.rebuilt);
        let forced = maintain_hnsw_accelerator(&ann, &source, changed_config, true)?;
        assert!(forced.rebuilt);
        assert_eq!(forced.reason, "forced");
        Ok(())
    }

    #[test]
    fn maintenance_repairs_native_corruption_without_changing_vectors() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source_path = temp.path().join("source.fsvi");
        let source = write_index(
            &source_path,
            &[("first", [1.0, 0.0, 0.0]), ("second", [0.0, 1.0, 0.0])],
        )?;
        let source_bytes = fs::read(&source_path)?;
        let ann = temp.path().join("accelerator.chsw");
        let config = HnswConfig::default();
        maintain_hnsw_accelerator(&ann, &source, config, false)?;
        let metadata: serde_json::Value = serde_json::from_slice(&fs::read(&ann)?)?;
        let generation = metadata["sidecar_generation"]
            .as_str()
            .context("generation")?;
        let basename = metadata["sidecar_basename"].as_str().context("basename")?;
        let graph_path = temp
            .path()
            .join(generation)
            .join(format!("{basename}.hnsw.graph"));
        fs::write(&graph_path, b"truncated native graph")?;
        assert_eq!(
            inspect_hnsw_accelerator(&ann, &source),
            HnswAcceleratorState::StaleOrLegacy
        );
        let repaired = maintain_hnsw_accelerator(&ann, &source, config, false)?;
        assert!(repaired.rebuilt);
        assert_eq!(repaired.reason, "stale_or_legacy");
        assert_eq!(
            inspect_hnsw_accelerator(&ann, &source),
            HnswAcceleratorState::NativeValid
        );
        assert_eq!(fs::read(&source_path)?, source_bytes);
        Ok(())
    }

    #[test]
    fn maintenance_replaces_stale_graph_after_vector_edits_and_appends() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let prior = write_index(
            &temp.path().join("prior.fsvi"),
            &[("first", [1.0, 0.0, 0.0]), ("second", [0.0, 0.0, 1.0])],
        )?;
        let ann = temp.path().join("accelerator.chsw");
        let config = HnswConfig::default();
        maintain_hnsw_accelerator(&ann, &prior, config, false)?;
        // Same identifiers/count/dimension, different coordinates. Filename or
        // row-count matching alone would incorrectly keep the old graph.
        let edited = write_index(
            &temp.path().join("edited.fsvi"),
            &[("first", [0.0, 1.0, 0.0]), ("second", [0.0, 0.0, 1.0])],
        )?;
        assert!(HnswIndex::try_load_native(&ann, &edited)?.is_none());
        assert!(maintain_hnsw_accelerator(&ann, &edited, config, false)?.rebuilt);
        let native = HnswIndex::try_load_native(&ann, &edited)?.context("edited native graph")?;
        let hits = native.knn_search_against(&edited, &[0.0, 1.0, 0.0], 1, 20)?;
        assert_eq!(hits[0].doc_id.as_str(), "first");
        drop(native);

        let appended = write_index(
            &temp.path().join("appended.fsvi"),
            &[
                ("first", [0.0, 1.0, 0.0]),
                ("second", [0.0, 0.0, 1.0]),
                ("new", [1.0, 0.0, 0.0]),
            ],
        )?;
        assert!(maintain_hnsw_accelerator(&ann, &appended, config, false)?.rebuilt);
        let native =
            HnswIndex::try_load_native(&ann, &appended)?.context("appended native graph")?;
        let hits = native.knn_search_against(&appended, &[1.0, 0.0, 0.0], 1, 20)?;
        assert_eq!(hits[0].doc_id.as_str(), "new");
        assert!(native.matches_vector_index(&appended)?);
        assert!(!native.matches_vector_index(&prior)?);
        Ok(())
    }

    #[test]
    fn maintenance_refuses_pending_wal_without_mutating_source_or_graph() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source_path = temp.path().join("source.fsvi");
        let source = write_index(&source_path, &[("first", [1.0, 0.0, 0.0])])?;
        let ann = temp.path().join("accelerator.chsw");
        let config = HnswConfig::default();
        maintain_hnsw_accelerator(&ann, &source, config, false)?;
        drop(source);
        let mut writer = VectorIndex::open_writer(&source_path)?;
        writer.append_batch(&[("new".to_owned(), vec![0.0, 1.0, 0.0])])?;
        drop(writer);
        let source = VectorIndex::open_read_only(&source_path)?;
        assert_eq!(source.wal_record_count(), 1);
        // Upstream graph admission concerns only the main slab. The CASS
        // publication check must also notice the unfinished durable delta.
        assert!(HnswIndex::try_load_native(&ann, &source)?.is_some());
        assert_eq!(
            inspect_hnsw_accelerator(&ann, &source),
            HnswAcceleratorState::StaleOrLegacy
        );
        let before = file_snapshot(temp.path())?;
        let error = maintain_hnsw_accelerator(&ann, &source, config, false)
            .expect_err("unfinalized WAL cannot be advertised as a current whole-source graph");
        assert!(error.to_string().contains("pending WAL"));
        assert_eq!(file_snapshot(temp.path())?, before);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn maintenance_refuses_a_symlink_without_mutating_its_target() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = write_index(
            &temp.path().join("source.fsvi"),
            &[("first", [1.0, 0.0, 0.0])],
        )?;
        let target = temp.path().join("external-metadata");
        fs::write(&target, b"unrelated retained data")?;
        let ann = temp.path().join("accelerator.chsw");
        std::os::unix::fs::symlink(&target, &ann)?;
        assert_eq!(
            inspect_hnsw_accelerator(&ann, &source),
            HnswAcceleratorState::InvalidEntry
        );
        assert!(maintain_hnsw_accelerator(&ann, &source, HnswConfig::default(), false).is_err());
        assert_eq!(fs::read(&target)?, b"unrelated retained data");
        assert!(fs::symlink_metadata(&ann)?.file_type().is_symlink());
        Ok(())
    }
}

//! Canonical archive stability proofs for long-running semantic operations.
//!
//! Physical file-pair equality (`main` + `-wal` stamps) stays the constant-time
//! fast path. When a frozen archive experiences benign physical churn — such as
//! an empty/header-only WAL appearing or disappearing, a WAL checkpoint flushing
//! already-committed frames into the main file, or a non-canonical bookkeeping
//! write (`meta` watermarks, analytics/stats tables, unrelated tables) — we fall
//! back to bounded canonical authority and content-digest verification instead
//! of discarding hours of embedding work.
//!
//! Every genuine canonical mutation (supported `FrankenStorage` writes, raw SQL
//! edits/deletions/insertions against canonical tables, canonical authority
//! fence changes, replaced database files, or uncommitted caller transactions)
//! still fails closed.

use super::*;
use crate::search::semantic_coverage::{SEMANTIC_PARENT_MAGIC, SemanticParentArtifact};
use crate::storage::sqlite::{
    SemanticArchiveState, SemanticIdentityTier, database_sidecar_path,
    visit_semantic_parent_identities,
};
use sha2::{Digest, Sha256};
use std::io::Read;

const WAL_HEADER_BYTES: usize = 32;
const WAL_FRAME_HEADER_BYTES: usize = 24;
const WAL_MAGIC_LE: u32 = 0x377f_0682;
const WAL_MAGIC_BE: u32 = 0x377f_0683;
const WAL_FORMAT_VERSION: u32 = 3_007_000;

/// Inspect at most 56 bytes of a SQLite WAL sidecar to determine whether it
/// holds any active frame matching its header salts.
///
/// Returns:
/// - `Some(false)` when the WAL is absent, shorter than a complete frame, or
///   contains a valid header whose first frame carries stale salts (reset WAL).
/// - `Some(true)` when the WAL has a valid header and at least one frame
///   matching the header salts.
/// - `None` when the WAL cannot be classified safely (non-regular file, I/O
///   error, or invalid/corrupt header checksum). Callers treat `None`
///   conservatively and never skip authoritative verification.
pub(in crate::indexer::semantic) fn wal_has_valid_frames(wal_path: &Path) -> Option<bool> {
    let metadata = match fs::symlink_metadata(wal_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(false),
        Err(_) => return None,
    };
    if !metadata.file_type().is_file() {
        return None;
    }
    let file_len = metadata.len();
    if file_len < WAL_HEADER_BYTES as u64 {
        return Some(false);
    }
    let mut file = fs::File::open(wal_path).ok()?;
    let opened_len = file.metadata().ok()?.len();
    if opened_len != file_len {
        return None;
    }
    let mut header = [0_u8; WAL_HEADER_BYTES];
    file.read_exact(&mut header).ok()?;
    let magic = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let big_endian = match magic {
        WAL_MAGIC_LE => false,
        WAL_MAGIC_BE => true,
        _ => return None,
    };
    let format = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    if format != WAL_FORMAT_VERSION {
        return None;
    }
    let page_size = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
    if !(512..=65_536).contains(&page_size) || !page_size.is_power_of_two() {
        return None;
    }
    let expected_s1 = u32::from_be_bytes([header[24], header[25], header[26], header[27]]);
    let expected_s2 = u32::from_be_bytes([header[28], header[29], header[30], header[31]]);
    let (actual_s1, actual_s2) = sqlite_wal_checksum(&header[..24], big_endian);
    if (actual_s1, actual_s2) != (expected_s1, expected_s2) {
        return None;
    }
    let min_one_frame_len =
        (WAL_HEADER_BYTES + WAL_FRAME_HEADER_BYTES) as u64 + u64::from(page_size);
    if opened_len < min_one_frame_len {
        return Some(false);
    }
    let mut frame_header = [0_u8; WAL_FRAME_HEADER_BYTES];
    file.read_exact(&mut frame_header).ok()?;
    let header_salts = &header[16..24];
    let frame_salts = &frame_header[8..16];
    Some(frame_salts == header_salts)
}

fn sqlite_wal_checksum(bytes: &[u8], big_endian: bool) -> (u32, u32) {
    let mut s1 = 0_u32;
    let mut s2 = 0_u32;
    for chunk in bytes.as_chunks::<8>().0 {
        let w0 = if big_endian {
            u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
        } else {
            u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
        };
        let w1 = if big_endian {
            u32::from_be_bytes([chunk[4], chunk[5], chunk[6], chunk[7]])
        } else {
            u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]])
        };
        s1 = s1.wrapping_add(w0).wrapping_add(s2);
        s2 = s2.wrapping_add(w1).wrapping_add(s1);
    }
    (s1, s2)
}

/// On Unix, `main` includes `(len, mtime, ctime, dev, ino)`. If `main` is
/// bit-for-bit identical in all four metadata fields AND both the captured and
/// current WAL sidecars have zero active frames, no database commit could have
/// occurred between the two observations.
pub(super) fn main_unchanged_and_wal_empty(
    expected: &BackfillFilePair,
    expected_wal_frames: Option<bool>,
    current: &BackfillFilePair,
) -> bool {
    current.path == expected.path
        && current.main == expected.main
        && expected_wal_frames == Some(false)
        && wal_has_valid_frames(&database_sidecar_path(&current.path, "-wal")) == Some(false)
}

/// Streaming 256-bit digest over the ordered sequence of canonical embeddable
/// semantic document identities (`message_id`, `chunk_idx`, `agent_id`,
/// `workspace_id`, `source_id`, `role`, `created_at_ms`, `content_hash`, and
/// projected content byte length).
pub(crate) struct CanonicalDocumentDigestHasher {
    hasher: blake3::Hasher,
    doc_count: u64,
}

impl CanonicalDocumentDigestHasher {
    pub(crate) fn new() -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"cass-canonical-semantic-documents-v1\0");
        Self {
            hasher,
            doc_count: 0,
        }
    }

    pub(crate) fn update_document(&mut self, doc_id: &str, message_id: u64, content_bytes: usize) {
        self.hasher.update(&(doc_id.len() as u64).to_le_bytes());
        self.hasher.update(doc_id.as_bytes());
        self.hasher.update(&message_id.to_le_bytes());
        self.hasher.update(&(content_bytes as u64).to_le_bytes());
        self.doc_count = self.doc_count.saturating_add(1);
    }

    pub(crate) fn update_input(&mut self, input: &EmbeddingInput) {
        if let Some(doc_id) = semantic_doc_id_for_input(input) {
            self.update_document(&doc_id, input.message_id, input.content.len());
        }
    }

    pub(crate) fn finish(mut self) -> [u8; 32] {
        self.hasher.update(&self.doc_count.to_le_bytes());
        *self.hasher.finalize().as_bytes()
    }
}

/// Stream the authoritative canonical semantic document digest directly from
/// `storage` in bounded memory (one conversation page at a time).
pub(super) fn compute_canonical_document_digest(
    storage: &FrankenStorage,
    mut check_cancelled: impl FnMut() -> Result<()>,
) -> Result<[u8; 32]> {
    let mut hasher = CanonicalDocumentDigestHasher::new();
    let mut indexed = super::super::replay::unique_conversation_index(storage);
    let mut after_id = None;
    loop {
        check_cancelled()?;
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
        ensure!(
            ids.windows(2).all(|pair| pair[0] < pair[1])
                && after_id.is_none_or(|previous| ids[0] > previous),
            "canonical semantic stability scan cursor did not advance"
        );
        let envelopes = super::super::replay::envelopes(storage, &ids)?;
        for envelope in &envelopes {
            check_cancelled()?;
            super::super::replay::visit_packet_embedding_inputs_for_envelope(
                storage,
                envelope,
                &mut indexed,
                |input| {
                    hasher.update_input(&input);
                    Ok(())
                },
                &mut check_cancelled,
            )?;
            after_id = Some(envelope.context.conversation_id);
        }
    }
    check_cancelled()?;
    Ok(hasher.finish())
}

/// Digest of all canonical conversation IDs in ascending order. Catches raw SQL
/// edits/deletions/insertions of even empty conversations (which emit no
/// embedding documents).
pub(super) fn compute_conversation_ids_digest(storage: &FrankenStorage) -> Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"cass-canonical-conversation-ids-v1\0");
    let mut count = 0_u64;
    let mut after_id = None;
    loop {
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
            ensure!(
                after_id.is_none_or(|previous| id > previous),
                "canonical conversation id scan cursor did not advance"
            );
            hasher.update(&id.to_le_bytes());
            count = count.saturating_add(1);
            after_id = Some(id);
        }
    }
    hasher.update(&count.to_le_bytes());
    Ok(*hasher.finalize().as_bytes())
}

fn hash_opt_str(hasher: &mut blake3::Hasher, value: Option<&str>) {
    match value {
        Some(text) => {
            hasher.update(&[1]);
            hasher.update(&(text.len() as u64).to_le_bytes());
            hasher.update(text.as_bytes());
        }
        None => {
            hasher.update(&[0]);
        }
    }
}

/// Digest of the small canonical dimension tables (`agents`, `workspaces`,
/// `sources`). Runs in sub-millisecond time and catches raw SQL mutations to
/// any dimension table immediately.
pub(super) fn compute_dimensions_digest(storage: &FrankenStorage) -> Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"cass-canonical-dimensions-v1\0");

    let agents: Vec<(i64, String)> = storage.raw().query_map_collect(
        "SELECT id, slug FROM agents ORDER BY id",
        &[] as &[ParamValue],
        |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
    )?;
    hasher.update(&(agents.len() as u64).to_le_bytes());
    for (id, slug) in agents {
        hasher.update(&id.to_le_bytes());
        hash_opt_str(&mut hasher, Some(&slug));
    }

    let workspaces: Vec<(i64, String)> = storage.raw().query_map_collect(
        "SELECT id, path FROM workspaces ORDER BY id",
        &[] as &[ParamValue],
        |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
    )?;
    hasher.update(&(workspaces.len() as u64).to_le_bytes());
    for (id, path) in workspaces {
        hasher.update(&id.to_le_bytes());
        hash_opt_str(&mut hasher, Some(&path));
    }

    match storage.raw().query_map_collect(
        "SELECT id, kind, host_label, machine_id FROM sources ORDER BY id",
        &[] as &[ParamValue],
        |row| {
            Ok((
                row.get_typed::<String>(0)?,
                row.get_typed::<Option<String>>(1)?,
                row.get_typed::<Option<String>>(2)?,
                row.get_typed::<Option<String>>(3)?,
            ))
        },
    ) {
        Ok(sources) => {
            hasher.update(&[1]);
            hasher.update(&(sources.len() as u64).to_le_bytes());
            for (id, kind, host_label, machine_id) in sources {
                hash_opt_str(&mut hasher, Some(&id));
                hash_opt_str(&mut hasher, kind.as_deref());
                hash_opt_str(&mut hasher, host_label.as_deref());
                hash_opt_str(&mut hasher, machine_id.as_deref());
            }
        }
        Err(error) if error.to_string().contains("no such table: sources") => {
            hasher.update(&[0]);
        }
        Err(error) => return Err(error).context("hashing canonical sources dimension"),
    }

    Ok(*hasher.finalize().as_bytes())
}

fn read_meta_value(storage: &FrankenStorage, key: &str) -> Result<Option<String>> {
    use crate::franken_sync::compat::OptionalExtension;
    storage
        .raw()
        .query_row_map(
            "SELECT value FROM meta WHERE key = ?1",
            &[ParamValue::from(key)],
            |row| row.get_typed(0),
        )
        .optional()
        .with_context(|| format!("reading canonical meta key {key}"))
}

fn read_max_conversation_id(storage: &FrankenStorage) -> Result<i64> {
    storage
        .raw()
        .query_row_map(
            "SELECT COALESCE(MAX(id), 0) FROM conversations",
            &[] as &[ParamValue],
            |row| row.get_typed(0),
        )
        .context("reading max canonical conversation id")
}

/// O(1) canonical boundary snapshot anchored to the open database descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CanonicalArchiveBoundary {
    pub(super) archive: BackfillFilePair,
    pub(super) wal_has_valid_frames: Option<bool>,
    pub(super) state: Option<SemanticArchiveState>,
    pub(super) semantic_high_water: Option<String>,
    pub(super) max_message_id: i64,
    pub(super) max_conversation_id: i64,
    pub(super) forget_pending: bool,
    pub(super) identity_gens: (Option<String>, Option<String>),
    pub(super) dimensions_digest: [u8; 32],
}

impl CanonicalArchiveBoundary {
    pub(super) fn capture(storage: &FrankenStorage, strict_state: bool) -> Result<Option<Self>> {
        let Some(archive) = BackfillFilePair::archive(storage) else {
            return Ok(None);
        };
        let wal_path = database_sidecar_path(&archive.path, "-wal");
        let wal_has_valid_frames = wal_has_valid_frames(&wal_path);
        let state = if strict_state {
            storage.semantic_archive_state()?
        } else {
            match storage.semantic_archive_state() {
                Ok(state) => state,
                Err(error) => {
                    tracing::debug!(%error, "semantic replay journal unavailable");
                    None
                }
            }
        };
        let semantic_high_water = read_meta_value(storage, "semantic_message_id_high_water_v1")?;
        let max_message_id = storage.max_message_id()?.unwrap_or(0);
        let max_conversation_id = read_max_conversation_id(storage)?;
        let forget_pending = storage.forget_derived_rebuild_pending()?;
        let identity_gens = (
            storage.semantic_identity_rebuild_generation(SemanticIdentityTier::Fast)?,
            storage.semantic_identity_rebuild_generation(SemanticIdentityTier::Quality)?,
        );
        let dimensions_digest = compute_dimensions_digest(storage)?;
        Ok(Some(Self {
            archive,
            wal_has_valid_frames,
            state,
            semantic_high_water,
            max_message_id,
            max_conversation_id,
            forget_pending,
            identity_gens,
            dimensions_digest,
        }))
    }

    /// True if `current` is physically identical OR differs solely in an
    /// empty/header-only/reset WAL while `main` is completely untouched.
    pub(super) fn physical_or_empty_wal_matches(&self, current: &BackfillFilePair) -> bool {
        *current == self.archive
            || main_unchanged_and_wal_empty(&self.archive, self.wal_has_valid_frames, current)
    }

    /// True when the open descriptor still refers to the same canonical path
    /// and inode (`dev`, `ino`) and is outside any caller transaction.
    pub(super) fn same_descriptor(&self, storage: &FrankenStorage) -> Option<BackfillFilePair> {
        let current = BackfillFilePair::archive(storage)?;
        (current.path == self.archive.path && current.main.identity == self.archive.main.identity)
            .then_some(current)
    }

    /// Verify all O(1) canonical metadata gates against `storage`. Returns
    /// `Ok(true)` only when every supported mutation sequence, high-water,
    /// forget fence, identity-rebuild generation, and dimension table matches.
    pub(super) fn canonical_metadata_matches(
        &self,
        storage: &FrankenStorage,
        strict_state: bool,
    ) -> Result<bool> {
        let state = if strict_state {
            storage.semantic_archive_state()?
        } else {
            match storage.semantic_archive_state() {
                Ok(state) => state,
                Err(_) => return Ok(false),
            }
        };
        if state != self.state {
            return Ok(false);
        }
        if read_meta_value(storage, "semantic_message_id_high_water_v1")?
            != self.semantic_high_water
        {
            return Ok(false);
        }
        if storage.max_message_id()?.unwrap_or(0) != self.max_message_id {
            return Ok(false);
        }
        if read_max_conversation_id(storage)? != self.max_conversation_id {
            return Ok(false);
        }
        if storage.forget_derived_rebuild_pending()? != self.forget_pending {
            return Ok(false);
        }
        let identity_gens = (
            storage.semantic_identity_rebuild_generation(SemanticIdentityTier::Fast)?,
            storage.semantic_identity_rebuild_generation(SemanticIdentityTier::Quality)?,
        );
        if identity_gens != self.identity_gens {
            return Ok(false);
        }
        if compute_dimensions_digest(storage)? != self.dimensions_digest {
            return Ok(false);
        }
        Ok(true)
    }
}

/// Recompute the canonical parent-provenance SHA-256 directly from `storage` in
/// constant memory and confirm it matches the prepared `SemanticParentArtifact`.
pub(super) fn verify_parent_artifact_matches_canonical(
    storage: &FrankenStorage,
    parents: &SemanticParentArtifact,
) -> Result<bool> {
    use crate::franken_sync::compat::TransactionExt;

    ensure!(
        !storage.raw().as_async().in_transaction(),
        "semantic parent verification requires a committed archive snapshot"
    );
    let mut transaction = storage.raw().transaction()?;
    let mut digest = Sha256::new();
    digest.update(SEMANTIC_PARENT_MAGIC);
    digest.update(parents.count.to_le_bytes());
    let mut count = 0_u64;
    let visit_result = visit_semantic_parent_identities(storage.raw(), |id, identity| {
        count = count
            .checked_add(1)
            .context("semantic parent verification count overflow")?;
        digest.update(id.to_le_bytes());
        digest.update(identity);
        Ok(())
    });
    let rollback_result = transaction.rollback();
    visit_result?;
    rollback_result?;
    Ok(count == parents.count && hex::encode(digest.finalize()) == parents.sha256)
}

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::connectors::NormalizedConversation;
use crate::connectors::NormalizedMessage;
use crate::evidence_bundle::{
    EVIDENCE_BUNDLE_MANIFEST_FILE, EvidenceBundleChunk, EvidenceBundleChunkRole,
    EvidenceBundleKind, EvidenceBundleManifest,
};
use crate::model::conversation_packet::{
    ConversationPacket, ConversationPacketBuilder, ConversationPacketMessage,
    ConversationPacketProvenance,
};
use crate::search::canonicalize::is_hard_message_noise;
use crate::sources::provenance::LOCAL_SOURCE_ID;
use anyhow::{Context, Result};
// CASS->Quill flip: the ingest document type now comes from Quill. The two
// structs are field-for-field identical in name, type, and order (Quill's was
// written to mirror the incumbent exactly), so redefining this one alias
// converts every construction and every batch call site at once.
use frankensearch::quill::cass::CassDocument as FsCassDocument;
use frankensearch::quill::cass::CassDocumentRef as FsCassDocumentRef;
// CASS->Quill flip: index open/create, ingest, read, and compaction are all on
// Quill now. What remains from the incumbent is the schema-generation sentinel
// vocabulary plus the Tantivy-format helpers the federated *assembly* path
// still uses to read legacy shard metadata.
// The schema-generation sentinel now comes from Quill: it names `v9-quill`,
// which puts the new index in a SIBLING directory of the Tantivy-era `v8` and
// makes the rebuild automatic rather than a corrupt read of foreign segments.
use frankensearch::lexical_tantivy::{
    Index, Schema, cass_build_schema as fs_build_schema,
    cass_ensure_tokenizer as fs_ensure_tokenizer, tantivy_crate,
};
// Unicode indexing retains the released v9 directory and identity contract,
// but changes the schema sentinel so ASCII-only postings must be rebuilt.
// Upstream's default v11 namespace has a separate document identity policy.
use frankensearch::quill::cass::legacy_v9::{
    CASS_SCHEMA_HASH, CASS_SCHEMA_VERSION, cass_document_identity, cass_index_dir as fs_index_dir,
    cass_schema_hash_matches,
};
use serde::{Deserialize, Serialize};
use std::time::SystemTime;

pub(crate) fn normalized_index_source_id(
    source_id: Option<&str>,
    origin_kind: Option<&str>,
    origin_host: Option<&str>,
) -> String {
    let trimmed_source_id = source_id.unwrap_or_default().trim();
    if !trimmed_source_id.is_empty() {
        if trimmed_source_id.eq_ignore_ascii_case(LOCAL_SOURCE_ID) {
            return LOCAL_SOURCE_ID.to_string();
        }
        return trimmed_source_id.to_string();
    }

    let trimmed_origin_host = origin_host.map(str::trim).filter(|value| !value.is_empty());
    let trimmed_origin_kind = origin_kind.unwrap_or_default().trim();
    if trimmed_origin_kind.eq_ignore_ascii_case("ssh")
        || trimmed_origin_kind.eq_ignore_ascii_case("remote")
    {
        return trimmed_origin_host.unwrap_or("remote").to_string();
    }
    if let Some(origin_host) = trimmed_origin_host {
        return origin_host.to_string();
    }

    LOCAL_SOURCE_ID.to_string()
}

pub(crate) fn normalized_index_origin_kind(source_id: &str, origin_kind: Option<&str>) -> String {
    if let Some(kind) = origin_kind.map(str::trim).filter(|value| !value.is_empty()) {
        if kind.eq_ignore_ascii_case("local") {
            return LOCAL_SOURCE_ID.to_string();
        }
        if kind.eq_ignore_ascii_case("ssh") || kind.eq_ignore_ascii_case("remote") {
            return "remote".to_string();
        }
        return kind.to_ascii_lowercase();
    }

    if source_id == LOCAL_SOURCE_ID {
        LOCAL_SOURCE_ID.to_string()
    } else {
        "remote".to_string()
    }
}

pub(crate) fn normalized_index_origin_host(origin_host: Option<&str>) -> Option<String> {
    origin_host
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub const SCHEMA_HASH: &str = CASS_SCHEMA_HASH;
const ENV_TANTIVY_ADD_BATCH_MAX_CHARS: &str = "CASS_TANTIVY_ADD_BATCH_MAX_CHARS";
const ENV_TANTIVY_ADD_BATCH_MAX_MESSAGES: &str = "CASS_TANTIVY_ADD_BATCH_MAX_MESSAGES";
const ENV_TANTIVY_MAX_WRITER_THREADS: &str = "CASS_TANTIVY_MAX_WRITER_THREADS";
const ENV_TANTIVY_REBUILD_STAGED_SHARD_BUILDERS: &str =
    "CASS_TANTIVY_REBUILD_STAGED_SHARD_BUILDERS";
const DEFAULT_TANTIVY_MAX_WRITER_THREADS_CEILING: usize = 26;
const DEFAULT_TANTIVY_ASSUMED_CONCURRENT_WRITERS: u64 = 8;
const DEFAULT_TANTIVY_WRITER_HEAP_PER_THREAD_BYTES: u64 = 128 * 1024 * 1024;
const DEFAULT_TANTIVY_WRITER_HEAP_RAM_FRACTION: u64 = 10;

fn positive_usize_env(name: &str) -> Option<usize> {
    dotenvy::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
}

#[cfg(target_os = "linux")]
fn host_memory_bytes_for_tantivy_default() -> Option<u64> {
    // GH #496: MemAvailable clamped to this process's cgroup headroom, so a
    // memory-capped unit does not size its writer heap from the whole host.
    crate::indexer::responsiveness::available_memory_bytes()
}

#[cfg(target_os = "macos")]
fn host_memory_bytes_for_tantivy_default() -> Option<u64> {
    let output = std::process::Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    stdout.trim().parse::<u64>().ok()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn host_memory_bytes_for_tantivy_default() -> Option<u64> {
    None
}

#[cfg(test)]
pub(crate) fn default_tantivy_max_writer_threads_for_memory_bytes(
    memory_bytes: Option<u64>,
) -> usize {
    default_tantivy_max_writer_threads_for_memory_bytes_and_concurrent_writers(
        memory_bytes,
        DEFAULT_TANTIVY_ASSUMED_CONCURRENT_WRITERS,
    )
}

pub(crate) fn default_tantivy_max_writer_threads_for_memory_bytes_and_concurrent_writers(
    memory_bytes: Option<u64>,
    concurrent_writers: u64,
) -> usize {
    let Some(memory_bytes) = memory_bytes else {
        return DEFAULT_TANTIVY_MAX_WRITER_THREADS_CEILING;
    };
    let per_thread_peak =
        DEFAULT_TANTIVY_WRITER_HEAP_PER_THREAD_BYTES.saturating_mul(concurrent_writers.max(1));
    if per_thread_peak == 0 {
        return DEFAULT_TANTIVY_MAX_WRITER_THREADS_CEILING;
    }
    let budget = memory_bytes / DEFAULT_TANTIVY_WRITER_HEAP_RAM_FRACTION;
    let threads = budget / per_thread_peak;
    usize::try_from(threads)
        .unwrap_or(usize::MAX)
        .clamp(1, DEFAULT_TANTIVY_MAX_WRITER_THREADS_CEILING)
}

fn default_tantivy_assumed_concurrent_writers() -> u64 {
    positive_usize_env(ENV_TANTIVY_REBUILD_STAGED_SHARD_BUILDERS)
        .and_then(|value| u64::try_from(value).ok())
        .unwrap_or(DEFAULT_TANTIVY_ASSUMED_CONCURRENT_WRITERS)
        .max(1)
}

pub fn default_tantivy_max_writer_threads() -> usize {
    default_tantivy_max_writer_threads_for_memory_bytes_and_concurrent_writers(
        host_memory_bytes_for_tantivy_default(),
        default_tantivy_assumed_concurrent_writers(),
    )
}

pub(crate) fn tantivy_writer_parallelism_hint_for_available(available_parallelism: usize) -> usize {
    let max_threads = positive_usize_env(ENV_TANTIVY_MAX_WRITER_THREADS)
        .unwrap_or_else(default_tantivy_max_writer_threads);

    available_parallelism.max(1).clamp(1, max_threads)
}

/// Governor-aware variant of `tantivy_writer_parallelism_hint_for_available`.
/// Returns the same value on an idle host but scales down when the machine
/// responsiveness governor has shrunk the global capacity. Call this from
/// production code paths; the ungoverned `_for_available` variant is kept so
/// formula-only unit tests stay deterministic.
pub(crate) fn tantivy_writer_parallelism_hint_for_available_governed(
    available_parallelism: usize,
) -> usize {
    let raw = tantivy_writer_parallelism_hint_for_available(available_parallelism);
    crate::indexer::responsiveness::effective_worker_count(raw).max(1)
}

pub(crate) fn tantivy_writer_parallelism_hint() -> usize {
    tantivy_writer_parallelism_hint_for_available_governed(
        std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1),
    )
}

fn tantivy_add_batch_max_messages() -> usize {
    positive_usize_env(ENV_TANTIVY_ADD_BATCH_MAX_MESSAGES)
        .unwrap_or_else(|| 4_096.max(tantivy_writer_parallelism_hint().saturating_mul(512)))
}

fn tantivy_add_batch_max_chars() -> usize {
    positive_usize_env(ENV_TANTIVY_ADD_BATCH_MAX_CHARS).unwrap_or_else(|| {
        (16 * 1024 * 1024).max(tantivy_writer_parallelism_hint().saturating_mul(2 * 1024 * 1024))
    })
}

fn tantivy_prebuilt_add_batch_max_messages() -> usize {
    positive_usize_env(ENV_TANTIVY_ADD_BATCH_MAX_MESSAGES)
        .unwrap_or_else(|| 16_384.max(tantivy_writer_parallelism_hint().saturating_mul(512)))
}

#[derive(Clone)]
struct CassDocContext {
    agent: String,
    workspace: Option<String>,
    workspace_original: Option<String>,
    source_path: String,
    title: Option<String>,
    started_at_fallback: Option<i64>,
    source_id: String,
    origin_kind: String,
    origin_host: Option<String>,
    conversation_id: Option<i64>,
}

fn cass_doc_context(conv: &NormalizedConversation, conversation_id: Option<i64>) -> CassDocContext {
    let cass_origin = conv.metadata.get("cass").and_then(|c| c.get("origin"));
    let raw_source_id = cass_origin
        .and_then(|o| o.get("source_id"))
        .and_then(|v| v.as_str());
    let raw_origin_kind = cass_origin
        .and_then(|o| o.get("kind"))
        .and_then(|v| v.as_str());
    let origin_host = normalized_index_origin_host(
        cass_origin
            .and_then(|o| o.get("host"))
            .and_then(|v| v.as_str()),
    );
    let source_id =
        normalized_index_source_id(raw_source_id, raw_origin_kind, origin_host.as_deref());
    let origin_kind = normalized_index_origin_kind(&source_id, raw_origin_kind);

    CassDocContext {
        agent: conv.agent_slug.clone(),
        workspace: conv
            .workspace
            .as_ref()
            .map(|ws| ws.to_string_lossy().to_string()),
        workspace_original: conv
            .metadata
            .get("cass")
            .and_then(|c| c.get("workspace_original"))
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned),
        source_path: conv.source_path.to_string_lossy().to_string(),
        title: conv.title.clone(),
        started_at_fallback: conv.started_at,
        source_id,
        origin_kind,
        origin_host,
        conversation_id,
    }
}

fn cass_document_for_message(
    context: &CassDocContext,
    msg: &NormalizedMessage,
) -> Option<FsCassDocument> {
    if is_hard_message_noise(Some(msg.role.as_str()), &msg.content) {
        return None;
    }

    Some(FsCassDocument {
        agent: context.agent.clone(),
        workspace: context.workspace.clone(),
        workspace_original: context.workspace_original.clone(),
        source_path: context.source_path.clone(),
        msg_idx: msg.idx.max(0) as u64,
        created_at: msg.created_at.or(context.started_at_fallback),
        title: context.title.clone(),
        content: msg.content.clone(),
        conversation_id: context.conversation_id,
        source_id: context.source_id.clone(),
        origin_kind: context.origin_kind.clone(),
        origin_host: context.origin_host.clone(),
    })
}

fn push_cass_document_into_pending(
    docs: &mut Vec<FsCassDocument>,
    pending_chars: &mut usize,
    doc: FsCassDocument,
) {
    *pending_chars = pending_chars.saturating_add(doc.content.len());
    docs.push(doc);
}

/// Build the per-document context the lexical sink needs from a
/// [`ConversationPacket`]. Packet builders (raw scan + canonical replay)
/// already normalized identity and timestamps. Canonical replay also carries
/// authoritative provenance from the archive and source registry: its optional
/// metadata can be absent or stale, so it cannot override that identity. Raw
/// connector packets retain the legacy metadata-based normalization contract.
fn cass_doc_context_from_packet(packet: &ConversationPacket) -> CassDocContext {
    let payload = &packet.payload;
    let metadata = &payload.metadata_json;
    let cass_origin = metadata.get("cass").and_then(|c| c.get("origin"));
    let (raw_source_id, raw_origin_kind, raw_origin_host) = match packet.diagnostics.builder {
        ConversationPacketBuilder::CanonicalReplay => (
            Some(payload.provenance.source_id.as_str()),
            Some(payload.provenance.origin_kind.as_str()),
            payload.provenance.origin_host.as_deref(),
        ),
        ConversationPacketBuilder::RawConnectorScan => (
            cass_origin.and_then(|origin| origin.get("source_id")?.as_str()),
            cass_origin.and_then(|origin| origin.get("kind")?.as_str()),
            cass_origin.and_then(|origin| origin.get("host")?.as_str()),
        ),
    };
    let origin_host = normalized_index_origin_host(raw_origin_host);
    let source_id =
        normalized_index_source_id(raw_source_id, raw_origin_kind, origin_host.as_deref());
    let origin_kind = normalized_index_origin_kind(&source_id, raw_origin_kind);

    CassDocContext {
        agent: payload.identity.agent_slug.clone(),
        workspace: payload.identity.workspace.clone(),
        workspace_original: metadata
            .get("cass")
            .and_then(|c| c.get("workspace_original"))
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned),
        source_path: payload.identity.source_path.clone(),
        title: payload.identity.title.clone(),
        started_at_fallback: payload.timestamps.started_at,
        source_id,
        origin_kind,
        origin_host,
        conversation_id: payload.identity.conversation_id,
    }
}

/// Build a single CassDocument from a packet message, matching the
/// legacy `cass_document_for_message` filter and projection rules.
fn cass_document_for_packet_message(
    context: &CassDocContext,
    msg: &ConversationPacketMessage,
) -> Option<FsCassDocument> {
    if is_hard_message_noise(Some(msg.role.as_str()), &msg.content) {
        return None;
    }

    Some(FsCassDocument {
        agent: context.agent.clone(),
        workspace: context.workspace.clone(),
        workspace_original: context.workspace_original.clone(),
        source_path: context.source_path.clone(),
        msg_idx: msg.idx.max(0) as u64,
        created_at: msg.created_at.or(context.started_at_fallback),
        title: context.title.clone(),
        content: msg.content.clone(),
        conversation_id: context.conversation_id,
        source_id: context.source_id.clone(),
        origin_kind: context.origin_kind.clone(),
        origin_host: context.origin_host.clone(),
    })
}

/// What packet reconciliation writes for one message: the document it
/// upserts, or the identity it removes because the message is hard noise.
// A projection lives at most for one bounded packet chunk. Boxing the
// document would add a heap allocation per indexed message on ingest.
#[allow(clippy::large_enum_variant)]
pub(crate) enum PacketMessageProjection {
    Document(FsCassDocument),
    Removal(String),
}

fn project_packet_message(
    context: &CassDocContext,
    msg: &ConversationPacketMessage,
) -> PacketMessageProjection {
    match cass_document_for_packet_message(context, msg) {
        Some(doc) => PacketMessageProjection::Document(doc),
        None => PacketMessageProjection::Removal(cass_document_identity(
            &context.source_id,
            frankensearch::quill::cass::CassConversationKey {
                source_path: &context.source_path,
                id: context.conversation_id,
            },
            msg.idx.max(0) as u64,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn push_packet_message_into_pending<F>(
    inner: &mut crate::search::quill_bridge::QuillCassIndex,
    context: &CassDocContext,
    msg: &ConversationPacketMessage,
    docs: &mut Vec<FsCassDocument>,
    pending_chars: &mut usize,
    max_messages: usize,
    max_chars: usize,
    on_batch_flushed: &mut F,
) -> Result<()>
where
    F: FnMut(usize) -> Result<()>,
{
    let Some(doc) = cass_document_for_packet_message(context, msg) else {
        return Ok(());
    };
    push_cass_document_into_pending(docs, pending_chars, doc);
    if docs.len() >= max_messages || *pending_chars >= max_chars {
        let flushed_docs = docs.len();
        inner.add_cass_documents(docs.as_slice())?;
        on_batch_flushed(flushed_docs)?;
        docs.clear();
        *pending_chars = 0;
    }
    Ok(())
}

/// Returns true if the given stored hash matches the current schema hash.
pub fn schema_hash_matches(stored: &str) -> bool {
    cass_schema_hash_matches(stored)
}

pub type Fields = crate::search::quill_bridge::QuillCassFields;
pub type MergeStatus = frankensearch::quill::cass::CassMergeStatus;

/// Epoch milliseconds, saturating rather than panicking on a pre-epoch clock.
fn now_unix_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Field handles for the compiled CASS schema.
fn cass_field_handles() -> Fields {
    crate::search::quill_bridge::QuillCassFields::compiled()
}

const FEDERATED_SEARCH_MANIFEST_FILE: &str = "federated-search-manifest.json";
const FEDERATED_SEARCH_MANIFEST_VERSION: u32 = 1;
const FEDERATED_SEARCH_MANIFEST_KIND: &str = "cass-federated-lexical-index";
const EVIDENCE_BUNDLE_MANIFEST_TEMP_FILE: &str = "evidence-bundle-manifest.json.tmp";

/// Cass-owned sidecar metadata files that live alongside the Tantivy
/// artifacts in the published lexical index directory (path helpers:
/// `lexical_rebuild_state_path` / `lexical_refresh_ledger_path` /
/// `lexical_rebuild_equivalence_evidence_path` in `crate::indexer` and
/// `LEXICAL_GENERATION_MANIFEST_FILE` in `crate::indexer::lexical_generation`).
///
/// `materialize_federated_search_bundle_for_write` must carry these over when
/// it flattens a federated shard bundle back into a single mutable index:
/// the materialized directory atomically replaces the live one, and dropping
/// the just-persisted `.lexical-rebuild-state.json` checkpoint sent every
/// subsequent search into the "lexical rebuild checkpoint missing" WARN +
/// repeated-authoritative-rebuild loop (#289). The federated manifest itself
/// is intentionally absent here: after materialization the bundle is no
/// longer federated.
const LEXICAL_SIDECAR_FILES_CARRIED_ACROSS_MATERIALIZATION: &[&str] = &[
    ".lexical-rebuild-state.json",
    ".lexical-refresh-ledger.json",
    "lexical-generation-manifest.json",
    ".lexical-rebuild-equivalence.json",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchableIndexSummary {
    pub docs: usize,
    pub segments: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FederatedSearchManifest {
    version: u32,
    kind: String,
    schema_hash: String,
    shards: Vec<FederatedSearchShardManifest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FederatedSearchShardManifest {
    relative_path: String,
    docs: usize,
    segments: usize,
    meta_fingerprint: String,
}

pub(crate) fn federated_search_manifest_path(index_path: &Path) -> PathBuf {
    index_path.join(FEDERATED_SEARCH_MANIFEST_FILE)
}

/// Write the schema-generation sentinel.
///
/// Deliberately a plain `fs::write` rather than a temp-file-plus-rename. A crash
/// mid-write leaves a truncated file, which `current_schema_hash_file_matches`
/// fails to parse and `wipe_index_dir_on_schema_hash_mismatch` therefore treats
/// as a mismatch — the index is discarded and rebuilt. That is the FAIL-SAFE
/// direction: the cost of a torn sentinel is a rebuild, never a stale-schema
/// index read as current. Making it atomic would only save an unnecessary
/// rebuild in a rare crash window, and the atomic helpers in this tree are
/// private to other modules.
fn write_root_schema_hash_file(index_path: &Path) -> Result<()> {
    fs::write(
        index_path.join("schema_hash.json"),
        format!("{{\"schema_hash\":\"{CASS_SCHEMA_HASH}\"}}"),
    )
    .with_context(|| {
        format!(
            "writing cass schema hash metadata for searchable index {}",
            index_path.display()
        )
    })?;
    Ok(())
}

fn manifest_relative_shard_path(shard_idx: usize) -> String {
    format!("shards/shard-{shard_idx:05}")
}

fn meta_fingerprint_for_existing_index_dir(index_path: &Path) -> Result<String> {
    let meta_path = index_path.join("meta.json");
    let bytes = fs::read(&meta_path)
        .with_context(|| format!("reading Tantivy meta file {}", meta_path.display()))?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

fn validate_federated_shard_relative_path(relative_path: &str) -> Result<()> {
    if relative_path.trim().is_empty() {
        return Err(anyhow::anyhow!(
            "federated lexical shard path must not be empty"
        ));
    }

    let path = Path::new(relative_path);
    let mut components = path.components();
    match components.next() {
        Some(std::path::Component::Normal(component))
            if component == std::ffi::OsStr::new("shards") => {}
        _ => {
            return Err(anyhow::anyhow!(
                "federated lexical shard path must stay under shards/: {}",
                relative_path
            ));
        }
    }

    let mut has_child = false;
    for component in components {
        match component {
            std::path::Component::Normal(_) => has_child = true,
            _ => {
                return Err(anyhow::anyhow!(
                    "federated lexical shard path must be a clean relative path: {}",
                    relative_path
                ));
            }
        }
    }

    if !has_child {
        return Err(anyhow::anyhow!(
            "federated lexical shard path must name a shard directory under shards/: {}",
            relative_path
        ));
    }

    Ok(())
}

fn validate_federated_shard_meta_fingerprint(fingerprint: &str) -> Result<()> {
    if fingerprint.len() != 64 || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(anyhow::anyhow!(
            "federated lexical shard meta fingerprint must be a 64-character hex BLAKE3 digest"
        ));
    }
    Ok(())
}

fn federated_search_manifest_summary(
    index_path: &Path,
    manifest: &FederatedSearchManifest,
) -> Result<SearchableIndexSummary> {
    let mut docs = 0usize;
    let mut segments = 0usize;
    for shard in &manifest.shards {
        docs = docs.checked_add(shard.docs).with_context(|| {
            format!(
                "federated search manifest doc count overflows platform usize: {}",
                index_path.display()
            )
        })?;
        segments = segments.checked_add(shard.segments).with_context(|| {
            format!(
                "federated search manifest segment count overflows platform usize: {}",
                index_path.display()
            )
        })?;
    }
    Ok(SearchableIndexSummary { docs, segments })
}

fn validate_federated_search_manifest(
    index_path: &Path,
    manifest: &FederatedSearchManifest,
    verify_shard_fingerprints: bool,
) -> Result<()> {
    if manifest.version != FEDERATED_SEARCH_MANIFEST_VERSION {
        return Err(anyhow::anyhow!(
            "unsupported federated search manifest version: expected {}, got {}",
            FEDERATED_SEARCH_MANIFEST_VERSION,
            manifest.version
        ));
    }
    if manifest.kind != FEDERATED_SEARCH_MANIFEST_KIND {
        return Err(anyhow::anyhow!(
            "unexpected federated search manifest kind: expected {}, got {}",
            FEDERATED_SEARCH_MANIFEST_KIND,
            manifest.kind
        ));
    }
    if manifest.schema_hash != CASS_SCHEMA_HASH {
        return Err(anyhow::anyhow!(
            "federated search manifest schema mismatch: expected {}, got {}",
            CASS_SCHEMA_HASH,
            manifest.schema_hash
        ));
    }
    if manifest.shards.is_empty() {
        return Err(anyhow::anyhow!(
            "federated search manifest must contain at least one shard"
        ));
    }

    let mut seen_relative_paths = BTreeSet::new();
    for shard in &manifest.shards {
        validate_federated_shard_relative_path(&shard.relative_path)?;
        validate_federated_shard_meta_fingerprint(&shard.meta_fingerprint)?;
        if !seen_relative_paths.insert(shard.relative_path.clone()) {
            return Err(anyhow::anyhow!(
                "federated search manifest contains duplicate shard path: {}",
                shard.relative_path
            ));
        }

        if verify_shard_fingerprints {
            let shard_path = index_path.join(&shard.relative_path);
            let actual = meta_fingerprint_for_existing_index_dir(&shard_path)?;
            if actual != shard.meta_fingerprint {
                return Err(anyhow::anyhow!(
                    "federated lexical shard fingerprint mismatch for {}: expected {}, got {}",
                    shard_path.display(),
                    shard.meta_fingerprint,
                    actual
                ));
            }
        }
    }

    federated_search_manifest_summary(index_path, manifest)?;
    Ok(())
}

fn federated_evidence_chunk_role(relative_path: &str) -> EvidenceBundleChunkRole {
    if relative_path == FEDERATED_SEARCH_MANIFEST_FILE {
        EvidenceBundleChunkRole::Manifest
    } else if relative_path == "schema_hash.json"
        || relative_path == "meta.json"
        || relative_path.ends_with("/meta.json")
    {
        EvidenceBundleChunkRole::Metadata
    } else if relative_path.starts_with("shards/") {
        EvidenceBundleChunkRole::LexicalShard
    } else {
        EvidenceBundleChunkRole::Other
    }
}

fn standard_lexical_evidence_chunk_role(relative_path: &str) -> EvidenceBundleChunkRole {
    if relative_path == "schema_hash.json" || relative_path == "meta.json" {
        EvidenceBundleChunkRole::Metadata
    } else {
        EvidenceBundleChunkRole::LexicalShard
    }
}

pub(crate) fn current_schema_hash_file_matches(index_path: &Path) -> Result<()> {
    let schema_hash_path = index_path.join("schema_hash.json");
    let content = fs::read_to_string(&schema_hash_path).with_context(|| {
        format!(
            "reading cass schema hash metadata for lexical artifact {}",
            schema_hash_path.display()
        )
    })?;
    let value: serde_json::Value = serde_json::from_str(&content).with_context(|| {
        format!(
            "parsing cass schema hash metadata for lexical artifact {}",
            schema_hash_path.display()
        )
    })?;
    let stored_hash = value
        .get("schema_hash")
        .and_then(|value| value.as_str())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "lexical artifact schema hash metadata is missing schema_hash: {}",
                schema_hash_path.display()
            )
        })?;
    if stored_hash != CASS_SCHEMA_HASH {
        return Err(anyhow::anyhow!(
            "lexical artifact schema mismatch: expected {}, got {}",
            CASS_SCHEMA_HASH,
            stored_hash
        ));
    }
    Ok(())
}

/// Admit an incremental writer without replacing an existing generation.
///
/// Call while holding the index-run lease, before writing any new sidecars.
/// Unlike a staged authoritative rebuild, a live writer only owns its selected
/// sources and cannot replace the rest of the archive after a schema change.
/// Missing metadata is safe only for an absent or empty directory: retained
/// manifests, segments and checkpoints may still belong to a recoverable index.
/// This checks metadata only; the native writer still validates the index.
pub(crate) fn admit_live_lexical_index_write(index_path: &Path) -> Result<()> {
    let admission = (|| -> Result<()> {
        let schema_path = index_path.join("schema_hash.json");
        match fs::symlink_metadata(&schema_path) {
            Ok(_) => return current_schema_hash_file_matches(index_path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("inspecting lexical schema metadata"),
        }

        let mut entries = match fs::read_dir(index_path) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("inspecting lexical index directory"),
        };
        if let Some(entry) = entries.next() {
            let entry = entry.context("inspecting an existing lexical artifact")?;
            anyhow::bail!(
                "lexical schema metadata is missing from a nonempty index directory (found {})",
                entry.path().display()
            );
        }
        Ok(())
    })();
    admission.with_context(|| {
        format!(
            "lexical schema repair required before incremental writes to {}; existing index retained; \
             run `cass index --full --json` (or `cass index --force-rebuild --json` to rebuild from the \
             canonical archive only) with the same data directory, then retry the scoped operation",
            index_path.display()
        )
    })
}

fn relative_artifact_path_string(relative_path: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for component in relative_path.components() {
        match component {
            std::path::Component::Normal(part) => {
                let part = part.to_str().ok_or_else(|| {
                    anyhow::anyhow!(
                        "lexical artifact path is not UTF-8: {}",
                        relative_path.display()
                    )
                })?;
                parts.push(part);
            }
            _ => {
                return Err(anyhow::anyhow!(
                    "lexical artifact path contains an unsafe component: {}",
                    relative_path.display()
                ));
            }
        }
    }
    if parts.is_empty() {
        return Err(anyhow::anyhow!("lexical artifact path must not be empty"));
    }
    Ok(parts.join("/"))
}

fn is_evidence_bundle_writer_file(relative_path: &str) -> bool {
    relative_path == EVIDENCE_BUNDLE_MANIFEST_FILE
        || relative_path == EVIDENCE_BUNDLE_MANIFEST_TEMP_FILE
}

fn collect_federated_evidence_artifact_paths(
    root: &Path,
    current: &Path,
    relative_paths: &mut Vec<String>,
) -> Result<()> {
    let entries = fs::read_dir(current)
        .with_context(|| format!("reading artifact dir {}", current.display()))?;
    for entry in entries {
        let entry =
            entry.with_context(|| format!("reading artifact entry in {}", current.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("reading artifact file type {}", path.display()))?;
        if file_type.is_dir() {
            collect_federated_evidence_artifact_paths(root, &path, relative_paths)?;
        } else if file_type.is_file() {
            let relative_path = path.strip_prefix(root).with_context(|| {
                format!(
                    "computing relative artifact path for {} under {}",
                    path.display(),
                    root.display()
                )
            })?;
            let relative_path = relative_artifact_path_string(relative_path)?;
            if !is_evidence_bundle_writer_file(&relative_path) {
                relative_paths.push(relative_path);
            }
        } else {
            return Err(anyhow::anyhow!(
                "lexical artifact contains unsupported non-file entry: {}",
                path.display()
            ));
        }
    }
    Ok(())
}

fn lexical_evidence_bundle_id(chunks: &[EvidenceBundleChunk]) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"cass-lexical-evidence-v1\n");
    for chunk in chunks {
        let bytes = serde_json::to_vec(chunk).context("serializing evidence bundle chunk")?;
        hasher.update(&bytes);
        hasher.update(b"\n");
    }
    Ok(format!("cass-lexical-{}", hasher.finalize().to_hex()))
}

fn lexical_search_evidence_bundle_manifest_with_roles(
    index_path: &Path,
    role_for_path: fn(&str) -> EvidenceBundleChunkRole,
) -> Result<EvidenceBundleManifest> {
    let mut relative_paths = Vec::new();
    collect_federated_evidence_artifact_paths(index_path, index_path, &mut relative_paths)?;
    relative_paths.sort();

    let chunks = relative_paths
        .into_iter()
        .map(|relative_path| {
            let role = role_for_path(&relative_path);
            EvidenceBundleChunk::from_file(index_path, relative_path, role, true, None)
        })
        .collect::<Result<Vec<_>>>()?;
    let bundle_id = lexical_evidence_bundle_id(&chunks)?;
    let mut evidence =
        EvidenceBundleManifest::new(bundle_id, EvidenceBundleKind::LexicalGeneration, 0);
    evidence.chunks = chunks;
    Ok(evidence)
}

/// Build a deterministic evidence manifest for any cass lexical artifact.
///
/// Normal Tantivy directories and federated lexical bundles both use this proof
/// surface before remote exchange. Federated bundles get their contract and
/// shard fingerprints validated; standard indexes require the current
/// `schema_hash.json` and a readable searchable summary.
pub fn lexical_search_evidence_bundle_manifest(
    index_path: &Path,
) -> Result<EvidenceBundleManifest> {
    if let Some(manifest) = load_federated_search_manifest_internal(index_path)? {
        validate_federated_search_manifest(index_path, &manifest, true)?;
        return lexical_search_evidence_bundle_manifest_with_roles(
            index_path,
            federated_evidence_chunk_role,
        );
    }

    current_schema_hash_file_matches(index_path)?;
    searchable_index_summary(index_path)?.ok_or_else(|| {
        anyhow::anyhow!(
            "cannot build lexical evidence bundle because no searchable index exists in {}",
            index_path.display()
        )
    })?;
    lexical_search_evidence_bundle_manifest_with_roles(
        index_path,
        standard_lexical_evidence_chunk_role,
    )
}

/// Build a deterministic evidence manifest for a federated lexical bundle.
///
/// This is the admission proof remote artifact exchange can compare before
/// accepting a copied bundle: the federated manifest is contract-validated,
/// every shard `meta.json` fingerprint is checked, then every regular file in
/// the bundle is recorded with a BLAKE3 digest. The evidence manifest itself is
/// excluded so repeated verification does not self-mutate the proof.
pub fn federated_search_evidence_bundle_manifest(
    index_path: &Path,
) -> Result<EvidenceBundleManifest> {
    let Some(manifest) = load_federated_search_manifest_internal(index_path)? else {
        return Err(anyhow::anyhow!(
            "cannot build federated lexical evidence bundle without {} in {}",
            FEDERATED_SEARCH_MANIFEST_FILE,
            index_path.display()
        ));
    };
    validate_federated_search_manifest(index_path, &manifest, true)?;
    lexical_search_evidence_bundle_manifest_with_roles(index_path, federated_evidence_chunk_role)
}

pub fn write_federated_search_evidence_bundle_manifest(index_path: &Path) -> Result<PathBuf> {
    let manifest = federated_search_evidence_bundle_manifest(index_path)?;
    manifest.save(index_path)
}

pub fn write_lexical_search_evidence_bundle_manifest(index_path: &Path) -> Result<PathBuf> {
    let manifest = lexical_search_evidence_bundle_manifest(index_path)?;
    manifest.save(index_path)
}

fn load_federated_search_manifest_internal(
    index_path: &Path,
) -> Result<Option<FederatedSearchManifest>> {
    let manifest_path = federated_search_manifest_path(index_path);
    match fs::read(&manifest_path) {
        Ok(bytes) => {
            let manifest =
                serde_json::from_slice::<FederatedSearchManifest>(&bytes).with_context(|| {
                    format!(
                        "parsing federated search manifest {}",
                        manifest_path.display()
                    )
                })?;
            validate_federated_search_manifest(index_path, &manifest, false).with_context(
                || {
                    format!(
                        "validating federated search manifest {}",
                        manifest_path.display()
                    )
                },
            )?;
            Ok(Some(manifest))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| {
            format!(
                "reading federated search manifest {}",
                manifest_path.display()
            )
        }),
    }
}

pub fn searchable_index_exists(index_path: &Path) -> bool {
    // A Quill index announces itself with its MANIFEST; `meta.json` is
    // the Tantivy-era marker and is still accepted so a not-yet-migrated
    // directory is recognized as an index (and therefore rebuilt) rather than
    // being mistaken for an empty one.
    crate::search::quill_bridge::published_manifest_path(index_path).is_some()
        || index_path.join("meta.json").exists()
        || federated_search_manifest_path(index_path).exists()
}

/// Readers and their source path travel together from admission into search.
/// Retaining these owners avoids reopening (and revalidating) every segment
/// after the strict read-only contract check has already succeeded.
pub(crate) struct OpenedLexicalIndex {
    pub(crate) path: PathBuf,
    pub(crate) reader: Option<(frankensearch::quill::QuillSearchIndex, Fields)>,
    pub(crate) federated_readers: Option<Vec<(frankensearch::quill::QuillSearchIndex, Fields)>>,
    /// Capture before opening retained readers. Structural validation is also
    /// used by forget repair while the fence is pending, so retain admission
    /// failures for the search consumer instead of preventing that repair.
    pub(crate) privacy: Result<Option<super::privacy::PrivacySnapshot>>,
}

impl std::fmt::Debug for OpenedLexicalIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenedLexicalIndex")
            .field("path", &self.path)
            .field("standard_reader", &self.reader.is_some())
            .field(
                "federated_readers",
                &self.federated_readers.as_ref().map(Vec::len),
            )
            .finish()
    }
}

pub fn validate_searchable_index_contract(index_path: &Path) -> Result<()> {
    open_validated_lexical_index(index_path).map(|_| ())
}

/// [`validate_searchable_index_contract`] plus the [`SearchableIndexSummary`]
/// of the same open. Asking for the summary first and validating afterwards
/// opened the index twice, and every Quill open hashes every live segment.
pub fn validated_searchable_index_summary(index_path: &Path) -> Result<SearchableIndexSummary> {
    let opened = open_validated_lexical_index(index_path)?;
    opened_lexical_index_summary(&opened)
}

/// The [`SearchableIndexSummary`] of a generation that
/// [`open_validated_lexical_index`] already opened, read from its own reader
/// rather than from another open.
pub(crate) fn opened_lexical_index_summary(
    opened: &OpenedLexicalIndex,
) -> Result<SearchableIndexSummary> {
    if let Some((reader, _)) = opened.reader.as_ref() {
        return Ok(SearchableIndexSummary {
            docs: usize::try_from(reader.doc_count()?).unwrap_or(usize::MAX),
            segments: reader.segment_count()?,
        });
    }
    // A federated bundle validated each shard above; its summary comes from
    // the bundle manifest without another open.
    searchable_index_summary(&opened.path)?.ok_or_else(|| {
        anyhow::anyhow!(
            "validated lexical index has no summary: {}",
            opened.path.display()
        )
    })
}

pub(crate) fn open_validated_lexical_index(index_path: &Path) -> Result<OpenedLexicalIndex> {
    let privacy = super::privacy::PrivacySnapshot::for_index(index_path);
    if let Some(readers) = open_federated_search_readers(index_path)? {
        return Ok(OpenedLexicalIndex {
            path: index_path.to_path_buf(),
            reader: None,
            federated_readers: Some(readers),
            privacy: privacy.and_then(|snapshot| {
                snapshot.validate()?;
                Ok(Some(snapshot))
            }),
        });
    }

    validate_standard_lexical_metadata(index_path)?;
    let reader = crate::search::quill_bridge::open_cass_reader(index_path).with_context(|| {
        format!(
            "opening standard lexical index reader {}",
            index_path.display()
        )
    })?;
    Ok(OpenedLexicalIndex {
        path: index_path.to_path_buf(),
        reader: Some((reader, cass_field_handles())),
        federated_readers: None,
        privacy: privacy.and_then(|snapshot| {
            snapshot.validate()?;
            Ok(Some(snapshot))
        }),
    })
}

/// Validate a standard lexical generation and retain its authenticated native
/// owner for a content audit. Metadata checks alone never admit a generation:
/// the snapshot open below performs the same segment validation as a reader.
pub(crate) fn open_validated_lexical_snapshot(
    index_path: &Path,
) -> Result<std::sync::Arc<frankensearch::quill::KeeperSnapshot>> {
    if federated_search_manifest_path(index_path).exists() {
        anyhow::bail!("a federated lexical bundle cannot be audited as a single native snapshot");
    }
    validate_standard_lexical_metadata(index_path)?;
    crate::search::quill_bridge::open_cass_snapshot(index_path)
}

fn validate_standard_lexical_metadata(index_path: &Path) -> Result<()> {
    // No `meta.json` fallback here, unlike `searchable_index_exists` — the
    // asymmetry is deliberate. `exists` answers "is there an index generation
    // here?", so a pre-migration Tantivy directory counts (it is an index, and
    // recognizing it is what makes the flip REBUILD rather than mistake the
    // directory for empty). This function answers "is the index usable by the
    // current engine?", and a Tantivy `meta.json` is not: Quill cannot read
    // those segments. Accepting it here would report a contract-valid index
    // that no reader can open.
    if crate::search::quill_bridge::published_manifest_path(index_path).is_none() {
        return Err(anyhow::anyhow!(
            "standard lexical index metadata is missing in {}",
            index_path.display()
        ));
    }
    current_schema_hash_file_matches(index_path)
}

pub fn searchable_index_modified_time(index_path: &Path) -> Option<SystemTime> {
    // Prefer the active engine's publication authority. The remaining paths
    // support legacy Tantivy generations and federated lexical bundles.
    if let Some(manifest) = crate::search::quill_bridge::published_manifest_path(index_path) {
        return fs::metadata(manifest).and_then(|m| m.modified()).ok();
    }

    let meta_path = index_path.join("meta.json");
    if meta_path.exists() {
        return fs::metadata(meta_path).and_then(|m| m.modified()).ok();
    }
    fs::metadata(federated_search_manifest_path(index_path))
        .and_then(|m| m.modified())
        .ok()
}

pub fn searchable_index_fingerprint(index_path: &Path) -> Result<Option<String>> {
    // A Quill index publishes its state as MANIFEST; hashing it gives the same
    // "changes exactly when a new generation is published" property the
    // Tantivy-era `meta.json` hash had. Checked FIRST because it is the current
    // format — `meta.json` below is only reachable for a not-yet-migrated
    // directory, and returning None for a live Quill index silently broke the
    // daemon's served-generation tracking and the rebuild checkpoint's meta
    // fingerprint (both treat None as "no published index").
    let quill_manifest = index_path.join(crate::search::quill_bridge::QUILL_INDEX_MARKER);
    match fs::read(&quill_manifest) {
        Ok(bytes) => return Ok(Some(blake3::hash(&bytes).to_hex().to_string())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| {
                format!("reading Quill index manifest {}", quill_manifest.display())
            });
        }
    }
    // Between the two renames of a publish the served generation, and with it
    // this fingerprint, is the one now called MANIFEST.prev.
    if let Some(manifest) = crate::search::quill_bridge::published_manifest_path(index_path) {
        return fs::read(&manifest)
            .map(|bytes| Some(blake3::hash(&bytes).to_hex().to_string()))
            .with_context(|| format!("reading Quill index manifest {}", manifest.display()));
    }

    let meta_path = index_path.join("meta.json");
    match fs::read(&meta_path) {
        Ok(bytes) => Ok(Some(blake3::hash(&bytes).to_hex().to_string())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let manifest_path = federated_search_manifest_path(index_path);
            match fs::read(&manifest_path) {
                Ok(bytes) => Ok(Some(blake3::hash(&bytes).to_hex().to_string())),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err).with_context(|| {
                    format!(
                        "reading federated search manifest {}",
                        manifest_path.display()
                    )
                }),
            }
        }
        Err(err) => {
            Err(err).with_context(|| format!("reading Tantivy meta file {}", meta_path.display()))
        }
    }
}

pub fn searchable_index_summary(index_path: &Path) -> Result<Option<SearchableIndexSummary>> {
    if let Some(manifest) = load_federated_search_manifest_internal(index_path)? {
        return federated_search_manifest_summary(index_path, &manifest).map(Some);
    }

    // A Quill index reports its own doc and segment counts; the Tantivy-era
    // `meta.json` read below remains for a not-yet-migrated directory so a
    // pre-flip index still summarizes (and therefore still rebuilds) instead of
    // reading as "no index".
    if crate::search::quill_bridge::published_manifest_path(index_path).is_some() {
        let reader = crate::search::quill_bridge::open_cass_reader(index_path)?;
        return Ok(Some(SearchableIndexSummary {
            docs: usize::try_from(reader.doc_count()?).unwrap_or(usize::MAX),
            segments: reader.segment_count()?,
        }));
    }

    let meta_path = index_path.join("meta.json");
    if !meta_path.exists() {
        return Ok(None);
    }

    if let Some(summary) = searchable_index_summary_from_tantivy_meta(index_path)? {
        return Ok(Some(summary));
    }

    let mut index = Index::open_in_dir(index_path).with_context(|| {
        format!(
            "opening searchable Tantivy index directory for summary: {}",
            index_path.display()
        )
    })?;
    ensure_tokenizer(&mut index);
    let segment_metas = index
        .searchable_segment_metas()
        .context("reading searchable segment metadata for Tantivy summary")?;
    Ok(Some(SearchableIndexSummary {
        docs: segment_metas
            .iter()
            .map(|segment| segment.num_docs() as usize)
            .sum(),
        segments: segment_metas.len(),
    }))
}

/// Live-document count of a searchable lexical generation from manifest
/// metadata alone (GH #457): the Quill MANIFEST of a single generation, or
/// the sum over every shard of a federated bundle. Never opens a segment.
///
/// `None` for a Tantivy-era directory (no live count without an engine open)
/// and when no manifest decodes.
#[must_use]
pub fn searchable_index_live_doc_count(index_path: &Path) -> Option<u64> {
    searchable_index_live_docs(index_path).map(|live| live.live_docs)
}

/// What a searchable lexical generation serves, from manifest metadata alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchableLiveDocs {
    pub live_docs: u64,
    /// The worst MANIFEST slot any shard was read from (mknmt): a federated
    /// bundle serves an older generation as soon as one shard does.
    pub manifest_source: crate::search::quill_bridge::QuillManifestSource,
}

/// [`searchable_index_live_doc_count`] together with the MANIFEST slot it was
/// read from. Same `None` cases.
#[must_use]
pub fn searchable_index_live_docs(index_path: &Path) -> Option<SearchableLiveDocs> {
    if let Ok(Some(manifest)) = load_federated_search_manifest_internal(index_path) {
        let mut total = SearchableLiveDocs {
            live_docs: 0,
            manifest_source: crate::search::quill_bridge::QuillManifestSource::Current,
        };
        for shard in &manifest.shards {
            let shard_live = crate::search::quill_bridge::manifest_live_doc_count(
                &index_path.join(&shard.relative_path),
            )?;
            total.live_docs = total.live_docs.saturating_add(shard_live.live_docs);
            total.manifest_source = total.manifest_source.max(shard_live.source);
        }
        return Some(total);
    }
    crate::search::quill_bridge::manifest_live_doc_count(index_path).map(|live| {
        SearchableLiveDocs {
            live_docs: live.live_docs,
            manifest_source: live.source,
        }
    })
}

fn searchable_index_summary_from_tantivy_meta(
    index_path: &Path,
) -> Result<Option<SearchableIndexSummary>> {
    let meta_path = index_path.join("meta.json");
    let bytes = fs::read(&meta_path)
        .with_context(|| format!("reading Tantivy meta file {}", meta_path.display()))?;
    let meta: serde_json::Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing Tantivy meta file {}", meta_path.display()))?;
    let Some(segments) = meta.get("segments").and_then(|value| value.as_array()) else {
        return Ok(None);
    };

    let mut docs = 0usize;
    for segment in segments {
        if segment
            .get("deletes")
            .is_some_and(|deletes| !deletes.is_null())
        {
            return Ok(None);
        }
        let Some(max_doc) = segment.get("max_doc").and_then(|value| value.as_u64()) else {
            return Ok(None);
        };
        let max_doc = usize::try_from(max_doc).with_context(|| {
            format!(
                "Tantivy segment max_doc exceeds platform usize in {}",
                meta_path.display()
            )
        })?;
        docs = docs.checked_add(max_doc).with_context(|| {
            format!(
                "Tantivy segment doc count overflows platform usize in {}",
                meta_path.display()
            )
        })?;
    }

    Ok(Some(SearchableIndexSummary {
        docs,
        segments: segments.len(),
    }))
}

/// Open one reader per federated shard.
///
/// `reload_policy` is retained for caller shape but has no Quill equivalent: a
/// Quill reader is bound to the snapshot it opened, so freshness comes from
/// reopening rather than from a watch policy.
pub fn open_federated_search_readers(
    index_path: &Path,
) -> Result<Option<Vec<(frankensearch::quill::QuillSearchIndex, Fields)>>> {
    let Some(manifest) = load_federated_search_manifest_internal(index_path)? else {
        return Ok(None);
    };
    validate_federated_search_manifest(index_path, &manifest, true)?;

    let readers = manifest
        .shards
        .into_iter()
        .map(|shard| {
            let shard_path = index_path.join(&shard.relative_path);
            crate::search::quill_bridge::open_cass_reader(&shard_path)
                .map(|reader| (reader, cass_field_handles()))
                .with_context(|| {
                    format!(
                        "opening federated lexical shard reader {}",
                        shard_path.display()
                    )
                })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(readers))
}

fn materialize_federated_search_bundle_for_write(index_path: &Path) -> Result<()> {
    let Some(manifest) = load_federated_search_manifest_internal(index_path)? else {
        return Ok(());
    };
    validate_federated_search_manifest(index_path, &manifest, true)?;

    let stage_parent = index_path.parent().unwrap_or(index_path);
    let materialize_root = tempfile::Builder::new()
        .prefix("cass-federated-materialize-")
        .tempdir_in(stage_parent)
        .with_context(|| {
            format!(
                "creating staging directory to materialize federated lexical bundle {}",
                index_path.display()
            )
        })?;
    let materialized_index_path = materialize_root.path().join("index");
    let shard_paths = manifest
        .shards
        .iter()
        .map(|shard| index_path.join(&shard.relative_path))
        .collect::<Vec<_>>();

    TantivyIndex::assemble_compatible_index_directory_files(&materialized_index_path, &shard_paths)
        .with_context(|| {
            format!(
                "materializing federated lexical bundle into mutable Tantivy index {}",
                index_path.display()
            )
        })?;

    // #289: the atomic swap below replaces the entire live directory, so any
    // cass sidecar metadata (rebuild checkpoint, refresh ledger, generation
    // manifest, equivalence evidence) that is not carried into the
    // materialized directory is silently destroyed. Losing the completed
    // rebuild checkpoint in particular makes every later search WARN about a
    // missing checkpoint and re-arms heavyweight authoritative rebuilds.
    for sidecar in LEXICAL_SIDECAR_FILES_CARRIED_ACROSS_MATERIALIZATION {
        let source = index_path.join(sidecar);
        match fs::symlink_metadata(&source) {
            Ok(metadata) if metadata.file_type().is_file() => {
                fs::copy(&source, materialized_index_path.join(sidecar)).with_context(|| {
                    format!(
                        "carrying lexical sidecar {} across federated materialization of {}",
                        sidecar,
                        index_path.display()
                    )
                })?;
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "checking lexical sidecar {} before federated materialization of {}",
                        sidecar,
                        index_path.display()
                    )
                });
            }
        }
    }

    if ensure_replaceable_federated_materialization_root(index_path)? {
        fs::remove_dir_all(index_path).with_context(|| {
            format!(
                "removing federated lexical bundle before mutable materialization {}",
                index_path.display()
            )
        })?;
    }
    fs::rename(&materialized_index_path, index_path).with_context(|| {
        format!(
            "publishing materialized mutable Tantivy index {} -> {}",
            materialized_index_path.display(),
            index_path.display()
        )
    })?;
    materialize_root
        .close()
        .context("closing federated lexical materialization staging directory")?;
    Ok(())
}

fn ensure_replaceable_federated_materialization_root(index_path: &Path) -> Result<bool> {
    match fs::symlink_metadata(index_path) {
        Ok(metadata) => {
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                return Err(anyhow::anyhow!(
                    "refusing to materialize federated lexical bundle through symlink: {}",
                    index_path.display()
                ));
            }
            if !file_type.is_dir() {
                return Err(anyhow::anyhow!(
                    "refusing to materialize federated lexical bundle because root is not a directory: {}",
                    index_path.display()
                ));
            }
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| {
            format!(
                "checking federated lexical bundle root before materialization: {}",
                index_path.display()
            )
        }),
    }
}

pub fn publish_federated_searchable_index_directories<P: AsRef<Path>>(
    output_path: &Path,
    input_paths: &[P],
) -> Result<SearchableIndexSummary> {
    if input_paths.is_empty() {
        return Err(anyhow::anyhow!(
            "cannot publish federated lexical bundle without at least one input shard"
        ));
    }
    let mut input_summaries = Vec::with_capacity(input_paths.len());
    for input_path in input_paths {
        let input_path = input_path.as_ref();
        let summary = searchable_index_summary(input_path)?.ok_or_else(|| {
            anyhow::anyhow!(
                "federated lexical publish input is not a searchable index: {}",
                input_path.display()
            )
        })?;
        input_summaries.push((input_path.to_path_buf(), summary));
    }
    publish_federated_searchable_index_directories_with_summaries(output_path, &input_summaries)
}

pub fn publish_federated_searchable_index_directories_with_summaries(
    output_path: &Path,
    input_shards: &[(PathBuf, SearchableIndexSummary)],
) -> Result<SearchableIndexSummary> {
    if input_shards.is_empty() {
        return Err(anyhow::anyhow!(
            "cannot publish federated lexical bundle without at least one input shard"
        ));
    }
    ensure_empty_merge_output_directory(output_path)?;

    let shard_root = output_path.join("shards");
    fs::create_dir_all(&shard_root).with_context(|| {
        format!(
            "creating federated lexical shard root {}",
            shard_root.display()
        )
    })?;

    let mut manifest = FederatedSearchManifest {
        version: FEDERATED_SEARCH_MANIFEST_VERSION,
        kind: FEDERATED_SEARCH_MANIFEST_KIND.to_string(),
        schema_hash: CASS_SCHEMA_HASH.to_string(),
        shards: Vec::with_capacity(input_shards.len()),
    };
    let mut total_docs = 0usize;
    let mut total_segments = 0usize;

    for (shard_idx, (input_path, summary)) in input_shards.iter().enumerate() {
        if !searchable_index_exists(input_path) {
            return Err(anyhow::anyhow!(
                "federated lexical publish input is not a searchable index: {}",
                input_path.display()
            ));
        }
        let meta_fingerprint = meta_fingerprint_for_existing_index_dir(input_path)?;
        let relative_path = manifest_relative_shard_path(shard_idx);
        let destination_path = output_path.join(&relative_path);
        if let Some(parent) = destination_path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "creating parent directory for federated lexical shard {}",
                    destination_path.display()
                )
            })?;
        }
        fs::rename(input_path, &destination_path).with_context(|| {
            format!(
                "moving staged lexical shard {} into federated publish bundle {}",
                input_path.display(),
                destination_path.display()
            )
        })?;

        total_docs = total_docs.checked_add(summary.docs).with_context(|| {
            format!(
                "federated lexical publish doc count overflows platform usize for {}",
                output_path.display()
            )
        })?;
        total_segments = total_segments
            .checked_add(summary.segments)
            .with_context(|| {
                format!(
                    "federated lexical publish segment count overflows platform usize for {}",
                    output_path.display()
                )
            })?;
        manifest.shards.push(FederatedSearchShardManifest {
            relative_path,
            docs: summary.docs,
            segments: summary.segments,
            meta_fingerprint,
        });
    }

    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).context("serializing federated search manifest")?;
    fs::write(federated_search_manifest_path(output_path), &manifest_bytes).with_context(|| {
        format!(
            "writing federated search manifest {}",
            federated_search_manifest_path(output_path).display()
        )
    })?;
    write_root_schema_hash_file(output_path)?;

    Ok(SearchableIndexSummary {
        docs: total_docs,
        segments: total_segments,
    })
}

/// Discard an index whose recorded schema hash is not the current one.
///
/// This is the mismatch-triggered rebuild. The Tantivy backend performed it
/// inside its own `open_or_create`; with Quill owning the index, cass has to do
/// it, and losing it would be silent corruption rather than a loud failure —
/// the engine would happily open a directory written under a different field
/// layout and answer queries from it.
///
/// A missing hash file is NOT a mismatch: a directory with no recorded hash is
/// either brand new or pre-dates the sentinel, and both cases are handled by
/// writing the current hash after creation.
///
/// # This deletes the sidecars too, deliberately
///
/// The generation directory holds more than segments: `.lexical-rebuild-state.json`,
/// `.lexical-rebuild-equivalence.json`, `.lexical-refresh-ledger.json`,
/// `.lexical-refresh-evidence.json`, and `lexical-generation-manifest.json` all
/// live here. Every one of them describes THIS generation's index, so once the
/// index is discarded for a schema mismatch they describe something that no
/// longer exists — a checkpoint whose committed offsets index documents in a
/// different field layout is worse than no checkpoint, because resuming from it
/// would append current-schema documents onto a stale-schema index.
///
/// `load_lexical_rebuild_state` maps a missing state file to `Ok(None)`, which
/// the caller reads as restart-from-zero. That is exactly right here: a schema
/// mismatch means the whole generation is rebuilt regardless.
///
/// This matches the Tantivy backend's behavior, which called
/// `remove_dir_all(path)` on the same condition (`cass_compat.rs`), so the flip
/// preserves it rather than introducing it. Anything that must OUTLIVE a
/// generation belongs in the index ROOT (e.g. `.lexical-publish-backups/`),
/// not inside the generation directory.
fn wipe_index_dir_on_schema_hash_mismatch(index_path: &Path) -> Result<()> {
    let schema_hash_path = index_path.join("schema_hash.json");
    if !schema_hash_path.exists() {
        return Ok(());
    }
    if current_schema_hash_file_matches(index_path).is_ok() {
        return Ok(());
    }
    for entry in fs::read_dir(index_path).with_context(|| {
        format!(
            "reading lexical index directory for schema-mismatch rebuild {}",
            index_path.display()
        )
    })? {
        let entry = entry.with_context(|| {
            format!(
                "reading a lexical index entry for schema-mismatch rebuild {}",
                index_path.display()
            )
        })?;
        let entry_path = entry.path();
        let removal = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            fs::remove_dir_all(&entry_path)
        } else {
            fs::remove_file(&entry_path)
        };
        removal.with_context(|| {
            format!(
                "removing stale lexical artifact during schema-mismatch rebuild {}",
                entry_path.display()
            )
        })?;
    }
    Ok(())
}

pub struct TantivyIndex {
    /// Quill-backed lexical index, driven synchronously through
    /// [`crate::search::quill_bridge`].
    inner: crate::search::quill_bridge::QuillCassIndex,
    pub fields: Fields,
    /// #440: documents still owed to the identity-idempotent (upsert) path
    /// because a resumed rebuild found the published authority ahead of its
    /// durable cursor. `add_prebuilt_document_refs_slice` routes this many
    /// leading documents through upsert, then reverts to plain adds.
    resume_reconcile_docs_remaining: usize,
}

impl TantivyIndex {
    pub(crate) fn path(&self) -> &Path {
        self.inner.path()
    }

    pub fn open_or_create(path: &Path) -> Result<Self> {
        materialize_federated_search_bundle_for_write(path)?;
        wipe_index_dir_on_schema_hash_mismatch(path)?;
        let inner = crate::search::quill_bridge::QuillCassIndex::open_or_create(path)?;
        // The rebuild sentinel is cass's, not the engine's: it is what makes a
        // schema-generation change trigger an automatic reindex instead of a
        // corrupt read. The Tantivy backend wrote it inside its own
        // open_or_create; with Quill owning the index, cass writes it here.
        write_root_schema_hash_file(path)?;
        // The compiled CASS schema is fixed, so field handles no longer come
        // from a runtime schema read; they are the pinned ordinals.
        let fields = cass_field_handles();
        Ok(Self {
            inner,
            fields,
            resume_reconcile_docs_remaining: 0,
        })
    }

    pub fn open_or_create_with_writer_parallelism(
        path: &Path,
        writer_parallelism: usize,
    ) -> Result<Self> {
        materialize_federated_search_bundle_for_write(path)?;
        // Same mismatch guard as `open_or_create`. Without it this constructor
        // would open a stale-schema index and then `write_root_schema_hash_file`
        // would STAMP it as current — turning a detectable mismatch into a
        // silent one, which is strictly worse than not checking at all.
        wipe_index_dir_on_schema_hash_mismatch(path)?;
        // Quill does not take a per-index writer-thread count: the CASS schema
        // is wider than the shipping five-field shape, so its ingest takes the
        // scalar route by construction and there are no writer threads to
        // size. The hint is accepted so callers keep their shape.
        let _ = writer_parallelism;
        let inner = crate::search::quill_bridge::QuillCassIndex::open_or_create(path)?;
        write_root_schema_hash_file(path)?;
        let fields = cass_field_handles();
        Ok(Self {
            inner,
            fields,
            resume_reconcile_docs_remaining: 0,
        })
    }

    pub fn add_conversation(&mut self, conv: &NormalizedConversation) -> Result<()> {
        // ibuuh.32 migration: route the in-tree convenience entrypoint
        // through the packet-driven pipeline so the lexical sink stops
        // re-deriving doc context from the raw NormalizedConversation
        // separately. The legacy `add_messages_with_conversation_id`
        // path remains for indexer/mod.rs callers until that file's
        // exclusive lock is released and they can migrate too.
        let provenance = ConversationPacketProvenance::local();
        let packet = ConversationPacket::from_normalized_conversation(conv, provenance);
        self.add_messages_from_packet(&packet, None, None, |_| Ok(()))
    }

    pub fn add_conversation_with_id(
        &mut self,
        conv: &NormalizedConversation,
        conversation_id: Option<i64>,
    ) -> Result<()> {
        let provenance = ConversationPacketProvenance::local();
        let mut packet = ConversationPacket::from_normalized_conversation(conv, provenance);
        // Stamp the canonical id onto the packet identity so the lexical
        // doc carries the same conversation_id the legacy path emitted.
        packet.payload.identity.conversation_id = conversation_id;
        self.add_messages_from_packet(&packet, None, conversation_id, |_| Ok(()))
    }

    pub fn delete_all(&mut self) -> Result<()> {
        self.inner.delete_all()
    }

    pub fn commit(&mut self) -> Result<()> {
        self.inner.commit()
    }

    /// See [`crate::search::quill_bridge::QuillCassIndex::retire_unclaimed_manifest`].
    pub(crate) fn retire_unclaimed_manifest(&self) -> Result<()> {
        self.inner.retire_unclaimed_manifest()
    }

    /// GH #446: route the stall watchdog's liveness signal into the Quill
    /// sink so accumulate / commit / merge work ticks `activity` — see
    /// `quill_bridge::EngineLivenessProbe`.
    pub fn set_heartbeat(
        &mut self,
        heartbeat: Option<crate::search::quill_bridge::EngineHeartbeat>,
    ) {
        self.inner.set_heartbeat(heartbeat);
    }

    pub fn configure_bulk_load_merge_policy(&mut self) {
        self.inner.configure_bulk_load_merge_policy();
    }

    pub fn reader(&self) -> Result<frankensearch::quill::QuillSearchIndex> {
        self.inner.reader()
    }

    /// The durable generation protected by this writer's native admission.
    /// Cloning its immutable view avoids a second segment admission and keeps
    /// rebuild recovery's content audit bound to the generation it will extend.
    pub fn committed_snapshot(
        &self,
    ) -> Result<std::sync::Arc<frankensearch::quill::KeeperSnapshot>> {
        self.inner.committed_snapshot()
    }

    /// Live segments in the validated published snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when publication authority cannot prove the snapshot
    /// readable, including after a fresh reader admission.
    pub fn segment_count(&self) -> Result<usize> {
        self.inner.segment_count()
    }

    /// Current merge policy status for the validated published snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when the published segment count cannot be read.
    pub fn merge_status(&self) -> Result<MergeStatus> {
        let segments = self.segment_count()?;
        Ok(self.inner.merge_status(segments, now_unix_millis()))
    }

    /// Attempt to merge segments if idle conditions are met.
    /// Returns Ok(true) if merge was triggered, Ok(false) if skipped.
    pub fn optimize_if_idle(&mut self) -> Result<bool> {
        self.inner.optimize_if_idle(now_unix_millis())
    }

    /// At most one bounded segment merge; see
    /// [`QuillCassIndex::fold_largest_small_run`].
    pub fn fold_largest_small_run(&mut self) -> Result<bool> {
        self.inner.fold_largest_small_run(now_unix_millis())
    }

    /// Force immediate segment merge and wait for completion.
    /// Use sparingly - blocks until merge finishes.
    pub fn force_merge(&mut self) -> Result<()> {
        self.inner.force_merge()?;
        self.inner.note_merged(now_unix_millis());
        Ok(())
    }

    /// Test-only: stop [`Self::force_merge`] after its first `runs` merges.
    #[cfg(test)]
    pub(crate) fn force_merge_first_runs_for_test(&mut self, runs: usize) -> Result<()> {
        self.inner.force_merge_first_runs_for_test(runs)
    }

    pub fn merge_compatible_index_directories<P: AsRef<Path>>(
        output_path: &Path,
        input_paths: &[P],
    ) -> Result<Self> {
        if input_paths.is_empty() {
            return Err(anyhow::anyhow!(
                "cannot merge Tantivy index directories without at least one input"
            ));
        }
        ensure_empty_merge_output_directory(output_path)?;

        let indices = input_paths
            .iter()
            .map(|input_path| {
                let input_path = input_path.as_ref();
                let mut index = Index::open_in_dir(input_path).with_context(|| {
                    format!(
                        "opening compatible Tantivy index directory for merge: {}",
                        input_path.display()
                    )
                })?;
                ensure_tokenizer(&mut index);
                Ok(index)
            })
            .collect::<Result<Vec<_>>>()?;
        let output_directory = tantivy_crate::directory::MmapDirectory::open(output_path)
            .with_context(|| {
                format!(
                    "opening Tantivy output directory for merged index: {}",
                    output_path.display()
                )
            })?;
        let mut merged = tantivy_crate::indexer::merge_indices(&indices, output_directory)
            .with_context(|| {
                format!(
                    "merging {} compatible Tantivy index directories into {}",
                    indices.len(),
                    output_path.display()
                )
            })?;
        ensure_tokenizer(&mut merged);
        fs::write(
            output_path.join("schema_hash.json"),
            format!("{{\"schema_hash\":\"{CASS_SCHEMA_HASH}\"}}"),
        )
        .with_context(|| {
            format!(
                "writing cass schema hash metadata for merged Tantivy index {}",
                output_path.display()
            )
        })?;
        drop(merged);
        Self::open_or_create(output_path)
    }

    pub fn assemble_compatible_index_directories<P: AsRef<Path>>(
        output_path: &Path,
        input_paths: &[P],
    ) -> Result<Self> {
        Self::assemble_compatible_index_directory_files(output_path, input_paths)?;
        Self::open_or_create(output_path)
    }

    fn assemble_compatible_index_directory_files<P: AsRef<Path>>(
        output_path: &Path,
        input_paths: &[P],
    ) -> Result<()> {
        if input_paths.is_empty() {
            return Err(anyhow::anyhow!(
                "cannot assemble Tantivy index directories without at least one input"
            ));
        }
        ensure_empty_merge_output_directory(output_path)?;

        let mut combined_index_meta: Option<tantivy_crate::IndexMeta> = None;
        let mut combined_segments = Vec::new();
        let mut max_opstamp = 0u64;
        let mut managed_paths = BTreeSet::new();

        for input_path in input_paths {
            let input_path = input_path.as_ref();
            let mut index = Index::open_in_dir(input_path).with_context(|| {
                format!(
                    "opening compatible Tantivy index directory for assembly: {}",
                    input_path.display()
                )
            })?;
            ensure_tokenizer(&mut index);
            let metas = index.load_metas().with_context(|| {
                format!(
                    "loading Tantivy metadata for assembled index input {}",
                    input_path.display()
                )
            })?;

            match &mut combined_index_meta {
                Some(combined_meta) => {
                    if metas.schema != combined_meta.schema {
                        return Err(anyhow::anyhow!(
                            "attempted to assemble Tantivy index directories with different schemas"
                        ));
                    }
                    if metas.index_settings != combined_meta.index_settings {
                        return Err(anyhow::anyhow!(
                            "attempted to assemble Tantivy index directories with different index settings"
                        ));
                    }
                    if metas.persisted_custom_extensions
                        != combined_meta.persisted_custom_extensions
                    {
                        return Err(anyhow::anyhow!(
                            "attempted to assemble Tantivy index directories with different persisted custom plugin extensions"
                        ));
                    }
                }
                None => {
                    combined_index_meta = Some(tantivy_crate::IndexMeta {
                        index_settings: metas.index_settings.clone(),
                        persisted_custom_extensions: metas.persisted_custom_extensions.clone(),
                        segments: Vec::new(),
                        schema: metas.schema.clone(),
                        opstamp: 0,
                        payload: None,
                    });
                }
            }

            max_opstamp = max_opstamp.max(metas.opstamp);
            for segment in metas.segments {
                // tantivy 0.27 removed `SegmentMeta::list_files()` (per-segment
                // file sets now depend on the persisted plugin extensions).
                // Every file belonging to a segment is named `<uuid>.<ext>`,
                // so copy the input directory entries whose file name starts
                // with this segment's uuid — the same "copy what exists" set
                // the old enumeration produced.
                let segment_prefix = segment.id().uuid_string();
                for entry in std::fs::read_dir(input_path).with_context(|| {
                    format!(
                        "listing Tantivy index directory for assembly: {}",
                        input_path.display()
                    )
                })? {
                    let entry = entry.with_context(|| {
                        format!(
                            "reading Tantivy index directory entry for assembly: {}",
                            input_path.display()
                        )
                    })?;
                    let file_name = entry.file_name();
                    let Some(name) = file_name.to_str() else {
                        continue;
                    };
                    if !name.starts_with(segment_prefix.as_str()) {
                        continue;
                    }
                    let relative_path = std::path::PathBuf::from(name);
                    let source_path = input_path.join(&relative_path);
                    if !source_path.is_file() {
                        continue;
                    }
                    link_or_copy_searchable_index_file(&source_path, output_path, &relative_path)?;
                    if !managed_paths.insert(relative_path.clone()) {
                        return Err(anyhow::anyhow!(
                            "assembled Tantivy index would contain duplicate segment file path {}",
                            relative_path.display()
                        ));
                    }
                }
                combined_segments.push(segment);
            }
        }

        let mut combined_index_meta = combined_index_meta.ok_or_else(|| {
            anyhow::anyhow!("cannot assemble Tantivy index directories without index metadata")
        })?;
        combined_index_meta.segments = combined_segments;
        combined_index_meta.opstamp = max_opstamp;
        combined_index_meta.payload = Some(format!(
            "Cass assembled {} compatible Tantivy segments from {} input directories",
            combined_index_meta.segments.len(),
            input_paths.len()
        ));

        write_searchable_generation_metadata(
            output_path,
            &combined_index_meta,
            &mut managed_paths,
        )?;
        Ok(())
    }

    pub fn add_messages(
        &mut self,
        conv: &NormalizedConversation,
        messages: &[NormalizedMessage],
    ) -> Result<()> {
        self.add_messages_with_conversation_id(conv, messages, None)
    }

    pub fn add_messages_with_conversation_id(
        &mut self,
        conv: &NormalizedConversation,
        messages: &[NormalizedMessage],
        conversation_id: Option<i64>,
    ) -> Result<()> {
        self.add_messages_with_conversation_id_and_batch_hook(
            conv,
            messages,
            conversation_id,
            |_| Ok(()),
        )
    }

    pub fn add_messages_with_conversation_id_and_batch_hook<F>(
        &mut self,
        conv: &NormalizedConversation,
        messages: &[NormalizedMessage],
        conversation_id: Option<i64>,
        mut on_batch_flushed: F,
    ) -> Result<()>
    where
        F: FnMut(usize) -> Result<()>,
    {
        let context = cass_doc_context(conv, conversation_id);
        let max_messages = tantivy_add_batch_max_messages();
        let max_chars = tantivy_add_batch_max_chars();
        let mut docs: Vec<FsCassDocument> = Vec::new();
        let mut pending_chars = 0usize;

        for msg in messages {
            let Some(doc) = cass_document_for_message(&context, msg) else {
                continue;
            };
            push_cass_document_into_pending(&mut docs, &mut pending_chars, doc);
            if docs.len() >= max_messages || pending_chars >= max_chars {
                let flushed_docs = docs.len();
                self.inner.add_cass_documents(&docs)?;
                on_batch_flushed(flushed_docs)?;
                docs.clear();
                pending_chars = 0;
            }
        }

        if docs.is_empty() {
            Ok(())
        } else {
            let flushed_docs = docs.len();
            self.inner.add_cass_documents(&docs)?;
            on_batch_flushed(flushed_docs)
        }
    }

    /// Packet-driven counterpart to
    /// [`Self::add_messages_with_conversation_id_and_batch_hook`].
    ///
    /// This is the entrypoint the ibuuh.32 migration uses to feed the
    /// lexical sink straight from a normalized [`ConversationPacket`].
    /// Callers that already hold a packet (e.g. the rebuild pipeline,
    /// or the in-tree convenience entrypoints `add_conversation` and
    /// `add_conversation_with_id`) avoid the second normalization pass
    /// the legacy `cass_doc_context` path performed against the raw
    /// `NormalizedConversation`.
    ///
    /// `message_indices` lets incremental callers project a subset of
    /// the packet's messages (e.g. only newly inserted indices) without
    /// rebuilding the packet — when `None`, every message is emitted.
    /// `conversation_id_override` lets callers stamp a canonical id
    /// without mutating the packet identity in place.
    pub fn add_messages_from_packet<F>(
        &mut self,
        packet: &ConversationPacket,
        message_indices: Option<&[usize]>,
        conversation_id_override: Option<i64>,
        mut on_batch_flushed: F,
    ) -> Result<()>
    where
        F: FnMut(usize) -> Result<()>,
    {
        let mut context = cass_doc_context_from_packet(packet);
        if let Some(id) = conversation_id_override {
            context.conversation_id = Some(id);
        }

        let max_messages = tantivy_add_batch_max_messages();
        let max_chars = tantivy_add_batch_max_chars();
        let mut docs: Vec<FsCassDocument> = Vec::new();
        let mut pending_chars = 0usize;

        let messages = &packet.payload.messages;
        let total = messages.len();
        if let Some(indices) = message_indices {
            for &i in indices {
                let Some(msg) = messages.get(i) else {
                    anyhow::bail!(
                        "packet message index {} out of range for packet with {} messages",
                        i,
                        total
                    );
                };
                push_packet_message_into_pending(
                    &mut self.inner,
                    &context,
                    msg,
                    &mut docs,
                    &mut pending_chars,
                    max_messages,
                    max_chars,
                    &mut on_batch_flushed,
                )?;
            }
        } else {
            for msg in messages {
                push_packet_message_into_pending(
                    &mut self.inner,
                    &context,
                    msg,
                    &mut docs,
                    &mut pending_chars,
                    max_messages,
                    max_chars,
                    &mut on_batch_flushed,
                )?;
            }
        }

        if docs.is_empty() {
            Ok(())
        } else {
            let flushed_docs = docs.len();
            self.inner.add_cass_documents(&docs)?;
            on_batch_flushed(flushed_docs)
        }
    }

    /// Reconcile selected canonical messages under their stable identities.
    /// A replacement filtered as noise removes its old live document. Each
    /// bounded engine batch publishes independently; errors propagate and a
    /// retry converges without promising whole-conversation atomicity.
    pub fn reconcile_messages_from_packet(
        &mut self,
        packet: &ConversationPacket,
        message_indices: &[usize],
        conversation_id_override: Option<i64>,
    ) -> Result<()> {
        self.reconcile_packet_messages_with_limits(
            packet,
            message_indices,
            conversation_id_override,
            tantivy_add_batch_max_messages(),
            tantivy_add_batch_max_chars(),
        )
    }

    fn reconcile_packet_messages_with_limits(
        &mut self,
        packet: &ConversationPacket,
        message_indices: &[usize],
        conversation_id_override: Option<i64>,
        max_messages: usize,
        max_chars: usize,
    ) -> Result<()> {
        let messages = &packet.payload.messages;
        // Reject invalid selectors before publishing even the first batch.
        if let Some(index) = message_indices
            .iter()
            .find(|&&index| index >= messages.len())
        {
            anyhow::bail!(
                "packet message index {} out of range for packet with {} messages",
                index,
                messages.len()
            );
        }
        let mut context = cass_doc_context_from_packet(packet);
        if let Some(id) = conversation_id_override {
            context.conversation_id = Some(id);
        }
        let mut docs = Vec::new();
        let mut removals = Vec::new();
        let mut pending_indices = BTreeSet::new();
        let mut pending_bytes = 0usize;
        for &index in message_indices {
            let message = messages
                .get(index)
                .context("validated packet index disappeared")?;
            let msg_idx = message.idx.max(0) as u64;
            // Repeated selectors are valid replay, but one engine batch may
            // not contain a duplicate live identity.
            if pending_indices.contains(&msg_idx) {
                self.flush_packet_revisions(&mut docs, &mut removals)?;
                pending_indices.clear();
                pending_bytes = 0;
            }
            pending_indices.insert(msg_idx);
            match project_packet_message(&context, message) {
                PacketMessageProjection::Document(doc) => {
                    pending_bytes = pending_bytes.saturating_add(doc.content.len());
                    docs.push(doc);
                }
                PacketMessageProjection::Removal(identity) => {
                    pending_bytes = pending_bytes.saturating_add(identity.len());
                    removals.push(identity);
                }
            }
            if pending_indices.len() >= max_messages.max(1) || pending_bytes >= max_chars.max(1) {
                self.flush_packet_revisions(&mut docs, &mut removals)?;
                pending_indices.clear();
                pending_bytes = 0;
            }
        }
        self.flush_packet_revisions(&mut docs, &mut removals)
    }

    fn flush_packet_revisions(
        &mut self,
        docs: &mut Vec<FsCassDocument>,
        removals: &mut Vec<String>,
    ) -> Result<()> {
        self.inner.upsert_cass_documents(docs)?;
        self.inner.delete_cass_document_ids(removals)?;
        docs.clear();
        removals.clear();
        Ok(())
    }

    /// Remove a bounded batch of exact identities whose native representatives
    /// the caller has verified against this writer's committed snapshot.
    /// Quill re-resolves each identity and tombstones that one physical row;
    /// native ambiguity errors propagate instead of authorizing broad deletion.
    pub(crate) fn delete_witnessed_document_ids(&mut self, identities: &[String]) -> Result<usize> {
        self.inner.delete_committed_cass_document_ids(identities)
    }

    /// Total live documents in the published snapshot.
    pub fn doc_count(&self) -> Result<u64> {
        self.inner.doc_count()
    }

    /// What [`Self::reconcile_messages_from_packet`] would write for each
    /// packet message, in packet order, without writing anything.
    #[must_use]
    pub(crate) fn project_packet_messages(
        packet: &ConversationPacket,
        conversation_id_override: Option<i64>,
    ) -> Vec<PacketMessageProjection> {
        let mut context = cass_doc_context_from_packet(packet);
        if let Some(id) = conversation_id_override {
            context.conversation_id = Some(id);
        }
        packet
            .payload
            .messages
            .iter()
            .map(|message| project_packet_message(&context, message))
            .collect()
    }

    /// Build every lexical document for one packet without writing anything.
    ///
    /// The projection and noise filter are identical to
    /// [`Self::add_messages_from_packet`]; callers that need identity-stable
    /// writes (qhiv2 targeted reconcile) feed the result to
    /// [`Self::upsert_prebuilt_documents_slice`].
    #[must_use]
    pub fn build_packet_documents(
        packet: &ConversationPacket,
        conversation_id_override: Option<i64>,
    ) -> Vec<FsCassDocument> {
        let mut context = cass_doc_context_from_packet(packet);
        if let Some(id) = conversation_id_override {
            context.conversation_id = Some(id);
        }
        packet
            .payload
            .messages
            .iter()
            .filter_map(|msg| cass_document_for_packet_message(&context, msg))
            .collect()
    }

    /// Upsert prebuilt documents in bounded batches under their stable
    /// identities (see `QuillCassIndex::upsert_cass_documents`); a retry of
    /// the same set converges to exactly one live document per identity
    /// instead of appending duplicates.
    pub fn upsert_prebuilt_documents_slice(
        &mut self,
        documents: &[FsCassDocument],
    ) -> Result<usize> {
        let max_messages = tantivy_prebuilt_add_batch_max_messages();
        let max_chars = tantivy_add_batch_max_chars();
        let mut upserted_docs = 0usize;
        let mut batch_start = 0usize;
        let mut pending_chars = 0usize;

        for (idx, doc) in documents.iter().enumerate() {
            pending_chars = pending_chars.saturating_add(doc.content.len());
            let batch_len = idx + 1 - batch_start;
            if batch_len >= max_messages || pending_chars >= max_chars {
                let batch_end = idx + 1;
                upserted_docs = upserted_docs.saturating_add(batch_end - batch_start);
                let Some(batch) = documents.get(batch_start..batch_end) else {
                    anyhow::bail!(
                        "invalid Tantivy upsert document batch range {}..{} for {} documents",
                        batch_start,
                        batch_end,
                        documents.len()
                    );
                };
                self.inner.upsert_cass_documents(batch)?;
                batch_start = batch_end;
                pending_chars = 0;
            }
        }

        if batch_start < documents.len() {
            upserted_docs = upserted_docs.saturating_add(documents.len() - batch_start);
            let Some(batch) = documents.get(batch_start..) else {
                anyhow::bail!(
                    "invalid Tantivy upsert document tail range {}.. for {} documents",
                    batch_start,
                    documents.len()
                );
            };
            self.inner.upsert_cass_documents(batch)?;
        }
        Ok(upserted_docs)
    }

    pub fn add_prebuilt_documents_slice(&mut self, documents: &[FsCassDocument]) -> Result<usize> {
        let max_messages = tantivy_prebuilt_add_batch_max_messages();
        let max_chars = tantivy_add_batch_max_chars();
        let mut indexed_docs = 0usize;
        let mut batch_start = 0usize;
        let mut pending_chars = 0usize;

        for (idx, doc) in documents.iter().enumerate() {
            pending_chars = pending_chars.saturating_add(doc.content.len());
            let batch_len = idx + 1 - batch_start;
            if batch_len >= max_messages || pending_chars >= max_chars {
                let batch_end = idx + 1;
                indexed_docs = indexed_docs.saturating_add(batch_end - batch_start);
                let Some(batch) = documents.get(batch_start..batch_end) else {
                    anyhow::bail!(
                        "invalid Tantivy prebuilt document batch range {}..{} for {} documents",
                        batch_start,
                        batch_end,
                        documents.len()
                    );
                };
                self.inner.add_cass_documents(batch)?;
                batch_start = batch_end;
                pending_chars = 0;
            }
        }

        if batch_start < documents.len() {
            indexed_docs = indexed_docs.saturating_add(documents.len() - batch_start);
            let Some(batch) = documents.get(batch_start..) else {
                anyhow::bail!(
                    "invalid Tantivy prebuilt document tail range {}.. for {} documents",
                    batch_start,
                    documents.len()
                );
            };
            self.inner.add_cass_documents(batch)?;
        }

        Ok(indexed_docs)
    }

    /// #440: arm the identity-idempotent resume path. The next `docs`
    /// documents handed to [`Self::add_prebuilt_document_refs_slice`] are
    /// upserted instead of added, so a resumed rebuild whose published
    /// authority already holds them converges to exactly one live document
    /// per identity instead of being refused as a duplicate.
    pub fn arm_resume_reconcile(&mut self, docs: usize) {
        self.resume_reconcile_docs_remaining = docs;
    }

    /// Documents still owed to the upsert path by [`Self::arm_resume_reconcile`].
    #[must_use]
    pub fn resume_reconcile_docs_remaining(&self) -> usize {
        self.resume_reconcile_docs_remaining
    }

    /// Upsert prebuilt borrowed documents in bounded batches under their
    /// stable identities (see [`Self::upsert_prebuilt_documents_slice`]).
    pub fn upsert_prebuilt_document_refs_slice<'a>(
        &mut self,
        documents: &[FsCassDocumentRef<'a>],
    ) -> Result<usize> {
        let max_messages = tantivy_prebuilt_add_batch_max_messages();
        let max_chars = tantivy_add_batch_max_chars();
        let mut upserted_docs = 0usize;
        let mut batch_start = 0usize;
        let mut pending_chars = 0usize;

        for (idx, doc) in documents.iter().enumerate() {
            pending_chars = pending_chars.saturating_add(doc.content.len());
            let batch_len = idx + 1 - batch_start;
            if batch_len >= max_messages || pending_chars >= max_chars {
                let batch_end = idx + 1;
                upserted_docs = upserted_docs.saturating_add(batch_end - batch_start);
                let Some(batch) = documents.get(batch_start..batch_end) else {
                    anyhow::bail!(
                        "invalid Tantivy upsert document ref batch range {}..{} for {} documents",
                        batch_start,
                        batch_end,
                        documents.len()
                    );
                };
                self.inner.upsert_cass_document_refs(batch)?;
                batch_start = batch_end;
                pending_chars = 0;
            }
        }

        if batch_start < documents.len() {
            upserted_docs = upserted_docs.saturating_add(documents.len() - batch_start);
            let Some(batch) = documents.get(batch_start..) else {
                anyhow::bail!(
                    "invalid Tantivy upsert document ref tail range {}.. for {} documents",
                    batch_start,
                    documents.len()
                );
            };
            self.inner.upsert_cass_document_refs(batch)?;
        }
        Ok(upserted_docs)
    }

    pub fn add_prebuilt_document_refs_slice<'a>(
        &mut self,
        documents: &[FsCassDocumentRef<'a>],
    ) -> Result<usize> {
        // #440: a resumed rebuild owes its leading documents to the upsert
        // path (see `arm_resume_reconcile`). Split the slice at the owed
        // boundary so the reconcile window is exact rather than "this whole
        // batch", then fall through to the ordinary add for the remainder.
        if self.resume_reconcile_docs_remaining > 0 {
            let owed = self.resume_reconcile_docs_remaining.min(documents.len());
            let (reconcile, rest) = documents.split_at(owed);
            let upserted = self.upsert_prebuilt_document_refs_slice(reconcile)?;
            self.resume_reconcile_docs_remaining -= owed;
            if rest.is_empty() {
                return Ok(upserted);
            }
            return Ok(upserted.saturating_add(self.add_prebuilt_document_refs_slice(rest)?));
        }
        let max_messages = tantivy_prebuilt_add_batch_max_messages();
        let max_chars = tantivy_add_batch_max_chars();
        let mut indexed_docs = 0usize;
        let mut batch_start = 0usize;
        let mut pending_chars = 0usize;

        for (idx, doc) in documents.iter().enumerate() {
            pending_chars = pending_chars.saturating_add(doc.content.len());
            let batch_len = idx + 1 - batch_start;
            if batch_len >= max_messages || pending_chars >= max_chars {
                let batch_end = idx + 1;
                indexed_docs = indexed_docs.saturating_add(batch_end - batch_start);
                let Some(batch) = documents.get(batch_start..batch_end) else {
                    anyhow::bail!(
                        "invalid Tantivy prebuilt document ref batch range {}..{} for {} documents",
                        batch_start,
                        batch_end,
                        documents.len()
                    );
                };
                self.inner.add_cass_document_refs(batch)?;
                batch_start = batch_end;
                pending_chars = 0;
            }
        }

        if batch_start < documents.len() {
            indexed_docs = indexed_docs.saturating_add(documents.len() - batch_start);
            let Some(batch) = documents.get(batch_start..) else {
                anyhow::bail!(
                    "invalid Tantivy prebuilt document ref tail range {}.. for {} documents",
                    batch_start,
                    documents.len()
                );
            };
            self.inner.add_cass_document_refs(batch)?;
        }

        Ok(indexed_docs)
    }

    pub fn add_prebuilt_documents<I>(&mut self, documents: I) -> Result<usize>
    where
        I: IntoIterator<Item = FsCassDocument>,
    {
        let max_messages = tantivy_prebuilt_add_batch_max_messages();
        let max_chars = tantivy_add_batch_max_chars();
        let mut docs = Vec::new();
        let mut pending_chars = 0usize;
        let mut indexed_docs = 0usize;

        for doc in documents {
            pending_chars = pending_chars.saturating_add(doc.content.len());
            docs.push(doc);
            if docs.len() >= max_messages || pending_chars >= max_chars {
                indexed_docs = indexed_docs.saturating_add(docs.len());
                self.inner.add_cass_documents(&docs)?;
                docs.clear();
                pending_chars = 0;
            }
        }

        if !docs.is_empty() {
            indexed_docs = indexed_docs.saturating_add(docs.len());
            self.inner.add_cass_documents(&docs)?;
        }

        Ok(indexed_docs)
    }

    pub fn add_conversations_with_ids<'a, I>(&mut self, conversations: I) -> Result<usize>
    where
        I: IntoIterator<Item = (&'a NormalizedConversation, Option<i64>)>,
    {
        let max_messages = tantivy_add_batch_max_messages();
        let max_chars = tantivy_add_batch_max_chars();
        let mut docs: Vec<FsCassDocument> = Vec::new();
        let mut pending_chars = 0usize;
        let mut indexed_docs = 0usize;

        for (conv, conversation_id) in conversations {
            let context = cass_doc_context(conv, conversation_id);
            for msg in &conv.messages {
                let Some(doc) = cass_document_for_message(&context, msg) else {
                    continue;
                };
                push_cass_document_into_pending(&mut docs, &mut pending_chars, doc);
                if docs.len() >= max_messages || pending_chars >= max_chars {
                    indexed_docs = indexed_docs.saturating_add(docs.len());
                    self.inner.add_cass_documents(&docs)?;
                    docs.clear();
                    pending_chars = 0;
                }
            }
        }

        if !docs.is_empty() {
            indexed_docs = indexed_docs.saturating_add(docs.len());
            self.inner.add_cass_documents(&docs)?;
        }

        Ok(indexed_docs)
    }
}

pub fn build_schema() -> Schema {
    fs_build_schema()
}

/// Field handles for the compiled CASS schema.
///
/// Quill field ordinals are pinned by `CASS_SEMANTIC_SCHEMA`, so this no longer
/// reads a runtime schema. The parameter is retained so callers keep their
/// shape across the engine swap.
pub fn fields_from_schema(schema: &Schema) -> Result<Fields> {
    let _ = schema;
    Ok(cass_field_handles())
}

pub fn expected_index_dir(base: &Path) -> std::path::PathBuf {
    base.join("index").join(CASS_SCHEMA_VERSION)
}

pub fn index_dir(base: &Path) -> Result<std::path::PathBuf> {
    Ok(fs_index_dir(base)?)
}

pub fn ensure_tokenizer(index: &mut Index) {
    fs_ensure_tokenizer(index);
}

fn ensure_empty_merge_output_directory(output_path: &Path) -> Result<()> {
    match fs::metadata(output_path) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Err(anyhow::anyhow!(
                    "merged Tantivy output path is not a directory: {}",
                    output_path.display()
                ));
            }
            let mut entries = fs::read_dir(output_path).with_context(|| {
                format!(
                    "reading merged Tantivy output directory before merge: {}",
                    output_path.display()
                )
            })?;
            if entries.next().transpose()?.is_some() {
                return Err(anyhow::anyhow!(
                    "merged Tantivy output directory must be empty before merge: {}",
                    output_path.display()
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(output_path).with_context(|| {
                format!(
                    "creating merged Tantivy output directory before merge: {}",
                    output_path.display()
                )
            })?;
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "checking merged Tantivy output directory before merge: {}",
                    output_path.display()
                )
            });
        }
    }
    Ok(())
}

fn link_or_copy_searchable_index_file(
    source_path: &Path,
    output_path: &Path,
    relative_path: &Path,
) -> Result<()> {
    let destination_path = output_path.join(relative_path);
    if destination_path.exists() {
        return Err(anyhow::anyhow!(
            "assembled Tantivy output path already exists: {}",
            destination_path.display()
        ));
    }

    match fs::hard_link(source_path, &destination_path) {
        Ok(()) => Ok(()),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::CrossesDevices
                    | std::io::ErrorKind::Unsupported
            ) =>
        {
            fs::copy(source_path, &destination_path).with_context(|| {
                format!(
                    "copying Tantivy segment file into assembled generation {} -> {}",
                    source_path.display(),
                    destination_path.display()
                )
            })?;
            Ok(())
        }
        Err(err) => Err(err).with_context(|| {
            format!(
                "hard-linking Tantivy segment file into assembled generation {} -> {}",
                source_path.display(),
                destination_path.display()
            )
        }),
    }
}

fn write_searchable_generation_metadata(
    output_path: &Path,
    index_meta: &tantivy_crate::IndexMeta,
    managed_paths: &mut BTreeSet<std::path::PathBuf>,
) -> Result<()> {
    let meta_path = output_path.join("meta.json");
    fs::write(
        &meta_path,
        serde_json::to_vec_pretty(index_meta).context("serializing assembled Tantivy meta.json")?,
    )
    .with_context(|| {
        format!(
            "writing assembled Tantivy meta.json for {}",
            output_path.display()
        )
    })?;
    managed_paths.insert(std::path::PathBuf::from("meta.json"));
    fs::write(
        output_path.join(".managed.json"),
        serde_json::to_vec(managed_paths).context("serializing assembled Tantivy managed paths")?,
    )
    .with_context(|| {
        format!(
            "writing assembled Tantivy managed file manifest for {}",
            output_path.display()
        )
    })?;
    fs::write(
        output_path.join("schema_hash.json"),
        format!("{{\"schema_hash\":\"{CASS_SCHEMA_HASH}\"}}"),
    )
    .with_context(|| {
        format!(
            "writing cass schema hash metadata for assembled Tantivy index {}",
            output_path.display()
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::{NormalizedConversation, NormalizedMessage};
    use serde_json::Value;
    use std::path::PathBuf;
    use tempfile::TempDir;

    #[test]
    fn open_or_create_roundtrip() {
        let dir = TempDir::new().expect("temp dir");
        let idx = TantivyIndex::open_or_create(dir.path()).expect("create index");
        let reader = idx.reader().expect("reader");
        assert_eq!(reader.doc_count().expect("doc count"), 0);
    }

    #[test]
    fn gh586_live_write_admission_allows_fresh_and_current_indexes_without_opening() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("index");
        admit_live_lexical_index_write(&path).expect("absent path is fresh");
        assert!(!path.exists(), "admission must not create the index");
        fs::create_dir(&path).expect("empty directory");
        admit_live_lexical_index_write(&path).expect("empty directory is fresh");

        let index = TantivyIndex::open_or_create(&path).expect("create current index");
        drop(index);
        let manifest = fs::read(path.join("MANIFEST")).expect("native manifest");
        let opens = crate::search::quill_bridge::reader_open_count();
        admit_live_lexical_index_write(&path).expect("current schema is admitted");
        assert_eq!(crate::search::quill_bridge::reader_open_count(), opens);
        assert_eq!(fs::read(path.join("MANIFEST")).unwrap(), manifest);
    }

    #[test]
    fn gh586_live_write_admission_preserves_stale_invalid_and_markerless_indexes() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("index");
        {
            let mut index = TantivyIndex::open_or_create(&path).expect("create index");
            index
                .add_messages_from_packet(&gh423_lexical_packet(2), None, Some(7), |_| Ok(()))
                .expect("add messages");
            index.commit().expect("commit");
        }
        let manifest = fs::read(path.join("MANIFEST")).expect("native manifest");
        let snapshot = open_validated_lexical_snapshot(&path).expect("published index");
        let segment_path = snapshot.segments()[0].path().to_path_buf();
        let segment = fs::read(&segment_path).expect("native segment");
        drop(snapshot);
        let checkpoint = path.join(".lexical-rebuild-state.json");
        fs::write(&checkpoint, b"retained rebuild checkpoint").expect("checkpoint");
        let schema_path = path.join("schema_hash.json");
        for schema in [
            br#"{"schema_hash":"quill-fslx-schema-v9-hyphen-cjk-bigrams-bounded-content-prefix-preview-stored-content-external"}"#.as_slice(),
            b"{".as_slice(),
            b"{}".as_slice(),
        ] {
            fs::write(&schema_path, schema).expect("old or invalid schema marker");
            let error = admit_live_lexical_index_write(&path).expect_err("repair required");
            assert!(error.to_string().contains("cass index --full --json"));
            assert_eq!(fs::read(&schema_path).unwrap(), schema);
            assert_eq!(fs::read(path.join("MANIFEST")).unwrap(), manifest);
            assert_eq!(fs::read(&segment_path).unwrap(), segment);
            assert_eq!(fs::read(&checkpoint).unwrap(), b"retained rebuild checkpoint");
        }

        fs::rename(&schema_path, dir.path().join("saved-schema.json")).expect("park marker");
        let error = admit_live_lexical_index_write(&path).expect_err("not a fresh index");
        assert!(format!("{error:#}").contains("nonempty index directory"));
        assert!(!schema_path.exists());
        assert_eq!(fs::read(path.join("MANIFEST")).unwrap(), manifest);
        assert_eq!(fs::read(&segment_path).unwrap(), segment);
        assert_eq!(
            fs::read(&checkpoint).unwrap(),
            b"retained rebuild checkpoint"
        );

        for name in ["MANIFEST.prev", "active.wal", ".lexical-rebuild-state.json"] {
            let recovery = dir.path().join(name.replace('.', "-"));
            fs::create_dir(&recovery).expect("recovery directory");
            let artifact = recovery.join(name);
            fs::write(&artifact, b"retained recovery evidence").expect("recovery artifact");
            assert!(admit_live_lexical_index_write(&recovery).is_err(), "{name}");
            assert_eq!(fs::read(artifact).unwrap(), b"retained recovery evidence");
        }
    }

    #[test]
    fn schema_hash_matches_current_hash() {
        assert!(schema_hash_matches(SCHEMA_HASH));
        assert!(!schema_hash_matches("invalid"));
    }

    #[test]
    fn default_tantivy_writer_cap_scales_with_memory() -> Result<(), &'static str> {
        const GIB: u64 = 1024 * 1024 * 1024;

        require_default_tantivy_writer_cap(None, 26, "unknown memory uses ceiling")?;
        require_default_tantivy_writer_cap(Some(8 * GIB), 1, "8 GiB caps at one thread")?;
        require_default_tantivy_writer_cap(Some(24 * GIB), 2, "24 GiB caps at two threads")?;
        require_default_tantivy_writer_cap(Some(64 * GIB), 6, "64 GiB allows six threads")?;
        require_default_tantivy_writer_cap(Some(512 * GIB), 26, "512 GiB reaches ceiling")?;
        Ok(())
    }

    #[test]
    fn default_tantivy_writer_cap_accounts_for_actual_concurrent_writers() {
        const GIB: u64 = 1024 * 1024 * 1024;

        assert_eq!(
            default_tantivy_max_writer_threads_for_memory_bytes_and_concurrent_writers(
                Some(24 * GIB),
                8,
            ),
            2
        );
        assert_eq!(
            default_tantivy_max_writer_threads_for_memory_bytes_and_concurrent_writers(
                Some(24 * GIB),
                2,
            ),
            9
        );
        assert_eq!(
            default_tantivy_max_writer_threads_for_memory_bytes_and_concurrent_writers(
                Some(24 * GIB),
                0,
            ),
            19
        );
    }

    fn require_default_tantivy_writer_cap(
        memory_bytes: Option<u64>,
        expected: usize,
        label: &'static str,
    ) -> Result<(), &'static str> {
        if default_tantivy_max_writer_threads_for_memory_bytes(memory_bytes) == expected {
            return Ok(());
        }
        Err(label)
    }

    #[test]
    fn generate_edge_ngrams_prefixes() {
        let out = frankensearch::lexical_tantivy::cass_generate_edge_ngrams("hello world");
        assert!(out.contains("he"));
        assert!(out.contains("world"));
    }

    #[test]
    fn build_preview_truncates_with_ellipsis() {
        let preview =
            frankensearch::lexical_tantivy::cass_build_preview("abcdefghijklmnopqrstuvwxyz", 10);
        assert_eq!(preview, "abcdefghij…");
    }

    #[test]
    fn merge_status_api_is_exposed() {
        let dir = TempDir::new().expect("temp dir");
        let index = TantivyIndex::open_or_create(dir.path()).expect("create");
        let status = index.merge_status().expect("merge status");
        assert_eq!(status.merge_threshold, 4);
    }

    #[test]
    fn searchable_index_summary_uses_meta_file_without_opening_index() {
        let dir = TempDir::new().expect("temp dir");
        fs::write(
            dir.path().join("meta.json"),
            serde_json::to_vec(&serde_json::json!({
                "segments": [
                    {"segment_id": "a", "max_doc": 3, "deletes": null},
                    {"segment_id": "b", "max_doc": 5}
                ]
            }))
            .expect("serialize meta"),
        )
        .expect("write meta");

        assert_eq!(
            searchable_index_summary(dir.path())
                .expect("summary")
                .expect("index exists"),
            SearchableIndexSummary {
                docs: 8,
                segments: 2
            }
        );
    }

    #[test]
    fn searchable_index_summary_meta_fast_path_declines_deleted_segments() {
        let dir = TempDir::new().expect("temp dir");
        fs::write(
            dir.path().join("meta.json"),
            serde_json::to_vec(&serde_json::json!({
                "segments": [
                    {"segment_id": "a", "max_doc": 3, "deletes": {"opstamp": 1}}
                ]
            }))
            .expect("serialize meta"),
        )
        .expect("write meta");

        assert_eq!(
            searchable_index_summary_from_tantivy_meta(dir.path()).expect("summary"),
            None
        );
    }

    #[test]
    fn merge_status_should_merge_logic() {
        let status = MergeStatus {
            segment_count: 5,
            last_merge_ts: 0,
            ms_since_last_merge: -1,
            merge_threshold: 4,
            cooldown_ms: 300_000,
        };
        assert!(status.should_merge());
    }

    fn gh423_lexical_packet(count: usize) -> ConversationPacket {
        let conv = NormalizedConversation {
            agent_slug: "codebuff".into(),
            external_id: Some("shared-lineage-chat".into()),
            title: Some("Shared lineage".into()),
            workspace: Some(PathBuf::from("/work/project")),
            source_path: PathBuf::from("/shared/manicode/chat-messages.json"),
            started_at: Some(1_700_000_000_000),
            ended_at: Some(1_700_000_000_000),
            metadata: serde_json::json!({"cass":{"origin":{"source_id":"remote-source","kind":"ssh","host":"remote-host"}}}),
            messages: (0..count)
                .map(|position| NormalizedMessage {
                    idx: i64::try_from(position).unwrap() * 3 + 5,
                    role: "assistant".into(),
                    author: None,
                    created_at: Some(1_700_000_000_000),
                    content: format!("oldrevision marker{position}"),
                    extra: Value::Null,
                    snippets: Vec::new(),
                    invocations: Vec::new(),
                })
                .collect(),
        };
        ConversationPacket::from_normalized_conversation(
            &conv,
            ConversationPacketProvenance::local(),
        )
    }

    /// The indexer preflight asked for the summary, then validated the
    /// contract: two opens, and each Quill open hashes every live segment.
    #[test]
    fn validated_summary_takes_its_counts_from_one_index_open() {
        let dir = TempDir::new().expect("temp dir");
        {
            let mut index = TantivyIndex::open_or_create(dir.path()).expect("create");
            index
                .add_messages_from_packet(&gh423_lexical_packet(3), None, Some(7), |_| Ok(()))
                .expect("add messages");
            index.commit().expect("commit");
        }
        let opens = crate::search::quill_bridge::reader_open_count();
        let summary = searchable_index_summary(dir.path())
            .expect("summary")
            .expect("summary present");
        validate_searchable_index_contract(dir.path()).expect("contract");
        assert_eq!(crate::search::quill_bridge::reader_open_count() - opens, 2);

        let opens = crate::search::quill_bridge::reader_open_count();
        let validated = validated_searchable_index_summary(dir.path()).expect("validated");
        assert_eq!(crate::search::quill_bridge::reader_open_count() - opens, 1);
        assert_eq!(
            (validated.docs, validated.segments),
            (summary.docs, summary.segments)
        );
        assert_eq!(validated.docs, 3);

        let empty = TempDir::new().expect("temp dir");
        assert!(
            validated_searchable_index_summary(empty.path()).is_err(),
            "a directory without an index fails validation"
        );
    }

    #[test]
    fn gh558_validated_snapshot_checks_schema_and_segment_bytes() {
        let dir = TempDir::new().expect("temp dir");
        {
            let mut index = TantivyIndex::open_or_create(dir.path()).expect("create");
            index
                .add_messages_from_packet(&gh423_lexical_packet(3), None, Some(7), |_| Ok(()))
                .expect("add messages");
            index.commit().expect("commit");
        }
        let opens = crate::search::quill_bridge::reader_open_count();
        let snapshot = open_validated_lexical_snapshot(dir.path()).expect("admit snapshot");
        assert_eq!(crate::search::quill_bridge::reader_open_count() - opens, 1);
        assert_eq!(snapshot.doc_count(), 3);
        let segment_path = snapshot.segments()[0].path().to_path_buf();
        drop(snapshot);

        let schema_path = dir.path().join("schema_hash.json");
        let schema = fs::read(&schema_path).expect("read schema");
        fs::write(&schema_path, br#"{"schema_hash":"wrong-schema"}"#).expect("change schema");
        let opens = crate::search::quill_bridge::reader_open_count();
        assert!(open_validated_lexical_snapshot(dir.path()).is_err());
        assert_eq!(crate::search::quill_bridge::reader_open_count(), opens);
        fs::write(&schema_path, schema).expect("restore schema");

        // Matching sidecar and MANIFEST bytes are not a substitute for native
        // admission: a subsequent call must still authenticate segment bytes.
        let mut bytes = fs::read(&segment_path).expect("read segment");
        bytes[0] ^= 0xff;
        fs::write(&segment_path, bytes).expect("corrupt segment without changing its size");
        let opens = crate::search::quill_bridge::reader_open_count();
        assert!(open_validated_lexical_snapshot(dir.path()).is_err());
        assert_eq!(crate::search::quill_bridge::reader_open_count() - opens, 1);
    }

    fn gh423_lexical_hits(index: &TantivyIndex, term: &str) -> BTreeSet<String> {
        let reader = index.reader().unwrap();
        let parser = frankensearch::quill::query::CassQueryParser::new(
            frankensearch::quill::schema::CASS_SEMANTIC_SCHEMA,
        )
        .unwrap();
        let query = parser.parse(
            term,
            &frankensearch::quill::query::CassQueryFilters::default(),
        );
        let page =
            crate::search::quill_bridge::search_paginated(&reader, &query.query, 128, 0, true)
                .unwrap();
        let hits: BTreeSet<_> = page
            .hits
            .iter()
            .map(|hit| hit.document_id.clone())
            .collect();
        assert_eq!(
            hits.len(),
            page.hits.len(),
            "each stable identity is live exactly once"
        );
        assert_eq!(page.total_count, Some(hits.len()));
        hits
    }

    fn gh423_lexical_identity(
        packet: &ConversationPacket,
        position: usize,
        conversation_id: i64,
    ) -> String {
        let context = cass_doc_context_from_packet(packet);
        cass_document_identity(
            &context.source_id,
            frankensearch::quill::cass::CassConversationKey {
                source_path: &context.source_path,
                id: Some(conversation_id),
            },
            packet.payload.messages[position].idx.max(0) as u64,
        )
    }

    #[test]
    fn gh423_lexical_revisions_replace_all_32_and_preserve_untouched_across_batches() {
        let dir = TempDir::new().unwrap();
        let mut index = TantivyIndex::open_or_create(dir.path()).unwrap();
        let mut packet = gh423_lexical_packet(33);
        index
            .add_messages_from_packet(&packet, None, Some(77), |_| Ok(()))
            .unwrap();
        index.commit().unwrap();
        assert_eq!(index.doc_count().unwrap(), 33);
        let indices: Vec<usize> = (0..32).collect();
        let expected: BTreeSet<String> = indices
            .iter()
            .map(|&idx| gh423_lexical_identity(&packet, idx, 77))
            .collect();
        let untouched = gh423_lexical_identity(&packet, 32, 77);
        for &position in &indices {
            packet.payload.messages[position].content =
                format!("newrevision completed response marker{position}");
        }
        // Run the production batching body with small limits to cross both
        // document and content thresholds without a giant fixture or env race.
        index
            .reconcile_packet_messages_with_limits(&packet, &indices, Some(77), 7, 80)
            .unwrap();
        index.commit().unwrap();
        assert_eq!(index.doc_count().unwrap(), 33);
        assert_eq!(gh423_lexical_hits(&index, "newrevision"), expected);
        assert_eq!(
            gh423_lexical_hits(&index, "oldrevision"),
            BTreeSet::from([untouched.clone()])
        );
        let mut repeated_selectors = indices.clone();
        repeated_selectors.push(0);
        index
            .reconcile_messages_from_packet(&packet, &repeated_selectors, Some(77))
            .unwrap();
        index.commit().unwrap();
        assert_eq!(index.doc_count().unwrap(), 33);
        assert_eq!(gh423_lexical_hits(&index, "newrevision"), expected);
        for &position in &indices {
            packet.payload.messages[position].content.clear();
        }
        index
            .reconcile_packet_messages_with_limits(&packet, &indices, Some(77), 7, 80)
            .unwrap();
        assert_eq!(index.doc_count().unwrap(), 1);
        assert_eq!(
            gh423_lexical_hits(&index, "oldrevision"),
            BTreeSet::from([untouched])
        );
        assert!(gh423_lexical_hits(&index, "newrevision").is_empty());
        index
            .reconcile_messages_from_packet(&packet, &indices, Some(77))
            .unwrap();
        assert_eq!(
            index.doc_count().unwrap(),
            1,
            "repeated removals are idempotent"
        );
    }

    #[test]
    fn gh423_lexical_noise_removal_commits_pending_work_and_preserves_sibling_identity() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let dir = TempDir::new().unwrap();
        let mut index = TantivyIndex::open_or_create(dir.path()).unwrap();
        let ticks = Arc::new(AtomicUsize::new(0));
        let heartbeat = Arc::clone(&ticks);
        index.set_heartbeat(Some(Arc::new(move || {
            heartbeat.fetch_add(1, Ordering::Relaxed);
        })));
        let mut packet = gh423_lexical_packet(3);
        index
            .add_messages_from_packet(&packet, None, Some(77), |_| Ok(()))
            .unwrap();
        index
            .add_messages_from_packet(&packet, None, Some(88), |_| Ok(()))
            .unwrap();
        index.commit().unwrap();
        let mut pending = gh423_lexical_packet(1);
        pending.payload.identity.source_path = "/pending/chat-messages.json".into();
        pending.payload.messages[0].content = "pendingneedle survives removal".into();
        index
            .add_messages_from_packet(&pending, None, Some(99), |_| Ok(()))
            .unwrap();
        assert_eq!(
            index.doc_count().unwrap(),
            6,
            "plain addition is still pending"
        );
        let before_ticks = ticks.load(Ordering::Relaxed);
        packet.payload.messages[0].content = "   \n\t".into();
        packet.payload.messages[1].content = "OK".into();
        index
            .reconcile_messages_from_packet(&packet, &[0, 1], Some(77))
            .unwrap();
        assert!(
            ticks.load(Ordering::Relaxed) >= before_ticks + 2,
            "commit and removal both tick liveness"
        );
        assert_eq!(index.doc_count().unwrap(), 5);
        let mut survivors: BTreeSet<String> = (0..3)
            .map(|position| gh423_lexical_identity(&packet, position, 88))
            .collect();
        survivors.insert(gh423_lexical_identity(&packet, 2, 77));
        assert_eq!(gh423_lexical_hits(&index, "oldrevision"), survivors);
        assert_eq!(
            gh423_lexical_hits(&index, "pendingneedle"),
            BTreeSet::from([gh423_lexical_identity(&pending, 0, 99)])
        );
        index
            .reconcile_messages_from_packet(&packet, &[0, 1], Some(77))
            .unwrap();
        assert_eq!(index.doc_count().unwrap(), 5);
        index.set_heartbeat(None);
    }

    #[test]
    fn gh423_lexical_out_of_range_selector_refuses_before_any_publication() {
        let dir = TempDir::new().unwrap();
        let mut index = TantivyIndex::open_or_create(dir.path()).unwrap();
        let mut packet = gh423_lexical_packet(2);
        index
            .add_messages_from_packet(&packet, None, Some(77), |_| Ok(()))
            .unwrap();
        index.commit().unwrap();
        let before = gh423_lexical_hits(&index, "oldrevision");
        packet.payload.messages[0].content = "newrevision must not publish".into();
        let error = index
            .reconcile_messages_from_packet(&packet, &[0, 2], Some(77))
            .unwrap_err();
        assert!(error.to_string().contains("out of range"));
        assert_eq!(index.doc_count().unwrap(), 2);
        assert_eq!(gh423_lexical_hits(&index, "oldrevision"), before);
        assert!(gh423_lexical_hits(&index, "newrevision").is_empty());
        index
            .reconcile_messages_from_packet(&packet, &[], Some(77))
            .unwrap();
        assert_eq!(index.doc_count().unwrap(), 2);
    }

    /// #440: an armed resume reconcile routes exactly the owed leading
    /// documents through the upsert path and plain-adds the rest, so a replay
    /// over a published prefix converges without a duplicate-identity refusal
    /// and without paying identity probes for the whole remainder.
    #[test]
    fn armed_resume_reconcile_upserts_only_the_owed_prefix() {
        let dir = TempDir::new().expect("tempdir");
        let mut index = TantivyIndex::open_or_create(dir.path()).expect("open");
        let doc = |msg_idx: u64, content: &str| FsCassDocument {
            agent: "claude".to_owned(),
            workspace: Some("cass".to_owned()),
            workspace_original: Some("cass".to_owned()),
            source_path: "/transcripts/resume.jsonl".to_owned(),
            msg_idx,
            created_at: Some(1_700_000_000),
            title: Some("resume".to_owned()),
            content: content.to_owned(),
            source_id: "local".to_owned(),
            origin_kind: "local".to_owned(),
            origin_host: None,
            conversation_id: Some(7),
        };
        // The "published before the interruption" prefix.
        let published = [doc(0, "alpha published"), doc(1, "beta published")];
        let refs: Vec<FsCassDocumentRef<'_>> =
            published.iter().map(FsCassDocument::as_ref).collect();
        index
            .add_prebuilt_document_refs_slice(&refs)
            .expect("publish prefix");
        index.commit().expect("commit prefix");
        assert_eq!(index.doc_count().expect("doc count"), 2);

        // The replay from the stale cursor re-sends the prefix plus new docs.
        let replay = [
            doc(0, "alpha published"),
            doc(1, "beta published"),
            doc(2, "gamma new"),
            doc(3, "delta new"),
        ];
        let refs: Vec<FsCassDocumentRef<'_>> = replay.iter().map(FsCassDocument::as_ref).collect();
        index.arm_resume_reconcile(2);
        assert_eq!(index.resume_reconcile_docs_remaining(), 2);
        let written = index
            .add_prebuilt_document_refs_slice(&refs)
            .expect("replay converges through the reconcile window");
        assert_eq!(written, 4);
        assert_eq!(
            index.resume_reconcile_docs_remaining(),
            0,
            "the owed prefix is consumed exactly once"
        );
        index.commit().expect("commit replay");
        assert_eq!(index.doc_count().expect("doc count"), 4);

        // With the window consumed, a further duplicate is refused again —
        // the reconcile is a bounded window, not a permanent mode switch.
        let dup = [doc(2, "gamma new")];
        let refs: Vec<FsCassDocumentRef<'_>> = dup.iter().map(FsCassDocument::as_ref).collect();
        let refused = index.add_prebuilt_document_refs_slice(&refs);
        assert!(
            refused
                .as_ref()
                .is_err_and(|error| error.to_string().contains("duplicate live document id")),
            "expected the duplicate refusal after the window closed: {refused:?}"
        );
    }

    /// A published Quill index must produce a fingerprint the daemon can parse.
    ///
    /// Regression: the fingerprint reader only knew Tantivy's `meta.json`, so a
    /// live Quill index returned `None`. Both consumers treat `None` as "no
    /// published index", which silently broke the daemon's served-generation
    /// tracking and the rebuild checkpoint's meta fingerprint. Asserting only
    /// "is Some" would be too weak — the daemon parses the first 16 characters
    /// as hex, so a non-hex fingerprint would satisfy `is_some()` and still
    /// break it.
    #[test]
    fn searchable_index_fingerprint_recognizes_a_published_quill_index() {
        let dir = TempDir::new().expect("temp dir");
        let mut index = TantivyIndex::open_or_create(dir.path()).expect("create index");
        index.commit().expect("commit");

        let fingerprint = searchable_index_fingerprint(dir.path())
            .expect("fingerprint read must not error")
            .expect("a published Quill index must have a fingerprint");

        assert!(
            fingerprint.len() >= 16,
            "fingerprint too short for the daemon's 16-char generation slice: {fingerprint:?}"
        );
        assert!(
            u64::from_str_radix(&fingerprint[..16], 16).is_ok(),
            "daemon parses the first 16 chars as hex; got {fingerprint:?}"
        );
    }

    /// Status falls back to the lexical publication timestamp when the
    /// canonical DB has no recorded indexing time. After the Quill flip, a
    /// standard published index has `MANIFEST` rather than Tantivy's
    /// `meta.json`; overlooking that marker made the fallback falsely return
    /// `None` for the current engine.
    #[test]
    fn searchable_index_modified_time_recognizes_a_published_quill_index() {
        let dir = TempDir::new().expect("temp dir");
        let mut index = TantivyIndex::open_or_create(dir.path()).expect("create index");
        index.commit().expect("commit");

        assert!(
            !dir.path().join("meta.json").exists(),
            "the regression requires a Quill-only publication"
        );
        assert!(
            searchable_index_modified_time(dir.path()).is_some(),
            "a published Quill MANIFEST must provide the status fallback timestamp"
        );
    }

    #[test]
    fn index_dir_creates_versioned_path() {
        let dir = TempDir::new().expect("temp dir");
        let result = index_dir(dir.path()).expect("index dir");
        // The schema-generation sentinel now comes from Quill: the CASS->Quill
        // flip bumped it to v9-quill, a SIBLING of the Tantivy-era v8, so the
        // new index never reads foreign segments.
        assert!(result.ends_with("index/v9-quill"));
    }

    #[test]
    fn tokenizer_registration_is_callable() {
        let dir = TempDir::new().expect("temp dir");
        let mut idx = Index::create_in_ram(build_schema());
        ensure_tokenizer(&mut idx);
        let _ = TantivyIndex::open_or_create(dir.path()).expect("open or create");
    }

    #[test]
    fn add_messages_batches_large_payloads_without_dropping_docs() {
        let dir = TempDir::new().expect("temp dir");
        let mut idx = TantivyIndex::open_or_create(dir.path()).expect("create index");
        let content = "x".repeat(4096);
        let messages: Vec<_> = (0..1_200)
            .map(|i| NormalizedMessage {
                idx: i,
                role: "assistant".to_string(),
                author: None,
                created_at: Some(1_700_000_000_000 + i),
                content: format!("{i}-{content}"),
                extra: Value::Null,
                snippets: Vec::new(),
                invocations: Vec::new(),
            })
            .collect();
        let conv = NormalizedConversation {
            agent_slug: "codex".to_string(),
            external_id: Some("large-batch".to_string()),
            title: Some("Large Batch".to_string()),
            workspace: Some(PathBuf::from("/tmp/workspace")),
            source_path: PathBuf::from("/tmp/rollout.jsonl"),
            started_at: Some(1_700_000_000_000),
            ended_at: Some(1_700_000_000_999),
            metadata: Value::Null,
            messages,
        };

        idx.add_messages(&conv, &conv.messages)
            .expect("add messages");
        idx.commit().expect("commit");

        let reader = idx.reader().expect("reader");
        crate::search::quill_bridge::refresh_reader(&reader).expect("reload");
        assert_eq!(
            reader.doc_count().expect("doc count"),
            conv.messages.len() as u64
        );
    }

    #[test]
    fn add_conversations_with_ids_streams_large_payloads_without_dropping_docs() {
        let dir = TempDir::new().expect("temp dir");
        let mut idx = TantivyIndex::open_or_create(dir.path()).expect("create index");
        let content = "y".repeat(2048);
        let conversations: Vec<_> = (0..24)
            .map(|conv_idx| {
                let messages = (0..256)
                    .map(|msg_idx| NormalizedMessage {
                        idx: msg_idx,
                        role: "assistant".to_string(),
                        author: None,
                        created_at: Some(1_700_000_000_000 + (conv_idx * 1_000 + msg_idx)),
                        content: format!("conv-{conv_idx}-msg-{msg_idx}-{content}"),
                        extra: Value::Null,
                        snippets: Vec::new(),
                        invocations: Vec::new(),
                    })
                    .collect();
                NormalizedConversation {
                    agent_slug: "codex".to_string(),
                    external_id: Some(format!("conv-{conv_idx}")),
                    title: Some(format!("Conversation {conv_idx}")),
                    workspace: Some(PathBuf::from("/tmp/workspace")),
                    source_path: PathBuf::from(format!("/tmp/rollout-{conv_idx}.jsonl")),
                    started_at: Some(1_700_000_000_000 + conv_idx),
                    ended_at: Some(1_700_000_000_999 + conv_idx),
                    metadata: Value::Null,
                    messages,
                }
            })
            .collect();
        let expected_docs: usize = conversations.iter().map(|conv| conv.messages.len()).sum();

        let indexed_docs = idx
            .add_conversations_with_ids(conversations.iter().map(|conv| (conv, Some(42))))
            .expect("add conversations");
        assert_eq!(indexed_docs, expected_docs);
        idx.commit().expect("commit");

        let reader = idx.reader().expect("reader");
        crate::search::quill_bridge::refresh_reader(&reader).expect("reload");
        assert_eq!(reader.doc_count().expect("doc count"), expected_docs as u64);
    }

    #[test]
    fn normalized_index_source_id_infers_remote_from_origin_host_without_kind() {
        let source_id = normalized_index_source_id(Some("   "), None, Some("dev@laptop"));
        assert_eq!(source_id, "dev@laptop");
        assert_eq!(normalized_index_origin_kind(&source_id, None), "remote");
    }

    #[test]
    fn add_prebuilt_documents_streams_large_payloads_without_dropping_docs() {
        let dir = TempDir::new().expect("temp dir");
        let mut idx = TantivyIndex::open_or_create(dir.path()).expect("create index");
        let content = "z".repeat(2048);
        let docs: Vec<_> = (0..6_144)
            .map(|msg_idx| FsCassDocument {
                agent: "codex".to_string(),
                workspace: Some("/tmp/workspace".to_string()),
                workspace_original: None,
                source_path: "/tmp/prebuilt-rollout.jsonl".to_string(),
                msg_idx: msg_idx as u64,
                created_at: Some(1_700_000_000_000 + msg_idx as i64),
                title: Some("Prebuilt Batch".to_string()),
                content: format!("prebuilt-msg-{msg_idx}-{content}"),
                conversation_id: Some(7),
                source_id: crate::sources::provenance::LOCAL_SOURCE_ID.to_string(),
                origin_kind: crate::sources::provenance::LOCAL_SOURCE_ID.to_string(),
                origin_host: None,
            })
            .collect();
        let expected_docs = docs.len();

        let indexed_docs = idx.add_prebuilt_documents(docs).expect("add prebuilt docs");
        assert_eq!(indexed_docs, expected_docs);
        idx.commit().expect("commit");

        let reader = idx.reader().expect("reader");
        crate::search::quill_bridge::refresh_reader(&reader).expect("reload");
        assert_eq!(reader.doc_count().expect("doc count"), expected_docs as u64);
    }

    #[test]
    // Exercises the Tantivy-only shard-merge / federated-bundle machinery.
    // Quill has no N-directory merge, and the staged-shard rebuild strategy
    // that needed one is disabled for the Quill backend (see the comment at
    // the `staged_shard_plan` binding in indexer/mod.rs). Ignored rather than
    // deleted or weakened: if an N-directory merge is ever built these are the
    // tests that must pass, and a weakened assertion would hide that they no
    // longer run.
    #[ignore = "Tantivy-only shard merge; unreachable on the Quill backend"]
    fn merge_compatible_index_directories_roundtrips_docs_into_single_segment() {
        let root = TempDir::new().expect("temp dir");
        let shard_a = root.path().join("shard-a");
        let shard_b = root.path().join("shard-b");
        let merged = root.path().join("merged");

        let mut shard_a_index = TantivyIndex::open_or_create(&shard_a).expect("create shard a");
        let mut shard_b_index = TantivyIndex::open_or_create(&shard_b).expect("create shard b");

        let make_conv = |external_id: &str, title: &str, content: &str| NormalizedConversation {
            agent_slug: "codex".to_string(),
            external_id: Some(external_id.to_string()),
            title: Some(title.to_string()),
            workspace: Some(PathBuf::from("/tmp/workspace")),
            source_path: PathBuf::from(format!("/tmp/{external_id}.jsonl")),
            started_at: Some(1_700_000_000_000),
            ended_at: Some(1_700_000_000_100),
            metadata: Value::Null,
            messages: vec![
                NormalizedMessage {
                    idx: 0,
                    role: "user".to_string(),
                    author: None,
                    created_at: Some(1_700_000_000_010),
                    content: format!("{content}-a"),
                    extra: Value::Null,
                    snippets: Vec::new(),
                    invocations: Vec::new(),
                },
                NormalizedMessage {
                    idx: 1,
                    role: "assistant".to_string(),
                    author: None,
                    created_at: Some(1_700_000_000_020),
                    content: format!("{content}-b"),
                    extra: Value::Null,
                    snippets: Vec::new(),
                    invocations: Vec::new(),
                },
            ],
        };

        let conv_a = make_conv("merge-a", "Merge A", "alpha");
        let conv_b = make_conv("merge-b", "Merge B", "beta");
        shard_a_index
            .add_conversation_with_id(&conv_a, Some(10))
            .expect("index shard a");
        shard_b_index
            .add_conversation_with_id(&conv_b, Some(20))
            .expect("index shard b");
        shard_a_index.commit().expect("commit shard a");
        shard_b_index.commit().expect("commit shard b");
        drop(shard_a_index);
        drop(shard_b_index);

        let merged_index =
            TantivyIndex::merge_compatible_index_directories(&merged, &[&shard_a, &shard_b])
                .expect("merge shard indices");
        assert_eq!(
            merged_index.segment_count().expect("merged segment count"),
            1,
            "merged shard indices should collapse into a single searchable segment"
        );
        let reader = merged_index.reader().expect("reader");
        crate::search::quill_bridge::refresh_reader(&reader).expect("reload");
        assert_eq!(reader.doc_count().expect("doc count"), 4);
    }

    #[test]
    // Exercises the Tantivy-only shard-merge / federated-bundle machinery.
    // Quill has no N-directory merge, and the staged-shard rebuild strategy
    // that needed one is disabled for the Quill backend (see the comment at
    // the `staged_shard_plan` binding in indexer/mod.rs). Ignored rather than
    // deleted or weakened: if an N-directory merge is ever built these are the
    // tests that must pass, and a weakened assertion would hide that they no
    // longer run.
    #[ignore = "Tantivy-only shard merge; unreachable on the Quill backend"]
    fn merge_compatible_index_directories_rejects_non_empty_output_directory() {
        let root = TempDir::new().expect("temp dir");
        let shard = root.path().join("shard");
        let merged = root.path().join("merged");
        fs::create_dir_all(&merged).expect("create merged dir");
        fs::write(merged.join("sentinel.txt"), "occupied").expect("write sentinel");

        let mut shard_index = TantivyIndex::open_or_create(&shard).expect("create shard");
        let conv = NormalizedConversation {
            agent_slug: "codex".to_string(),
            external_id: Some("merge-occupied".to_string()),
            title: Some("Occupied".to_string()),
            workspace: Some(PathBuf::from("/tmp/workspace")),
            source_path: PathBuf::from("/tmp/merge-occupied.jsonl"),
            started_at: Some(1_700_000_000_000),
            ended_at: Some(1_700_000_000_100),
            metadata: Value::Null,
            messages: vec![NormalizedMessage {
                idx: 0,
                role: "assistant".to_string(),
                author: None,
                created_at: Some(1_700_000_000_010),
                content: "occupied".to_string(),
                extra: Value::Null,
                snippets: Vec::new(),
                invocations: Vec::new(),
            }],
        };
        shard_index
            .add_conversation_with_id(&conv, Some(1))
            .expect("index shard");
        shard_index.commit().expect("commit shard");
        drop(shard_index);

        let result = TantivyIndex::merge_compatible_index_directories(&merged, &[&shard]);
        assert!(
            result.is_err(),
            "non-empty merge output dir should be rejected"
        );
        let error = result.err().expect("merge result should contain an error");
        assert!(
            format!("{error:#}").contains("must be empty"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    // Exercises the Tantivy-only shard-merge / federated-bundle machinery.
    // Quill has no N-directory merge, and the staged-shard rebuild strategy
    // that needed one is disabled for the Quill backend (see the comment at
    // the `staged_shard_plan` binding in indexer/mod.rs). Ignored rather than
    // deleted or weakened: if an N-directory merge is ever built these are the
    // tests that must pass, and a weakened assertion would hide that they no
    // longer run.
    #[ignore = "Tantivy-only shard merge; unreachable on the Quill backend"]
    fn assemble_compatible_index_directories_roundtrips_docs_into_multi_segment_generation() {
        let root = TempDir::new().expect("temp dir");
        let shard_a = root.path().join("shard-a");
        let shard_b = root.path().join("shard-b");
        let assembled = root.path().join("assembled");

        let mut shard_a_index = TantivyIndex::open_or_create(&shard_a).expect("create shard a");
        let mut shard_b_index = TantivyIndex::open_or_create(&shard_b).expect("create shard b");

        let make_conv = |external_id: &str, title: &str, content: &str| NormalizedConversation {
            agent_slug: "codex".to_string(),
            external_id: Some(external_id.to_string()),
            title: Some(title.to_string()),
            workspace: Some(PathBuf::from("/tmp/workspace")),
            source_path: PathBuf::from(format!("/tmp/{external_id}.jsonl")),
            started_at: Some(1_700_000_001_000),
            ended_at: Some(1_700_000_001_100),
            metadata: Value::Null,
            messages: vec![
                NormalizedMessage {
                    idx: 0,
                    role: "user".to_string(),
                    author: None,
                    created_at: Some(1_700_000_001_010),
                    content: format!("{content}-a"),
                    extra: Value::Null,
                    snippets: Vec::new(),
                    invocations: Vec::new(),
                },
                NormalizedMessage {
                    idx: 1,
                    role: "assistant".to_string(),
                    author: None,
                    created_at: Some(1_700_000_001_020),
                    content: format!("{content}-b"),
                    extra: Value::Null,
                    snippets: Vec::new(),
                    invocations: Vec::new(),
                },
            ],
        };

        let conv_a = make_conv("assemble-a", "Assemble A", "alpha");
        let conv_b = make_conv("assemble-b", "Assemble B", "beta");
        shard_a_index
            .add_conversation_with_id(&conv_a, Some(10))
            .expect("index shard a");
        shard_b_index
            .add_conversation_with_id(&conv_b, Some(20))
            .expect("index shard b");
        shard_a_index.commit().expect("commit shard a");
        shard_b_index.commit().expect("commit shard b");
        drop(shard_a_index);
        drop(shard_b_index);

        let assembled_index =
            TantivyIndex::assemble_compatible_index_directories(&assembled, &[&shard_a, &shard_b])
                .expect("assemble shard indices");
        let reader = assembled_index.reader().expect("reader");
        crate::search::quill_bridge::refresh_reader(&reader).expect("reload");
        assert_eq!(reader.doc_count().expect("doc count"), 4);
        assert_eq!(
            assembled_index
                .segment_count()
                .expect("assembled segment count"),
            2,
            "assembled shard indices should preserve one searchable segment per input artifact"
        );
        assert!(
            assembled.join(".managed.json").exists(),
            "assembled index generation should persist a Tantivy managed-file manifest"
        );
    }

    #[test]
    // Exercises the Tantivy-only shard-merge / federated-bundle machinery.
    // Quill has no N-directory merge, and the staged-shard rebuild strategy
    // that needed one is disabled for the Quill backend (see the comment at
    // the `staged_shard_plan` binding in indexer/mod.rs). Ignored rather than
    // deleted or weakened: if an N-directory merge is ever built these are the
    // tests that must pass, and a weakened assertion would hide that they no
    // longer run.
    #[ignore = "Tantivy-only shard merge; unreachable on the Quill backend"]
    fn publish_federated_searchable_index_directories_writes_manifest_without_root_meta() {
        let root = TempDir::new().expect("temp dir");
        let shard_a = root.path().join("shard-a");
        let shard_b = root.path().join("shard-b");
        let published = root.path().join("published");

        let mut shard_a_index = TantivyIndex::open_or_create(&shard_a).expect("create shard a");
        let mut shard_b_index = TantivyIndex::open_or_create(&shard_b).expect("create shard b");

        let make_conv = |external_id: &str, title: &str, content: &str| NormalizedConversation {
            agent_slug: "codex".to_string(),
            external_id: Some(external_id.to_string()),
            title: Some(title.to_string()),
            workspace: Some(PathBuf::from("/tmp/workspace")),
            source_path: PathBuf::from(format!("/tmp/{external_id}.jsonl")),
            started_at: Some(1_700_000_002_000),
            ended_at: Some(1_700_000_002_100),
            metadata: Value::Null,
            messages: vec![
                NormalizedMessage {
                    idx: 0,
                    role: "user".to_string(),
                    author: None,
                    created_at: Some(1_700_000_002_010),
                    content: format!("{content}-a"),
                    extra: Value::Null,
                    snippets: Vec::new(),
                    invocations: Vec::new(),
                },
                NormalizedMessage {
                    idx: 1,
                    role: "assistant".to_string(),
                    author: None,
                    created_at: Some(1_700_000_002_020),
                    content: format!("{content}-b"),
                    extra: Value::Null,
                    snippets: Vec::new(),
                    invocations: Vec::new(),
                },
            ],
        };

        shard_a_index
            .add_conversation_with_id(&make_conv("fed-a", "Fed A", "alpha"), Some(10))
            .expect("index shard a");
        shard_b_index
            .add_conversation_with_id(&make_conv("fed-b", "Fed B", "beta"), Some(20))
            .expect("index shard b");
        shard_a_index.commit().expect("commit shard a");
        shard_b_index.commit().expect("commit shard b");
        drop(shard_a_index);
        drop(shard_b_index);

        let summary =
            publish_federated_searchable_index_directories(&published, &[&shard_a, &shard_b])
                .expect("publish federated bundle");
        assert_eq!(summary.docs, 4);
        assert_eq!(summary.segments, 2);
        assert!(
            !published.join("meta.json").exists(),
            "federated publish root should not force a standard single-index meta.json"
        );
        assert!(
            published.join(FEDERATED_SEARCH_MANIFEST_FILE).exists(),
            "federated publish root should persist its manifest"
        );
        let manifest = load_federated_search_manifest_internal(&published)
            .expect("load manifest")
            .expect("manifest present");
        assert_eq!(manifest.shards.len(), 2);
        assert_eq!(
            searchable_index_summary(&published)
                .expect("summary")
                .expect("searchable summary")
                .docs,
            4
        );
    }

    fn write_federated_manifest_for_test(index_path: &Path, manifest: &FederatedSearchManifest) {
        fs::write(
            federated_search_manifest_path(index_path),
            serde_json::to_vec_pretty(manifest).expect("serialize manifest"),
        )
        .expect("write manifest");
    }

    fn publish_test_federated_bundle(root: &Path) -> PathBuf {
        let shard_a = root.join("shard-a");
        let shard_b = root.join("shard-b");
        let published = root.join("published");

        let mut shard_a_index = TantivyIndex::open_or_create(&shard_a).expect("create shard a");
        let mut shard_b_index = TantivyIndex::open_or_create(&shard_b).expect("create shard b");

        let make_conv = |external_id: &str, content: &str| NormalizedConversation {
            agent_slug: "codex".to_string(),
            external_id: Some(external_id.to_string()),
            title: Some(format!("Bundle {external_id}")),
            workspace: Some(PathBuf::from("/tmp/workspace")),
            source_path: PathBuf::from(format!("/tmp/{external_id}.jsonl")),
            started_at: Some(1_700_000_002_000),
            ended_at: Some(1_700_000_002_100),
            metadata: Value::Null,
            messages: vec![NormalizedMessage {
                idx: 0,
                role: "assistant".to_string(),
                author: None,
                created_at: Some(1_700_000_002_010),
                content: content.to_string(),
                extra: Value::Null,
                snippets: Vec::new(),
                invocations: Vec::new(),
            }],
        };

        shard_a_index
            .add_conversation_with_id(&make_conv("bundle-a", "alpha"), Some(10))
            .expect("index shard a");
        shard_b_index
            .add_conversation_with_id(&make_conv("bundle-b", "beta"), Some(20))
            .expect("index shard b");
        shard_a_index.commit().expect("commit shard a");
        shard_b_index.commit().expect("commit shard b");
        drop(shard_a_index);
        drop(shard_b_index);

        publish_federated_searchable_index_directories(&published, &[&shard_a, &shard_b])
            .expect("publish federated bundle");
        published
    }

    #[test]
    fn federated_manifest_validation_rejects_unsupported_remote_contracts() {
        let root = TempDir::new().expect("temp dir");
        let published = root.path().join("published");
        fs::create_dir_all(&published).expect("create bundle root");
        let base_manifest = FederatedSearchManifest {
            version: FEDERATED_SEARCH_MANIFEST_VERSION,
            kind: FEDERATED_SEARCH_MANIFEST_KIND.to_string(),
            schema_hash: CASS_SCHEMA_HASH.to_string(),
            shards: vec![FederatedSearchShardManifest {
                relative_path: "shards/shard-00000".to_string(),
                docs: 1,
                segments: 1,
                meta_fingerprint: "a".repeat(64),
            }],
        };

        let mut manifest = base_manifest.clone();
        manifest.version = FEDERATED_SEARCH_MANIFEST_VERSION + 1;
        write_federated_manifest_for_test(&published, &manifest);
        let error = load_federated_search_manifest_internal(&published).unwrap_err();
        assert!(
            format!("{error:#}").contains("unsupported federated search manifest version"),
            "unexpected version error: {error:#}"
        );

        let mut manifest = base_manifest.clone();
        manifest.kind = "cass-unknown-artifact".to_string();
        write_federated_manifest_for_test(&published, &manifest);
        let error = load_federated_search_manifest_internal(&published).unwrap_err();
        assert!(
            format!("{error:#}").contains("unexpected federated search manifest kind"),
            "unexpected kind error: {error:#}"
        );

        let mut manifest = base_manifest;
        manifest
            .shards
            .first_mut()
            .expect("test manifest should contain a shard")
            .relative_path = "../escape".to_string();
        write_federated_manifest_for_test(&published, &manifest);
        let error = load_federated_search_manifest_internal(&published).unwrap_err();
        assert!(
            format!("{error:#}").contains("must stay under shards/"),
            "unexpected path error: {error:#}"
        );
    }

    #[test]
    // Exercises the Tantivy-only shard-merge / federated-bundle machinery.
    // Quill has no N-directory merge, and the staged-shard rebuild strategy
    // that needed one is disabled for the Quill backend (see the comment at
    // the `staged_shard_plan` binding in indexer/mod.rs). Ignored rather than
    // deleted or weakened: if an N-directory merge is ever built these are the
    // tests that must pass, and a weakened assertion would hide that they no
    // longer run.
    #[ignore = "Tantivy-only shard merge; unreachable on the Quill backend"]
    fn open_federated_search_readers_rejects_corrupt_shard_fingerprint() {
        let root = TempDir::new().expect("temp dir");
        let published = publish_test_federated_bundle(root.path());
        let mut manifest = load_federated_search_manifest_internal(&published)
            .expect("load manifest")
            .expect("manifest present");
        manifest
            .shards
            .first_mut()
            .expect("test manifest should contain a shard")
            .meta_fingerprint = "0".repeat(64);
        write_federated_manifest_for_test(&published, &manifest);

        let result = open_federated_search_readers(&published);
        assert!(
            result.is_err(),
            "corrupt federated shard fingerprint should be rejected"
        );
        let error = result.err().expect("open result should contain an error");
        assert!(
            format!("{error:#}").contains("federated lexical shard fingerprint mismatch"),
            "unexpected fingerprint error: {error:#}"
        );
    }

    fn write_minimal_federated_artifact(root: &Path, segment_bytes: &[u8]) {
        let shard = root.join("shards/shard-00000");
        fs::create_dir_all(&shard).expect("create shard");
        fs::write(shard.join("meta.json"), br#"{"segments":[]}"#).expect("write shard meta");
        fs::write(shard.join("segment.bin"), segment_bytes).expect("write shard segment");
        write_root_schema_hash_file(root).expect("write schema hash");

        let manifest = FederatedSearchManifest {
            version: FEDERATED_SEARCH_MANIFEST_VERSION,
            kind: FEDERATED_SEARCH_MANIFEST_KIND.to_string(),
            schema_hash: CASS_SCHEMA_HASH.to_string(),
            shards: vec![FederatedSearchShardManifest {
                relative_path: "shards/shard-00000".to_string(),
                docs: 0,
                segments: 0,
                meta_fingerprint: meta_fingerprint_for_existing_index_dir(&shard)
                    .expect("meta fingerprint"),
            }],
        };
        write_federated_manifest_for_test(root, &manifest);
    }

    fn write_minimal_standard_lexical_artifact(root: &Path, segment_bytes: &[u8]) {
        fs::create_dir_all(root).expect("create standard lexical root");
        fs::write(root.join("meta.json"), br#"{"segments":[]}"#).expect("write root meta");
        fs::write(root.join("segment.bin"), segment_bytes).expect("write segment");
        write_root_schema_hash_file(root).expect("write schema hash");
    }

    #[test]
    fn lexical_evidence_manifest_supports_standard_searchable_index() {
        let root = TempDir::new().expect("temp dir");
        write_minimal_standard_lexical_artifact(root.path(), b"standard segment bytes");

        let manifest =
            lexical_search_evidence_bundle_manifest(root.path()).expect("standard manifest");
        assert!(manifest.verify(root.path()).is_complete());
        assert!(manifest.chunks.iter().any(|chunk| {
            chunk.path == "meta.json" && chunk.role == EvidenceBundleChunkRole::Metadata
        }));
        assert!(manifest.chunks.iter().any(|chunk| {
            chunk.path == "segment.bin" && chunk.role == EvidenceBundleChunkRole::LexicalShard
        }));
    }

    #[test]
    fn lexical_evidence_manifest_excludes_writer_temp_file_before_save() {
        let root = TempDir::new().expect("temp dir");
        write_minimal_standard_lexical_artifact(root.path(), b"standard segment bytes");
        fs::write(
            root.path().join(EVIDENCE_BUNDLE_MANIFEST_TEMP_FILE),
            b"leftover temp manifest bytes",
        )
        .expect("write stale evidence manifest temp file");

        let manifest =
            lexical_search_evidence_bundle_manifest(root.path()).expect("standard manifest");
        assert!(
            manifest
                .chunks
                .iter()
                .all(|chunk| chunk.path != EVIDENCE_BUNDLE_MANIFEST_TEMP_FILE),
            "writer temp file must not become part of the saved proof: {manifest:?}"
        );

        manifest.save(root.path()).expect("save evidence manifest");
        let report = crate::evidence_bundle::verify_evidence_bundle_manifest_file(
            root.path(),
            &crate::evidence_bundle::EvidenceBundleManifest::path(root.path()),
        );
        assert!(report.is_complete(), "{report:?}");
    }

    #[test]
    fn lexical_evidence_manifest_rejects_standard_schema_mismatch() {
        let root = TempDir::new().expect("temp dir");
        write_minimal_standard_lexical_artifact(root.path(), b"standard segment bytes");
        fs::write(
            root.path().join("schema_hash.json"),
            r#"{"schema_hash":"stale"}"#,
        )
        .expect("write stale schema hash");

        let error = lexical_search_evidence_bundle_manifest(root.path()).unwrap_err();
        assert!(
            format!("{error:#}").contains("lexical artifact schema mismatch"),
            "unexpected schema error: {error:#}"
        );
    }

    #[test]
    fn federated_evidence_manifest_is_deterministic_and_detects_mutation() {
        let left = TempDir::new().expect("left temp dir");
        let right = TempDir::new().expect("right temp dir");
        write_minimal_federated_artifact(left.path(), b"same segment bytes");
        write_minimal_federated_artifact(right.path(), b"same segment bytes");

        let left_manifest =
            federated_search_evidence_bundle_manifest(left.path()).expect("left manifest");
        let right_manifest =
            federated_search_evidence_bundle_manifest(right.path()).expect("right manifest");
        assert_eq!(
            serde_json::to_value(&left_manifest).expect("left json"),
            serde_json::to_value(&right_manifest).expect("right json"),
            "byte-identical federated artifacts should produce byte-identical evidence manifests"
        );
        assert!(left_manifest.verify(left.path()).is_complete());

        fs::write(
            left.path().join("shards/shard-00000/segment.bin"),
            b"SAME segment bytes",
        )
        .expect("mutate shard segment");
        let report = left_manifest.verify(left.path());
        assert!(report.is_unsafe(), "{report:?}");
        assert!(
            report.issues.iter().any(|issue| issue.kind
                == crate::evidence_bundle::EvidenceBundleIssueKind::DigestMismatch),
            "expected digest mismatch after segment mutation: {report:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn federated_evidence_manifest_rejects_symlink_artifacts() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().expect("temp dir");
        write_minimal_federated_artifact(root.path(), b"segment bytes");
        symlink(
            "/tmp/not-a-bundle-file",
            root.path().join("shards/shard-00000/link"),
        )
        .expect("create artifact symlink");

        let error = federated_search_evidence_bundle_manifest(root.path()).unwrap_err();
        assert!(
            format!("{error:#}").contains("unsupported non-file entry"),
            "unexpected symlink error: {error:#}"
        );
    }

    #[test]
    // Exercises the Tantivy-only shard-merge / federated-bundle machinery.
    // Quill has no N-directory merge, and the staged-shard rebuild strategy
    // that needed one is disabled for the Quill backend (see the comment at
    // the `staged_shard_plan` binding in indexer/mod.rs). Ignored rather than
    // deleted or weakened: if an N-directory merge is ever built these are the
    // tests that must pass, and a weakened assertion would hide that they no
    // longer run.
    #[ignore = "Tantivy-only shard merge; unreachable on the Quill backend"]
    fn open_or_create_materializes_federated_bundle_back_into_mutable_index() {
        let root = TempDir::new().expect("temp dir");
        let shard_a = root.path().join("shard-a");
        let shard_b = root.path().join("shard-b");
        let published = root.path().join("published");

        let mut shard_a_index = TantivyIndex::open_or_create(&shard_a).expect("create shard a");
        let mut shard_b_index = TantivyIndex::open_or_create(&shard_b).expect("create shard b");

        let make_conv = |external_id: &str, title: &str, content: &str| NormalizedConversation {
            agent_slug: "codex".to_string(),
            external_id: Some(external_id.to_string()),
            title: Some(title.to_string()),
            workspace: Some(PathBuf::from("/tmp/workspace")),
            source_path: PathBuf::from(format!("/tmp/{external_id}.jsonl")),
            started_at: Some(1_700_000_003_000),
            ended_at: Some(1_700_000_003_100),
            metadata: Value::Null,
            messages: vec![
                NormalizedMessage {
                    idx: 0,
                    role: "user".to_string(),
                    author: None,
                    created_at: Some(1_700_000_003_010),
                    content: format!("{content}-a"),
                    extra: Value::Null,
                    snippets: Vec::new(),
                    invocations: Vec::new(),
                },
                NormalizedMessage {
                    idx: 1,
                    role: "assistant".to_string(),
                    author: None,
                    created_at: Some(1_700_000_003_020),
                    content: format!("{content}-b"),
                    extra: Value::Null,
                    snippets: Vec::new(),
                    invocations: Vec::new(),
                },
            ],
        };

        shard_a_index
            .add_conversation_with_id(&make_conv("mat-a", "Mat A", "alpha"), Some(10))
            .expect("index shard a");
        shard_b_index
            .add_conversation_with_id(&make_conv("mat-b", "Mat B", "beta"), Some(20))
            .expect("index shard b");
        shard_a_index.commit().expect("commit shard a");
        shard_b_index.commit().expect("commit shard b");
        drop(shard_a_index);
        drop(shard_b_index);

        publish_federated_searchable_index_directories(&published, &[&shard_a, &shard_b])
            .expect("publish federated bundle");
        assert!(
            published.join(FEDERATED_SEARCH_MANIFEST_FILE).exists(),
            "test fixture should start in federated bundle form"
        );

        let mutable_index =
            TantivyIndex::open_or_create(&published).expect("materialize mutable index");
        let reader = mutable_index.reader().expect("reader");
        crate::search::quill_bridge::refresh_reader(&reader).expect("reload");
        assert_eq!(reader.doc_count().expect("doc count"), 4);
        assert!(
            published.join("meta.json").exists(),
            "writer open should materialize a standard writable Tantivy index"
        );
        assert!(
            !published.join(FEDERATED_SEARCH_MANIFEST_FILE).exists(),
            "materialization should replace the federated bundle manifest"
        );
    }

    /// Materialization-direction counterpart of the publish-direction
    /// contract test
    /// `publish_staged_lexical_index_moves_generation_audit_files_with_the_staged_directory`
    /// (src/indexer/mod.rs): flattening a federated bundle back into a
    /// mutable index must carry the cass sidecar metadata — most importantly
    /// the just-persisted completed rebuild checkpoint — into the
    /// materialized directory instead of wiping it with the federated root
    /// (#289).
    #[test]
    // Exercises the Tantivy-only shard-merge / federated-bundle machinery.
    // Quill has no N-directory merge, and the staged-shard rebuild strategy
    // that needed one is disabled for the Quill backend (see the comment at
    // the `staged_shard_plan` binding in indexer/mod.rs). Ignored rather than
    // deleted or weakened: if an N-directory merge is ever built these are the
    // tests that must pass, and a weakened assertion would hide that they no
    // longer run.
    #[ignore = "Tantivy-only shard merge; unreachable on the Quill backend"]
    fn open_or_create_materialization_carries_lexical_sidecar_files() {
        let root = TempDir::new().expect("temp dir");
        let shard_a = root.path().join("shard-a");
        let shard_b = root.path().join("shard-b");
        let published = root.path().join("published");

        for (shard_path, external_id, conversation_id) in
            [(&shard_a, "side-a", 10), (&shard_b, "side-b", 20)]
        {
            let mut shard_index =
                TantivyIndex::open_or_create(shard_path).expect("create sidecar shard");
            let conv = NormalizedConversation {
                agent_slug: "codex".to_string(),
                external_id: Some(external_id.to_string()),
                title: Some(external_id.to_string()),
                workspace: Some(PathBuf::from("/tmp/workspace")),
                source_path: PathBuf::from(format!("/tmp/{external_id}.jsonl")),
                started_at: Some(1_700_000_003_000),
                ended_at: Some(1_700_000_003_100),
                metadata: Value::Null,
                messages: vec![NormalizedMessage {
                    idx: 0,
                    role: "user".to_string(),
                    author: None,
                    created_at: Some(1_700_000_003_010),
                    content: format!("{external_id} content"),
                    extra: Value::Null,
                    snippets: Vec::new(),
                    invocations: Vec::new(),
                }],
            };
            shard_index
                .add_conversation_with_id(&conv, Some(conversation_id))
                .expect("index sidecar shard");
            shard_index.commit().expect("commit sidecar shard");
        }

        publish_federated_searchable_index_directories(&published, &[&shard_a, &shard_b])
            .expect("publish federated bundle");
        assert!(
            published.join(FEDERATED_SEARCH_MANIFEST_FILE).exists(),
            "test fixture should start in federated bundle form"
        );

        // Simulate the post-publish state from #289: the staged rebuild has
        // just persisted its completed checkpoint + audit sidecars into the
        // freshly published (federated) live directory.
        let sidecar_payloads = LEXICAL_SIDECAR_FILES_CARRIED_ACROSS_MATERIALIZATION
            .iter()
            .map(|sidecar| {
                let payload = format!("{{\"sidecar\":\"{sidecar}\",\"completed\":true}}");
                fs::write(published.join(sidecar), &payload).expect("write sidecar fixture");
                (*sidecar, payload)
            })
            .collect::<Vec<_>>();

        let mutable_index =
            TantivyIndex::open_or_create(&published).expect("materialize mutable index");
        let reader = mutable_index.reader().expect("reader");
        crate::search::quill_bridge::refresh_reader(&reader).expect("reload");
        assert_eq!(reader.doc_count().expect("doc count"), 2);

        for (sidecar, payload) in &sidecar_payloads {
            assert_eq!(
                fs::read_to_string(published.join(sidecar)).unwrap_or_else(|err| panic!(
                    "lexical sidecar {sidecar} must survive federated materialization: {err}"
                )),
                *payload,
                "lexical sidecar {sidecar} must be carried byte-for-byte"
            );
        }
        assert!(
            !published.join(FEDERATED_SEARCH_MANIFEST_FILE).exists(),
            "the federated manifest must not be carried into the materialized mutable index"
        );
    }

    #[test]
    fn federated_materialization_target_rejects_file_root() {
        let root = TempDir::new().expect("temp dir");
        let published = root.path().join("published");
        fs::write(&published, "not a directory").expect("write file root");

        let err = ensure_replaceable_federated_materialization_root(&published)
            .expect_err("file roots must not be materialized over");

        assert!(
            err.to_string().contains("not a directory"),
            "unexpected error: {err:#}"
        );
        assert_eq!(
            fs::read_to_string(&published).expect("file root should remain"),
            "not a directory"
        );
    }

    #[test]
    #[cfg(unix)]
    fn federated_materialization_target_rejects_dangling_symlink_root() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().expect("temp dir");
        let published = root.path().join("published");
        let missing_target = root.path().join("missing-published");
        symlink(&missing_target, &published).expect("create dangling symlink");

        let err = ensure_replaceable_federated_materialization_root(&published)
            .expect_err("symlink roots must not be materialized over");

        assert!(
            err.to_string().contains("through symlink"),
            "unexpected error: {err:#}"
        );
        assert!(
            fs::symlink_metadata(&published)
                .expect("symlink root should remain")
                .file_type()
                .is_symlink()
        );
        assert!(!missing_target.exists());
    }

    /// Equivalence gate for `coding_agent_session_search-ibuuh.32`:
    /// the packet-driven lexical pipeline (`add_messages_from_packet`)
    /// must emit byte-identical CassDocuments to the legacy
    /// `add_messages_with_conversation_id` path on the same input.
    /// This proves the migration of `add_conversation*` is a true
    /// no-op semantically while removing the duplicate normalization
    /// pass, so future migration slices in indexer/mod.rs can adopt
    /// `add_messages_from_packet` with confidence.
    #[test]
    fn packet_driven_lexical_pipeline_matches_legacy_for_normalized_conv() {
        use crate::model::conversation_packet::{ConversationPacket, ConversationPacketProvenance};

        fn make_conv() -> NormalizedConversation {
            NormalizedConversation {
                agent_slug: "codex".to_string(),
                external_id: Some("packet-equivalence".to_string()),
                title: Some("Packet Equivalence".to_string()),
                workspace: Some(PathBuf::from("/work/eq")),
                source_path: PathBuf::from("/work/eq/.codex/session.jsonl"),
                started_at: Some(1_700_000_000_000),
                ended_at: Some(1_700_000_010_000),
                metadata: serde_json::json!({
                    "cass": {
                        "origin": {
                            "source_id": "remote-host",
                            "kind": "ssh",
                            "host": "ws-42.example",
                        },
                        "workspace_original": "/Users/dev/eq",
                    },
                    "model": "gpt-5",
                }),
                messages: vec![
                    NormalizedMessage {
                        idx: 0,
                        role: "user".to_string(),
                        author: Some("human".to_string()),
                        created_at: Some(1_700_000_000_000),
                        content: "explain the packet pipeline".to_string(),
                        extra: serde_json::json!({"turn": 1}),
                        snippets: Vec::new(),
                        invocations: Vec::new(),
                    },
                    NormalizedMessage {
                        idx: 1,
                        role: "assistant".to_string(),
                        author: None,
                        created_at: Some(1_700_000_001_000),
                        content: "the pipeline normalizes once".to_string(),
                        extra: Value::Null,
                        snippets: Vec::new(),
                        invocations: Vec::new(),
                    },
                    NormalizedMessage {
                        idx: 2,
                        role: "tool".to_string(),
                        author: Some("ripgrep".to_string()),
                        created_at: Some(1_700_000_002_000),
                        content: "matches: 3".to_string(),
                        extra: Value::Null,
                        snippets: Vec::new(),
                        invocations: Vec::new(),
                    },
                ],
            }
        }

        let legacy_dir = TempDir::new().expect("legacy temp dir");
        let mut legacy_idx = TantivyIndex::open_or_create(legacy_dir.path()).expect("legacy idx");
        let conv = make_conv();
        legacy_idx
            .add_messages_with_conversation_id(&conv, &conv.messages, Some(99))
            .expect("legacy add");
        legacy_idx.commit().expect("legacy commit");
        let legacy_reader = legacy_idx.reader().expect("legacy reader");
        crate::search::quill_bridge::refresh_reader(&legacy_reader).expect("legacy reload");
        let legacy_count = legacy_reader.doc_count().expect("doc count");

        let packet_dir = TempDir::new().expect("packet temp dir");
        let mut packet_idx = TantivyIndex::open_or_create(packet_dir.path()).expect("packet idx");
        let packet = ConversationPacket::from_normalized_conversation(
            &conv,
            ConversationPacketProvenance::local(),
        );
        packet_idx
            .add_messages_from_packet(&packet, None, Some(99), |_| Ok(()))
            .expect("packet add");
        packet_idx.commit().expect("packet commit");
        let packet_reader = packet_idx.reader().expect("packet reader");
        crate::search::quill_bridge::refresh_reader(&packet_reader).expect("packet reload");
        let packet_count = packet_reader.doc_count().expect("doc count");

        assert_eq!(
            legacy_count, packet_count,
            "packet pipeline must emit the same number of docs as legacy: legacy={legacy_count} packet={packet_count}"
        );
        assert_eq!(
            legacy_count,
            conv.messages.len() as u64,
            "all 3 fixture messages should land (none filter as hard noise)"
        );

        // Compare every stored field byte-for-byte by reconstructing the
        // CassDocument list both pipelines fed into Tantivy. This sidesteps
        // schema-coupled retrieval boilerplate and pins the property the
        // bead acceptance gate cares about: same projection, same docs.
        let legacy_context = cass_doc_context(&conv, Some(99));
        let legacy_docs: Vec<FsCassDocument> = conv
            .messages
            .iter()
            .filter_map(|m| cass_document_for_message(&legacy_context, m))
            .collect();
        let packet_context_owned = {
            let mut ctx = cass_doc_context_from_packet(&packet);
            ctx.conversation_id = Some(99);
            ctx
        };
        let packet_docs: Vec<FsCassDocument> = packet
            .payload
            .messages
            .iter()
            .filter_map(|m| cass_document_for_packet_message(&packet_context_owned, m))
            .collect();
        assert_eq!(
            legacy_docs.len(),
            packet_docs.len(),
            "packet doc list length should match legacy"
        );
        for (legacy_doc, packet_doc) in legacy_docs.iter().zip(packet_docs.iter()) {
            assert_eq!(legacy_doc.agent, packet_doc.agent);
            assert_eq!(legacy_doc.workspace, packet_doc.workspace);
            assert_eq!(legacy_doc.workspace_original, packet_doc.workspace_original);
            assert_eq!(legacy_doc.source_path, packet_doc.source_path);
            assert_eq!(legacy_doc.msg_idx, packet_doc.msg_idx);
            assert_eq!(legacy_doc.created_at, packet_doc.created_at);
            assert_eq!(legacy_doc.title, packet_doc.title);
            assert_eq!(legacy_doc.content, packet_doc.content);
            assert_eq!(legacy_doc.conversation_id, packet_doc.conversation_id);
            assert_eq!(
                legacy_doc.source_id, packet_doc.source_id,
                "source_id must match (remote-host normalization is the bead's tripwire)"
            );
            assert_eq!(legacy_doc.origin_kind, packet_doc.origin_kind);
            assert_eq!(legacy_doc.origin_host, packet_doc.origin_host);
        }
        // Sanity check the remote-host provenance actually round-tripped:
        // a regression in normalization on either side would silently
        // pass the per-doc compare unless we pin the expected value too.
        let first_packet_doc = packet_docs
            .first()
            .expect("packet fixture should emit at least one doc");
        assert_eq!(
            first_packet_doc.source_id, "remote-host",
            "metadata.cass.origin.source_id must be the canonical value"
        );
        assert_eq!(
            first_packet_doc.origin_host.as_deref(),
            Some("ws-42.example"),
            "metadata.cass.origin.host must surface as origin_host"
        );
    }

    /// Pins the `add_conversation_with_id` migration: the convenience
    /// entrypoint now routes through the packet pipeline, but operators
    /// see no behavioral change. The doc count and conversation_id
    /// stamping must match the legacy `add_messages_with_conversation_id`
    /// path on the same fixture.
    #[test]
    fn add_conversation_with_id_packet_path_emits_expected_doc_count() {
        fn fixture(id: i64) -> NormalizedConversation {
            NormalizedConversation {
                agent_slug: "codex".to_string(),
                external_id: Some(format!("conv-{id}")),
                title: Some(format!("Conv {id}")),
                workspace: None,
                source_path: PathBuf::from(format!("/tmp/conv-{id}.jsonl")),
                started_at: Some(1_700_000_000_000 + id),
                ended_at: Some(1_700_000_001_000 + id),
                metadata: Value::Null,
                messages: vec![
                    NormalizedMessage {
                        idx: 0,
                        role: "user".to_string(),
                        author: None,
                        created_at: Some(1_700_000_000_000 + id),
                        content: format!("hello-{id}"),
                        extra: Value::Null,
                        snippets: Vec::new(),
                        invocations: Vec::new(),
                    },
                    NormalizedMessage {
                        idx: 1,
                        role: "assistant".to_string(),
                        author: None,
                        created_at: Some(1_700_000_000_500 + id),
                        content: format!("response-{id}"),
                        extra: Value::Null,
                        snippets: Vec::new(),
                        invocations: Vec::new(),
                    },
                ],
            }
        }

        let dir = TempDir::new().expect("temp dir");
        let mut idx = TantivyIndex::open_or_create(dir.path()).expect("idx");
        idx.add_conversation_with_id(&fixture(1), Some(101))
            .expect("conv 1");
        idx.add_conversation_with_id(&fixture(2), Some(102))
            .expect("conv 2");
        idx.commit().expect("commit");

        let reader = idx.reader().expect("reader");
        crate::search::quill_bridge::refresh_reader(&reader).expect("reload");
        assert_eq!(
            reader.doc_count().expect("doc count"),
            4,
            "two conversations × two messages each ⇒ four lexical docs"
        );
    }

    /// GH #499 (2l1b0.49): a date-filtered search over a sealed segment that
    /// holds a tombstone. Under frankensearch-quill 0.3.1 the numeric window
    /// was scored on the segment's at-seal rows while the term leaf used its
    /// live rows, and cass reported "posting cursor invariant failed: Boolean
    /// children belong to different segment domains" (exit 9) for every
    /// `--days`/`--since` search on a long-lived index. Quill 0.3.2 carries
    /// the fix. The window deliberately excludes one row: a window over every
    /// row lowers to a whole-segment match and would pass on the old engine.
    #[test]
    fn gh499_date_window_over_a_tombstoned_sealed_segment() {
        let message = |idx: i64, created_at: i64, content: &str| NormalizedMessage {
            idx,
            role: "user".to_string(),
            author: None,
            created_at: Some(created_at),
            content: content.to_string(),
            extra: Value::Null,
            snippets: Vec::new(),
            invocations: Vec::new(),
        };
        let dir = TempDir::new().expect("temp dir");
        let conversation = NormalizedConversation {
            agent_slug: "codex".to_string(),
            external_id: Some("gh499".to_string()),
            title: Some("window".to_string()),
            workspace: None,
            source_path: dir.path().join("gh499.jsonl"),
            started_at: Some(100),
            ended_at: None,
            metadata: Value::Null,
            // A commit rewrites any segment more than 20% tombstoned, so one
            // edit must stay a smaller share than that.
            messages: vec![
                message(0, 100, "window early"),
                message(1, 500, "window middle"),
                message(2, 900, "window late"),
                message(3, 110, "window earlier one"),
                message(4, 120, "window earlier two"),
                message(5, 130, "window earlier three"),
            ],
        };
        let index_dir = dir.path().join("index");
        let mut idx = TantivyIndex::open_or_create(&index_dir).expect("idx");
        idx.add_conversation(&conversation).expect("seed");
        idx.commit().expect("seal the first segment");

        // Re-ingesting a message under its stable identity tombstones the
        // sealed row, as an incremental index run does.
        let edited = message(1, 500, "window middle, edited");
        let replacement =
            cass_document_for_message(&cass_doc_context(&conversation, None), &edited)
                .expect("replacement document");
        idx.upsert_prebuilt_documents_slice(&[replacement])
            .expect("upsert");
        idx.commit().expect("publish the replacement");

        let live = crate::search::quill_bridge::manifest_live_doc_count(&index_dir)
            .expect("published manifest");
        assert!(
            live.tombstones > 0 && live.segments >= 2,
            "the fixture needs a tombstone in a sealed segment: {live:?}"
        );

        let client = crate::search::query::SearchClient::open(&index_dir, None)
            .expect("open search client")
            .expect("index present");
        let filters = crate::search::query::SearchFilters {
            created_from: Some(400),
            created_to: Some(1_000),
            ..Default::default()
        };
        let hits = client
            .search(
                "window",
                filters,
                10,
                0,
                crate::search::query::FieldMask::FULL,
            )
            .expect("a date-filtered search over a tombstoned segment must succeed");
        let mut stamps: Vec<i64> = hits.iter().filter_map(|hit| hit.created_at).collect();
        stamps.sort_unstable();
        assert_eq!(stamps, vec![500, 900], "{hits:?}");
        assert!(
            hits.iter().any(|hit| hit.content.contains("edited")),
            "the live replacement is served, not the tombstoned row: {hits:?}"
        );
    }
}

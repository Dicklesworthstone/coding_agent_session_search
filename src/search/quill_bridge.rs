//! Synchronous facade over the async Quill lexical engine.
//!
//! CASS's lexical layer is synchronous because Tantivy is synchronous. Quill is
//! `asupersync`-async. Rather than colour 54k lines of indexer call sites with
//! `async fn`, this module drives each Quill future to completion on the calling
//! thread — the same bridge pattern [`crate::franken_sync`] already uses for the
//! async FrankenSQLite engine, for exactly the same reason.
//!
//! The runtime lives in a thread-local slot and is *taken out* while a future is
//! being driven, so a reentrant bridge call finds the slot empty and builds a
//! fresh runtime instead of re-entering `block_on` on the same instance.
//! `Runtime::block_on` has no `Send` bound and saves/restores the ambient
//! runtime handle, so nesting inside a consumer's own `block_on` is safe.
//!
//! Every future is created, polled, and dropped entirely within one bridge
//! call, so engine state never crosses a thread boundary between poll steps.

use std::cell::RefCell;
use std::future::Future;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use asupersync::runtime::{Runtime, RuntimeBuilder};
use frankensearch::Cx;
use frankensearch::quill::cass::legacy_v9;
use frankensearch::quill::cass::{
    CASS_MERGE_COOLDOWN_MS, CASS_MERGE_SEGMENT_THRESHOLD, CassDocument as QuillCassDocument,
    CassDocumentRef, CassMergeStatus,
};
use frankensearch::quill::schema::CASS_SEMANTIC_SCHEMA;
use frankensearch::quill::{
    ConcatMergeError, ConcatMergeRun, DEFAULT_CONCAT_MERGE_RUN_CONCURRENCY, KeeperError,
    KeeperSnapshot, QuillConfig, QuillIndex, QuillIndexError, QuillSearchIndex, SchemaDocument,
};
use rayon::prelude::*;

#[path = "quill_bridge/fuel_errors.rs"]
mod fuel_errors;

/// Filename that marks a directory as a published Quill index.
///
/// Verified empirically rather than assumed: a freshly created CASS index
/// contains exactly `MANIFEST` and `LOCK`. The manifest is the published
/// authority, so its presence is what makes a directory readable.
pub const QUILL_INDEX_MARKER: &str = "MANIFEST";

/// Name that a publish gives the old [`QUILL_INDEX_MARKER`] before it installs
/// the new one.
const QUILL_PREVIOUS_MARKER: &str = "MANIFEST.prev";

/// The manifest that announces the Quill index in `path`, if there is one.
///
/// A publish takes two renames, `MANIFEST` to `MANIFEST.prev` and the new file
/// to `MANIFEST`. In between there is no `MANIFEST`: for a moment while a
/// publish runs, and until the next publish after a crash there. The engine
/// reads and continues that state from `MANIFEST.prev`, so it is an index. A
/// check for `MANIFEST` alone took it for a folder without one.
///
/// A `meta.json` marks a Tantivy-era folder, whatever else is in it.
#[must_use]
pub fn published_manifest_path(path: &Path) -> Option<PathBuf> {
    let current = path.join(QUILL_INDEX_MARKER);
    if current.exists() {
        return Some(current);
    }
    // Looked up second: the first rename has already put it there.
    let previous = path.join(QUILL_PREVIOUS_MARKER);
    (previous.is_file() && !path.join("meta.json").exists()).then_some(previous)
}

/// Operator override for Quill's deterministic per-query work budget
/// (`QuillConfig::query_fuel_budget`, default 10,000,000 units). The budget is
/// what turns a pathological query into a fast typed refusal instead of an
/// unbounded scan, so raising it is a diagnostic/escape hatch, not a tuning
/// knob; the durable fix for fuel exhaustion is a compacted index (#441).
pub const CASS_QUILL_QUERY_FUEL_BUDGET_ENV: &str = "CASS_QUILL_QUERY_FUEL_BUDGET";

/// Whether `error` is a Quill query-fuel refusal, anywhere in its cause chain.
/// Concrete engine errors take precedence over diagnostic text. Historical
/// flattened bridge errors are accepted only in the engine's diagnostic format,
/// not because a query, context or unrelated failure mentions fuel exhaustion.
#[must_use]
pub fn is_query_fuel_exhausted(error: &anyhow::Error) -> bool {
    fuel_errors::is_exhausted(error)
}

/// Whether `error` is Quill's posting-cursor invariant refusal
/// (`ArgusError::CursorInvariant`), anywhere in its context chain. Unlike a
/// busy or cancelled query, this failure belongs to the published
/// generation: the same query over the same segments fails the same way every
/// time (GH #499: a date-filtered Boolean over a sealed segment that holds
/// tombstones), so callers must not report it as retryable.
#[must_use]
pub fn is_engine_invariant_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .to_string()
            .contains("posting cursor invariant failed")
    })
}

/// Engine configuration every CASS reader and writer opens with.
///
/// Two deliberate departures from `QuillConfig::default()`:
///
/// * `max_visibility_lag_ms` is effectively infinite. Quill's default (1 s)
///   is a cross-process visibility contract: once unpublished changes are a
///   second old, the *next ingest call* seals every shard and publishes a new
///   MANIFEST on its own. CASS never relies on that — every reader opens the
///   snapshot CASS itself publishes through an explicit `commit()`, and the
///   rebuild checkpoint (`.lexical-rebuild-state.json`) is written around that
///   same commit. Letting the engine publish underneath the checkpoint is
///   exactly what #440 reported: an interrupted `--force-rebuild` left a
///   staging MANIFEST several conversations ahead of the durable cursor, so
///   the resumed run re-inserted already-live identities and Quill refused
///   the duplicate. It is also why #441's archives grew hundreds of tiny
///   segments: a seal per shard per second, each in its own sparse docid
///   lease, which the hole-ratio-gated tier merge can never fold. With
///   explicit publication only, a segment is sealed on the accumulation
///   budget or at commit, and the MANIFEST moves only when CASS says so.
/// * `tier_fanout` is effectively infinite, which switches off the engine's
///   own tier merge. That merge runs inside every commit and folds any
///   `tier_fanout` adjacent same-tier segments, and its top tier has no upper
///   bound: eight "large" segments are each wider than the medium boundary
///   (524,288 docids), so their fold spans more than 4,194,304 documents —
///   the per-term posting limit every Quill reader and concat merge enforces
///   ([`MAX_FOLD_OUTPUT_DOCS`]). On a multi-million-message archive a common
///   token is in more documents than that, so the rebuild's final commit
///   failed with "posting validation limit 4194304 exceeded" (GH #498). The
///   same unbounded fold also bypassed the #456 merge-memory cap. CASS's own
///   planners ([`plan_capped_merge_runs`], [`plan_capped_balanced_merge_runs`])
///   already own merging after incremental runs and at the end of a rebuild,
///   under both the byte cap and the document bound.
/// * `max_ingest_shards = 1` keeps document-id allocation independent of
///   the host CPU count (GH #556). Every shard leases 65,536 ids; spreading
///   small batches across shards burns the unused tails when the writer
///   closes and leaves permanent holes for later merges to represent. A
///   single shard resumes at the published high watermark without that burn.
///   Document projection and bounded merge runs retain their own parallelism.
///   Do not use `deterministic_ingest` for this: it also zeroes publication
///   timestamps in the engine's replay mode.
/// * `query_fuel_budget` honours [`CASS_QUILL_QUERY_FUEL_BUDGET_ENV`].
///
/// Everything else keeps the engine default so the on-disk format and the
/// admission semantics stay exactly what the pinned engine documents.
#[must_use]
pub fn cass_quill_config() -> QuillConfig {
    let mut config = QuillConfig {
        max_visibility_lag_ms: u64::MAX,
        tier_fanout: usize::MAX,
        max_ingest_shards: 1,
        ..QuillConfig::default()
    };
    if let Some(budget) = query_fuel_budget_override(
        dotenvy::var(CASS_QUILL_QUERY_FUEL_BUDGET_ENV)
            .ok()
            .as_deref(),
    ) {
        config.query_fuel_budget = budget;
    }
    config
}

/// Parse the fuel-budget override. Zero, garbage, and absent all mean "keep
/// the engine default" — a zero budget would refuse every query, which is
/// never what an operator setting this variable wants.
fn query_fuel_budget_override(raw: Option<&str>) -> Option<u64> {
    raw.and_then(|value| value.trim().replace('_', "").parse::<u64>().ok())
        .filter(|budget| *budget > 0)
}

thread_local! {
    static DRIVER: RefCell<Option<Runtime>> = const { RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    static READER_OPEN_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reader_open_count() -> u64 {
    READER_OPEN_COUNT.with(std::cell::Cell::get)
}

#[cfg(test)]
thread_local! {
    /// Same-invocation A/B switch: project on the calling thread, as the
    /// bridge did before [`project_cass_documents`] moved to the rayon pool.
    static SERIAL_PROJECTION_FOR_AB: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Select the serial (incumbent) projection for this thread's bridge calls.
#[cfg(test)]
pub(crate) fn set_serial_projection_for_ab(serial: bool) {
    SERIAL_PROJECTION_FOR_AB.with(|flag| flag.set(serial));
}

/// Project a batch onto the CASS schema, in input order.
///
/// `to_schema_document` (edge-ngram, prefix and preview columns, the document
/// identity, owned column copies) is a pure function of its one document, so
/// the batch is projected on the rayon pool instead of serially on the writer
/// thread, which a full rebuild otherwise spends between the engine's parallel
/// accumulate waves. The indexed `collect` keeps input order: the engine
/// receives the same documents in the same order.
pub(crate) fn project_cass_documents(documents: &[QuillCassDocument]) -> Vec<SchemaDocument> {
    #[cfg(test)]
    if SERIAL_PROJECTION_FOR_AB.with(std::cell::Cell::get) {
        return documents
            .iter()
            .map(legacy_v9::to_schema_document)
            .collect();
    }
    documents
        .par_iter()
        .map(legacy_v9::to_schema_document)
        .collect()
}

/// [`project_cass_documents`] for borrowed documents. Each owned form lives
/// only for its own projection, so the batch is never materialized twice.
pub(crate) fn project_cass_document_refs(documents: &[CassDocumentRef<'_>]) -> Vec<SchemaDocument> {
    #[cfg(test)]
    if SERIAL_PROJECTION_FOR_AB.with(std::cell::Cell::get) {
        let owned: Vec<QuillCassDocument> = documents.iter().map(owned_cass_document).collect();
        return project_cass_documents(&owned);
    }
    documents
        .par_iter()
        .map(|document| legacy_v9::to_schema_document(&owned_cass_document(document)))
        .collect()
}

fn owned_cass_document(document: &CassDocumentRef<'_>) -> QuillCassDocument {
    QuillCassDocument {
        agent: document.agent.to_owned(),
        workspace: document.workspace.map(str::to_owned),
        workspace_original: document.workspace_original.map(str::to_owned),
        source_path: document.source_path.to_owned(),
        msg_idx: document.msg_idx,
        created_at: document.created_at,
        title: document.title.map(str::to_owned),
        content: document.content.to_owned(),
        source_id: document.source_id.to_owned(),
        origin_kind: document.origin_kind.to_owned(),
        origin_host: document.origin_host.map(str::to_owned),
        conversation_id: document.conversation_id,
    }
}

pub(crate) fn shutdown_driver() -> bool {
    DRIVER
        .with(|slot| slot.borrow_mut().take())
        .is_none_or(|runtime| runtime.shutdown_timeout(std::time::Duration::from_secs(30)))
}

/// Drive one Quill future to completion on the calling thread.
///
/// The closure receives a per-call [`Cx`]. A fresh `Cx` per bridge call is
/// deliberate: a `Cx` carries cancellation and deadline state scoped to one
/// request, and reusing one across independent engine calls would let an
/// earlier cancellation silently poison a later unrelated call.
///
/// Runtime startup is the outer result; an engine result in `T` keeps its
/// concrete error type for the caller's existing recovery classification.
fn drive<T, F>(call: impl FnOnce(Cx) -> F) -> Result<T>
where
    F: Future<Output = T>,
{
    drive_with_runtime_builder(RuntimeBuilder::current_thread, call)
}

/// Build lazily so cached calls do not allocate another runtime configuration.
/// A startup refusal leaves the slot empty and never invokes the operation.
/// Tests exercise this path with a real OS worker-stack allocation failure.
fn drive_with_runtime_builder<T, F>(
    builder: impl FnOnce() -> RuntimeBuilder,
    call: impl FnOnce(Cx) -> F,
) -> Result<T>
where
    F: Future<Output = T>,
{
    let runtime = match DRIVER.with(|slot| slot.borrow_mut().take()) {
        Some(runtime) => runtime,
        None => builder().build().map_err(|error| {
            let diagnostic = format!(
                "initializing the Quill sync-bridge runtime: {error}; \
                 check available memory and process/thread limits, then retry"
            );
            anyhow::Error::new(error).context(diagnostic)
        })?,
    };
    // Restore the runtime on the way out even if the driven future panics.
    //
    // The slot is TAKEN for the duration of the call so a reentrant bridge call
    // finds it empty and builds its own runtime instead of re-entering
    // `block_on` on this one. That take must be paired with a put-back on every
    // exit path: with a plain sequential restore, a panic escaping `block_on`
    // would unwind past it and leave the slot permanently empty, so every later
    // call on this thread would build a fresh runtime. Not a correctness bug —
    // a fresh runtime is always valid — but it silently converts a cached
    // runtime into a per-call allocation for the rest of the thread's life.
    struct RestoreOnDrop(Option<Runtime>);
    impl Drop for RestoreOnDrop {
        fn drop(&mut self) {
            if let Some(runtime) = self.0.take() {
                DRIVER.with(|slot| {
                    let mut slot = slot.borrow_mut();
                    // Only reclaim the slot if it is still empty: a reentrant
                    // call may have built and parked its own runtime while this
                    // one was driving, and clobbering it would drop a live
                    // runtime that an outer frame is still using.
                    if slot.is_none() {
                        *slot = Some(runtime);
                    }
                });
            }
        }
    }

    // The guard OWNS the runtime across the call, so an unwind runs its Drop
    // with the runtime still in hand. Setting the guard after `block_on`
    // returns would be pointless: a panic unwinds before that assignment and
    // drops the runtime instead of parking it.
    let guard = RestoreOnDrop(Some(runtime));
    let output = guard
        .0
        .as_ref()
        .expect("sync-bridge runtime is present for the duration of the call")
        .block_on(async {
            let cx = Cx::for_request();
            call(cx).await
        });
    drop(guard);
    Ok(output)
}

/// Refresh a reader to the latest published snapshot.
///
/// The Tantivy incumbent called `IndexReader::reload`, which re-mmaps the
/// directory. A Quill reader is bound to the snapshot it opened, and `refresh`
/// rebinds it to the current publication; it reports whether the binding
/// actually moved.
///
/// # Errors
///
/// Returns an error when the current publication cannot be opened.
pub fn refresh_reader(reader: &QuillSearchIndex) -> Result<bool> {
    drive(|cx| async move { reader.refresh(&cx).await })?
        .map_err(|error| anyhow!("refreshing the Quill CASS reader: {error}"))
}

/// Refresh a reader in place, or report that its directory was republished.
///
/// A lexical rebuild publishes by exchanging the whole index directory
/// (`publish_staged_lexical_index`: `cass index --full`, forget, dedup, agent
/// purge, the background repair). The path then holds a new index whose
/// MANIFEST generations restart, and read-only catch-up refuses it as a
/// generation regression, a reused generation, or a watermark rollback. A
/// long-lived reader would fail every later search. `Ok(None)` is an in-place
/// refresh; `Ok(Some(reason))` means the path must be opened again.
///
/// # Errors
///
/// Returns an error when the current publication cannot be read for any
/// other reason.
pub fn refresh_reader_or_detect_republish(reader: &QuillSearchIndex) -> Result<Option<String>> {
    use frankensearch::quill::{QuillIndexError, SnapshotError};
    match drive(|cx| async move { reader.refresh(&cx).await })? {
        Ok(_) => Ok(None),
        Err(QuillIndexError::Snapshot(
            error @ (SnapshotError::KeeperGenerationRegression { .. }
            | SnapshotError::KeeperGenerationCollision { .. }
            | SnapshotError::KeeperTransition { .. }),
        )) => Ok(Some(error.to_string())),
        Err(error) => Err(anyhow!("refreshing the Quill CASS reader: {error}")),
    }
}

/// One ranked hit from a Quill lexical search.
///
/// Replaces the incumbent's `LexicalDocHit`, whose `doc_address` was a Tantivy
/// `(segment_ord, segment_doc_id)` pair. Quill addresses a document by its
/// snapshot-global id, and additionally carries the external document id, so a
/// consumer that only needs identity never has to touch stored fields at all.
#[derive(Debug, Clone, PartialEq)]
pub struct QuillLexicalDocHit {
    /// BM25 relevance score.
    pub bm25_score: f32,
    /// Zero-based rank within the returned page.
    pub rank: usize,
    /// Snapshot-global document id, used to read stored columns back.
    pub global_docid: u32,
    /// External document identity, as minted by
    /// [`frankensearch::quill::cass::legacy_v9::cass_document_identity`].
    ///
    /// Deliberately NOT documented as a literal format string: the shape is the
    /// engine's to define and it has already changed once (it was
    /// `"{source_id}#{msg_idx}"` until that proved non-unique — one `source_id`
    /// covers every locally discovered conversation, so message 0 of each
    /// collided). Treat it as an opaque identity; if you need the parts, read
    /// the stored columns rather than parsing this.
    pub document_id: String,
}

/// One page of Quill lexical results.
#[derive(Debug, Clone, PartialEq)]
pub struct QuillLexicalPage {
    /// Ranked hits for the requested page.
    pub hits: Vec<QuillLexicalDocHit>,
    /// Exact match count when it was requested and computed.
    pub total_count: Option<usize>,
    /// Live document count in the searched snapshot.
    pub doc_count: usize,
}

/// Execute one already-parsed query against `reader`.
///
/// `exact_count` is the caller's decision, not the engine's: computing an exact
/// total over a large index costs a full scan, so the caller decides when that
/// is worth paying for and this reports `None` otherwise.
///
/// # Errors
///
/// Returns an error when execution, scoring, or collection fails.
pub fn search_paginated(
    reader: &QuillSearchIndex,
    query: &frankensearch::quill::query::Query,
    limit: usize,
    offset: usize,
    exact_count: bool,
) -> Result<QuillLexicalPage> {
    let result = drive(|cx| async move {
        reader.search_preparsed_paginated(&cx, query, limit, offset, exact_count)
    })?
    .map_err(|error| {
        // Preserve the engine type for recovery admission, while retaining the
        // full outer display for CLI callers that do not print the cause chain.
        let diagnostic = format!("executing a Quill lexical query: {error}");
        anyhow::Error::new(error).context(diagnostic)
    })?;
    Ok(QuillLexicalPage {
        hits: result
            .hits
            .iter()
            .enumerate()
            .map(|(rank, hit)| QuillLexicalDocHit {
                bm25_score: hit.score,
                rank,
                global_docid: hit.global_docid,
                document_id: hit.document_id.clone(),
            })
            .collect(),
        total_count: result
            .total_count
            .map(|count| usize::try_from(count).unwrap_or(usize::MAX)),
        doc_count: usize::try_from(result.doc_count).unwrap_or(usize::MAX),
    })
}

/// Read one stored text column for a hit, if the column holds anything.
///
/// # Errors
///
/// Returns an error when the snapshot cannot be proven readable.
pub fn stored_text(
    reader: &QuillSearchIndex,
    field_ord: u16,
    global_docid: u32,
) -> Result<Option<String>> {
    let Some(bytes) = reader.stored_field_value(field_ord, global_docid)? else {
        return Ok(None);
    };
    // A stored text column holds its source UTF-8 bytes. Invalid UTF-8 here
    // would mean the column was written by something other than this schema's
    // ingest, so report it rather than lossily substituting replacement chars.
    Ok(Some(String::from_utf8(bytes).map_err(|error| {
        anyhow!("stored column {field_ord} for doc {global_docid} is not UTF-8: {error}")
    })?))
}

/// Read one stored numeric column as `i64`.
///
/// Scribe writes a stored numeric column as exactly eight little-endian bytes,
/// so anything else means the column was written by a different schema — that
/// is reported rather than silently truncated.
///
/// # Errors
///
/// Returns an error when the snapshot cannot be proven readable or the column
/// is not eight bytes wide.
pub fn stored_i64(
    reader: &QuillSearchIndex,
    field_ord: u16,
    global_docid: u32,
) -> Result<Option<i64>> {
    Ok(stored_numeric_bytes(reader, field_ord, global_docid)?.map(i64::from_le_bytes))
}

/// Read one stored numeric column as `u64`.
///
/// # Errors
///
/// Identical to [`stored_i64`].
pub fn stored_u64(
    reader: &QuillSearchIndex,
    field_ord: u16,
    global_docid: u32,
) -> Result<Option<u64>> {
    Ok(stored_numeric_bytes(reader, field_ord, global_docid)?.map(u64::from_le_bytes))
}

fn stored_numeric_bytes(
    reader: &QuillSearchIndex,
    field_ord: u16,
    global_docid: u32,
) -> Result<Option<[u8; 8]>> {
    let Some(bytes) = reader.stored_field_value(field_ord, global_docid)? else {
        return Ok(None);
    };
    let width = bytes.len();
    Ok(Some(<[u8; 8]>::try_from(bytes.as_slice()).map_err(
        |_| {
            anyhow!(
                "stored numeric column {field_ord} for doc {global_docid} is {width} bytes, not 8"
            )
        },
    )?))
}

/// Build a snippet generator for the content field from a query's terms.
///
/// The incumbent built its generator from a Tantivy query and rendered against
/// a retrieved `TantivyDocument`. Quill's generator is compiled from terms and
/// renders against source text, which suits this caller better: it already
/// hydrates content per hit, so no second document fetch is needed.
///
/// Term weights are derived from document frequency, and this supplies `1` for
/// every term rather than a real per-term count. Frequency only steers *which*
/// window is chosen among candidates — a uniform weight can pick a different
/// but still valid window, and never changes which terms are highlighted.
/// Passing `0` would silently drop the term entirely, so `1` is the correct
/// floor here.
#[must_use]
pub fn content_snippet_generator(
    terms: &[String],
    config: frankensearch::quill::SnippetConfig,
) -> frankensearch::quill::SnippetGenerator {
    use frankensearch::quill::{SnippetGenerator, SnippetTerm, schema::Analyzer};
    SnippetGenerator::new(
        Analyzer::CassHyphenNormalize,
        terms
            .iter()
            .filter(|term| !term.is_empty())
            .map(|term| SnippetTerm::new(term.clone(), 1)),
        config,
    )
}

/// Open a read-only CASS-schema reader on `path`.
///
/// The Tantivy incumbent took a `ReloadPolicy` here because a Tantivy reader
/// watches its directory and reloads. A Quill reader is bound to the published
/// snapshot it opened, so freshness is a matter of reopening rather than of
/// policy — there is no equivalent knob, and callers that want newer data open
/// again.
///
/// # Errors
///
/// Returns an error when the published snapshot cannot be opened.
pub fn open_cass_reader(path: &Path) -> Result<QuillSearchIndex> {
    #[cfg(test)]
    READER_OPEN_COUNT.with(|count| count.set(count.get() + 1));
    drive(|cx| {
        let path = path.to_path_buf();
        async move {
            QuillSearchIndex::open_with_schema(&cx, path, CASS_SEMANTIC_SCHEMA, cass_quill_config())
                .await
        }
    })?
    .map_err(|error| anyhow!("opening Quill CASS reader at {}: {error}", path.display()))
}

/// Admit and retain a native CASS snapshot for exact document verification.
/// Like a search-reader open, this authenticates the manifest and every live
/// segment. Keeping this owner lets callers validate and inspect one generation
/// without opening and hashing that generation a second time.
/// The native CASS schema is checked here; the CASS `schema_hash.json` sidecar
/// remains part of the higher-level standard lexical contract.
///
/// # Errors
///
/// Returns an error for an unreadable manifest, native schema, or live segment.
pub fn open_cass_snapshot(path: &Path) -> Result<Arc<KeeperSnapshot>> {
    #[cfg(test)]
    READER_OPEN_COUNT.with(|count| count.set(count.get() + 1));
    KeeperSnapshot::open(path, CASS_SEMANTIC_SCHEMA)
        .map(Arc::new)
        .with_context(|| format!("opening Quill CASS snapshot at {}", path.display()))
}

/// [`open_cass_reader`] with its own query-fuel ceiling, for tests that need a
/// query to run out of fuel without a process-wide environment variable.
#[cfg(test)]
pub(crate) fn open_cass_reader_with_query_fuel_budget(
    path: &Path,
    query_fuel_budget: u64,
) -> Result<QuillSearchIndex> {
    drive(|cx| {
        let path = path.to_path_buf();
        async move {
            QuillSearchIndex::open_with_schema(
                &cx,
                path,
                CASS_SEMANTIC_SCHEMA,
                QuillConfig {
                    query_fuel_budget,
                    ..cass_quill_config()
                },
            )
            .await
        }
    })?
    .map_err(|error| anyhow!("opening Quill CASS reader at {}: {error}", path.display()))
}

/// File name pattern of one published Quill segment inside an index directory.
const QUILL_SEGMENT_FILE_PREFIX: &str = "seg-";
const QUILL_SEGMENT_FILE_SUFFIX: &str = ".fslx";

/// Live segment count of a published Quill index, from the engine's own
/// reader — the number a query actually pays for. Costs an engine open, so
/// it belongs on surfaces that may spend (`doctor`, tests), not on
/// `status`/`health`, which report [`segment_file_count`] instead. Folded
/// inputs stay on disk for a while after a merge, so the two can differ.
#[must_use]
pub fn live_segment_count(path: &Path) -> Option<usize> {
    published_manifest_path(path)?;
    open_cass_reader(path)
        .ok()
        .and_then(|reader| reader.segment_count().ok())
}

/// Segment-file count above which `doctor` reports segment pressure (#441).
/// Eight times the bounded-merge threshold: the post-run maintenance pass
/// folds runs above the threshold, so a generation this far past it either
/// predates the maintenance pass (a v0.7.1 archive) or is not being folded,
/// and one `cass index --full` consolidates it.
pub const CASS_SEGMENT_PRESSURE_FILES: usize = 8 * CASS_MERGE_SEGMENT_THRESHOLD;

/// Number of segment files in a Quill index directory, from directory
/// metadata alone — no engine open, no manifest parse.
///
/// This is the observation-surface cousin of [`QuillCassIndex::segment_count`]
/// (#441, WS-B.1a): `status`/`health` must never open the engine, but an
/// operator still needs to see an archive that has fragmented into hundreds
/// of segments. Files on disk can briefly exceed the manifest's live segment
/// count (a merge publishes before the folded inputs are removed), so this is
/// a truthful upper bound labeled as such, not the live count. Returns `None`
/// when the directory is not a Quill index.
#[must_use]
pub fn segment_file_count(path: &Path) -> Option<usize> {
    published_manifest_path(path)?;
    let entries = std::fs::read_dir(path).ok()?;
    Some(
        entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .filter(|entry| {
                entry.file_name().to_str().is_some_and(|name| {
                    name.starts_with(QUILL_SEGMENT_FILE_PREFIX)
                        && name.ends_with(QUILL_SEGMENT_FILE_SUFFIX)
                })
            })
            .count(),
    )
}

/// Live-document accounting for a published Quill generation, read from the
/// engine's MANIFEST alone (GH #457).
///
/// Every segment record in a Quill MANIFEST carries its live-at-seal
/// `doc_count` and the generation's tombstone set for that segment, so the
/// number of documents a query can actually return is
/// `Σ (doc_count − tombstones)`. No segment file is opened, mapped or hashed,
/// which keeps this cheap enough for `status`, `health` and
/// `search --robot-meta`, none of which may spend an engine open.
///
/// This is the count a hollow generation cannot hide behind: the cass
/// generation manifest and the rebuild checkpoint both record what a rebuild
/// *published*, while this reads what the engine currently *serves*.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuillManifestLiveDocs {
    /// Documents that survive the generation's tombstones.
    pub live_docs: u64,
    /// Documents sealed into the referenced segments before any tombstoning.
    pub sealed_docs: u64,
    /// Tombstoned documents across every referenced segment.
    pub tombstones: u64,
    /// Segments the MANIFEST references (the count a query pays for).
    pub segments: usize,
    /// Monotone publication generation of the MANIFEST that was read.
    pub generation: u64,
    /// Which durable slot the counts came from.
    pub source: QuillManifestSource,
}

/// The durable MANIFEST slot a read served: the engine's read-only two-slot
/// recovery (`frankensearch::quill::ManifestSource`) as the readiness surfaces
/// name it. Ordered by severity, so a federated bundle reports its worst shard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum QuillManifestSource {
    /// `MANIFEST` is valid: the newest publish is served.
    Current,
    /// `MANIFEST` is absent, as in a publish's crash window between its two
    /// renames, so `MANIFEST.prev` is served.
    PreviousAfterMissingCurrent,
    /// `MANIFEST` exists but fails validation, so the one-publish-older
    /// generation in `MANIFEST.prev` is served. cass builds Quill without
    /// durability sidecars, so nothing on disk reconstructs the newest
    /// publish: a writer open only retires the corrupt slot, and a rebuild
    /// from the canonical database is the repair.
    PreviousAfterCorruptCurrent,
}

impl QuillManifestSource {
    /// Stable robot-surface spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::PreviousAfterMissingCurrent => "previous_after_missing_current",
            Self::PreviousAfterCorruptCurrent => "previous_after_corrupt_current",
        }
    }

    fn from_engine(source: frankensearch::quill::ManifestSource) -> Self {
        use frankensearch::quill::ManifestSource;
        match source {
            // `load_manifest_pair` reads a directory and never reports the
            // owned-buffer genesis snapshot, which is current by definition.
            ManifestSource::Current | ManifestSource::InMemory => Self::Current,
            ManifestSource::PreviousAfterMissingCurrent => Self::PreviousAfterMissingCurrent,
            ManifestSource::PreviousAfterCorruptCurrent => Self::PreviousAfterCorruptCurrent,
        }
    }
}

/// Read [`QuillManifestLiveDocs`] for the Quill index at `path`.
///
/// `None` when the directory holds no decodable MANIFEST slot (an absent or
/// corrupt generation is reported by the readiness surfaces on their own).
#[must_use]
pub fn manifest_live_doc_count(path: &Path) -> Option<QuillManifestLiveDocs> {
    let loaded = frankensearch::quill::load_manifest_pair(path).ok()?;
    let manifest = &loaded.manifest;
    let mut live_docs = 0_u64;
    let mut sealed_docs = 0_u64;
    let mut tombstones = 0_u64;
    for segment in &manifest.segments {
        let sealed = u64::from(segment.doc_count);
        let live = u64::from(segment.live_doc_count());
        sealed_docs = sealed_docs.saturating_add(sealed);
        live_docs = live_docs.saturating_add(live);
        tombstones = tombstones.saturating_add(sealed.saturating_sub(live));
    }
    Some(QuillManifestLiveDocs {
        live_docs,
        sealed_docs,
        tombstones,
        segments: manifest.segments.len(),
        generation: manifest.generation,
        source: QuillManifestSource::from_engine(loaded.source),
    })
}

/// On-disk footprint of one Quill index directory, split by what a full
/// rebuild has to reproduce versus what the engine reclaims on its own (#453).
///
/// A concat merge publishes its output and drops the folded inputs from the
/// MANIFEST, but the input files stay on disk until the engine's writer-open
/// garbage sweep has seen them unreferenced by both durable slots for a full
/// grace period (`frankensearch_quill::DEFAULT_GARBAGE_GRACE`). Those files
/// are not part of the index a rebuild rewrites, so the headroom preflight
/// must not double them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QuillDirectoryFootprint {
    /// Bytes of the segment files the current MANIFEST references, plus every
    /// other regular file in the directory (MANIFEST slots, lock record,
    /// repair sidecars, staged temporaries).
    pub live_bytes: u64,
    /// Bytes of `seg-*.fslx` files the current MANIFEST no longer references
    /// (merge-folded inputs awaiting the engine sweep) and of their
    /// `.retired` receipts.
    pub retired_bytes: u64,
    /// Number of unreferenced `seg-*.fslx` files behind `retired_bytes`.
    pub retired_segment_files: usize,
}

/// Canonical file name of a Quill segment, as the engine writes it.
fn canonical_segment_file_name(segment_id: u64) -> String {
    format!("{QUILL_SEGMENT_FILE_PREFIX}{segment_id:016x}{QUILL_SEGMENT_FILE_SUFFIX}")
}

/// Suffix of the engine's per-segment retirement receipt (`seg-<id>.fslx.retired`).
const QUILL_RETIREMENT_RECEIPT_SUFFIX: &str = ".retired";

/// Split one Quill index directory's regular files into live and retired
/// bytes by reading the published MANIFEST (no engine open, no segment I/O).
///
/// Returns `None` when `path` is not a Quill index or its MANIFEST cannot be
/// read, so a caller sizing storage falls back to counting everything as
/// live: an unreadable manifest is a reason to be conservative, never to
/// call bytes reclaimable. Only direct children are inspected; a Quill index
/// directory is flat.
#[must_use]
pub fn quill_directory_footprint(path: &Path) -> Option<QuillDirectoryFootprint> {
    published_manifest_path(path)?;
    let loaded = frankensearch::quill::load_manifest_pair(path).ok()?;
    let live_segments: std::collections::HashSet<String> = loaded
        .manifest
        .segments
        .iter()
        .map(|segment| canonical_segment_file_name(segment.segment_id))
        .collect();
    let mut footprint = QuillDirectoryFootprint::default();
    for entry in std::fs::read_dir(path).ok()?.filter_map(Result::ok) {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            footprint.live_bytes = footprint.live_bytes.saturating_add(metadata.len());
            continue;
        };
        let is_segment = name.starts_with(QUILL_SEGMENT_FILE_PREFIX)
            && name.ends_with(QUILL_SEGMENT_FILE_SUFFIX);
        let is_receipt = name
            .strip_suffix(QUILL_RETIREMENT_RECEIPT_SUFFIX)
            .is_some_and(|base| {
                base.starts_with(QUILL_SEGMENT_FILE_PREFIX)
                    && base.ends_with(QUILL_SEGMENT_FILE_SUFFIX)
            });
        if is_segment && !live_segments.contains(name) {
            footprint.retired_bytes = footprint.retired_bytes.saturating_add(metadata.len());
            footprint.retired_segment_files += 1;
        } else if is_receipt {
            footprint.retired_bytes = footprint.retired_bytes.saturating_add(metadata.len());
        } else {
            footprint.live_bytes = footprint.live_bytes.saturating_add(metadata.len());
        }
    }
    Some(footprint)
}

/// Field handles for the compiled CASS schema.
///
/// The Tantivy incumbent resolved these from a runtime schema read, because a
/// Tantivy `Field` is an opaque handle minted when the schema is built. Quill
/// field ordinals are fixed by the compiled `CASS_SEMANTIC_SCHEMA`, so this is
/// a constant table rather than a lookup — there is no failure mode where a
/// field is missing, and `conversation_id` is no longer `Option` because the
/// compiled schema always carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuillCassFields {
    pub agent: u16,
    pub workspace: u16,
    pub workspace_original: u16,
    pub source_path: u16,
    pub msg_idx: u16,
    pub created_at: u16,
    pub title: u16,
    pub content: u16,
    pub title_prefix: u16,
    pub content_prefix: u16,
    pub preview: u16,
    pub source_id: u16,
    pub origin_kind: u16,
    pub origin_host: u16,
    pub conversation_id: u16,
}

impl QuillCassFields {
    /// The pinned ordinals of the compiled CASS schema.
    #[must_use]
    pub const fn compiled() -> Self {
        use frankensearch::quill::cass::field;
        Self {
            agent: field::AGENT,
            workspace: field::WORKSPACE,
            workspace_original: field::WORKSPACE_ORIGINAL,
            source_path: field::SOURCE_PATH,
            msg_idx: field::MSG_IDX,
            created_at: field::CREATED_AT,
            title: field::TITLE,
            content: field::CONTENT,
            title_prefix: field::TITLE_PREFIX,
            content_prefix: field::CONTENT_PREFIX,
            preview: field::PREVIEW,
            source_id: field::SOURCE_ID,
            origin_kind: field::ORIGIN_KIND,
            origin_host: field::ORIGIN_HOST,
            conversation_id: field::CONVERSATION_ID,
        }
    }
}

impl Default for QuillCassFields {
    fn default() -> Self {
        Self::compiled()
    }
}

/// A Quill-backed CASS lexical index with a synchronous API.
///
/// Mirrors the surface `CassTantivyIndex` exposed so the calling layer keeps its
/// existing shape across the engine swap.
pub struct QuillCassIndex {
    index: QuillIndex,
    directory: PathBuf,
    /// Epoch milliseconds of the last compaction, 0 when never compacted.
    last_merge_ts: i64,
    /// GH #446: liveness sink for the stall watchdog. `None` outside an
    /// indexing run (searches, tests, tools) — no thread, no ticks.
    liveness: Option<EngineLivenessProbe>,
}

/// Shared shape of every liveness callback (the indexer passes
/// `IndexingProgress::tick_activity`).
pub type EngineHeartbeat = Arc<dyn Fn() + Send + Sync>;

/// How often the sampler looks for engine progress while an opaque engine call
/// is running. Well inside the watchdog's 120 s detect window.
const ENGINE_LIVENESS_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
/// Minimum process CPU time consumed within one sample interval for the
/// interval to count as work. A wedged process (workers parked on futexes,
/// #413) burns microseconds per second; a sealing/merging engine burns most
/// of a core.
const ENGINE_LIVENESS_MIN_CPU_ADVANCE: Duration = Duration::from_millis(100);

/// GH #446: liveness ticks from inside the Quill sink.
///
/// The stall watchdog's only signals are `phase`/`current`/`activity`, and
/// nothing on the sink side of the phase-2 rebuild pipeline used to move any
/// of them: a Quill commit on a multi-million-message archive is minutes of
/// scribe seal + segment build + merge + durable publish, the producer is
/// parked on pipeline budget the whole time, and the pipeline counters stay
/// byte-identical — a healthy 66-minute rebuild logged 12 abort-eligible
/// `stall_detected` windows and, with the default 300 s abort, exit 70.
///
/// The engine exposes no intra-commit callback, so the probe measures the
/// commit's *observable* work instead of granting a phase-shaped grace:
///
/// 1. every accumulate call (a batch of documents admitted into the scribe)
///    ticks synchronously — that is real, completed work;
/// 2. while an opaque engine call (commit / merge / compact) runs, a sampler
///    thread ticks once per interval in which EITHER the index directory's
///    byte footprint grew (segment files being written) OR the process
///    consumed at least [`ENGINE_LIVENESS_MIN_CPU_ADVANCE`] of CPU (a
///    CPU-bound seal or merge stretch between writes).
///
/// Liveness stays honest: a wedged engine call — parked threads, no writes,
/// no CPU — advances neither signal, the counters freeze exactly as before,
/// and the watchdog still aborts (#413 detection preserved). The sampler
/// sleeps while no engine call is in flight and exits when the index is
/// dropped.
struct EngineLivenessProbe {
    armed: Arc<AtomicBool>,
    /// Dropping this sender disconnects the sampler's wait, so the probe's
    /// drop returns at once instead of after the rest of a sample interval.
    stop: Option<std::sync::mpsc::Sender<()>>,
    heartbeat: EngineHeartbeat,
    sampler: Option<std::thread::JoinHandle<()>>,
}

impl EngineLivenessProbe {
    fn spawn(targets: Vec<PathBuf>, heartbeat: EngineHeartbeat) -> Self {
        let armed = Arc::new(AtomicBool::new(false));
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let sampler = {
            let armed = Arc::clone(&armed);
            let heartbeat = Arc::clone(&heartbeat);
            std::thread::Builder::new()
                .name("cass-quill-liveness".to_string())
                .spawn(move || {
                    let mut tracker = EngineLivenessTracker::default();
                    // A plain sleep here made every probe drop wait out the
                    // rest of a whole interval: one second per storage open
                    // and Quill index drop, two in every `cass index`. The
                    // probe's drop disconnects the channel, ending the wait.
                    while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                        stopped.recv_timeout(ENGINE_LIVENESS_SAMPLE_INTERVAL)
                    {
                        if !armed.load(Ordering::Relaxed) {
                            // Forget the previous op's baseline so the first
                            // sample of the next op is a fresh comparison.
                            tracker = EngineLivenessTracker::default();
                            continue;
                        }
                        let sample = EngineLivenessSample::capture(&targets);
                        if tracker.observe(sample) {
                            heartbeat();
                        }
                    }
                })
                .ok()
        };
        Self {
            armed,
            stop: Some(stop),
            heartbeat,
            sampler,
        }
    }

    /// Run one opaque engine call with the sampler armed.
    fn during<T>(&self, op: impl FnOnce() -> T) -> T {
        self.armed.store(true, Ordering::Relaxed);
        let result = op();
        self.armed.store(false, Ordering::Relaxed);
        result
    }
}

impl Drop for EngineLivenessProbe {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(sampler) = self.sampler.take() {
            // The disconnected channel wakes the sampler at once; joining
            // bounds the thread's lifetime to the index's without blocking a
            // drop on a stuck heartbeat callback.
            if std::thread::current().id() != sampler.thread().id() {
                drop(sampler.join());
            }
        }
    }
}

/// One observation of the two engine-progress signals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EngineLivenessSample {
    /// Total bytes of regular files under the index directory (plus file
    /// count, so a size-neutral rename/replace still registers).
    pub directory_footprint: (u64, u64),
    /// Process user+system CPU time; `None` where unavailable.
    pub process_cpu_time: Option<Duration>,
}

impl EngineLivenessSample {
    fn capture(targets: &[PathBuf]) -> Self {
        Self {
            directory_footprint: watch_target_footprint(targets),
            process_cpu_time: process_cpu_time(),
        }
    }
}

/// Summed `(bytes, files)` over every watch target: a directory contributes
/// its whole recursive footprint, a plain file contributes itself, and a
/// missing path contributes nothing.
fn watch_target_footprint(targets: &[PathBuf]) -> (u64, u64) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    for target in targets {
        let Ok(metadata) = std::fs::metadata(target) else {
            continue;
        };
        if metadata.is_dir() {
            let (dir_bytes, dir_files) = directory_footprint(target);
            bytes = bytes.saturating_add(dir_bytes);
            files = files.saturating_add(dir_files);
        } else if metadata.is_file() {
            bytes = bytes.saturating_add(metadata.len());
            files = files.saturating_add(1);
        }
    }
    (bytes, files)
}

/// GH #450: run one opaque, potentially very long blocking call — a
/// frankensqlite open that may perform a multi-gigabyte migration repair — with
/// the same honest liveness sampler the Quill sink uses (see
/// [`EngineLivenessProbe`]).
///
/// `targets` are the files/directories whose byte footprint counts as evidence
/// of work (for a storage open: the database and its sidecars). `heartbeat` is
/// called at most once per sample interval, and only in an interval where the
/// footprint grew or the process burned CPU — so a genuinely wedged call still
/// posts no progress and the stall watchdog still fires.
pub(crate) fn run_with_liveness_ticks<T>(
    targets: Vec<PathBuf>,
    heartbeat: EngineHeartbeat,
    op: impl FnOnce() -> T,
) -> T {
    let probe = EngineLivenessProbe::spawn(targets, heartbeat);
    probe.during(op)
}

/// Pure decision core of the sampler: compares consecutive samples and says
/// whether the interval showed engine work. Unit-tested without threads.
#[derive(Debug, Default)]
pub(crate) struct EngineLivenessTracker {
    previous: Option<EngineLivenessSample>,
}

impl EngineLivenessTracker {
    /// Returns `true` when `sample` shows progress relative to the previous
    /// one: the directory footprint changed, or CPU advanced by at least
    /// [`ENGINE_LIVENESS_MIN_CPU_ADVANCE`]. The first sample of an op only
    /// establishes the baseline.
    pub(crate) fn observe(&mut self, sample: EngineLivenessSample) -> bool {
        let Some(previous) = self.previous.replace(sample) else {
            return false;
        };
        if sample.directory_footprint != previous.directory_footprint {
            return true;
        }
        match (previous.process_cpu_time, sample.process_cpu_time) {
            (Some(before), Some(now)) => {
                now.saturating_sub(before) >= ENGINE_LIVENESS_MIN_CPU_ADVANCE
            }
            _ => false,
        }
    }
}

/// `(bytes, files)` for every regular file under `directory`, recursively.
/// Best-effort: unreadable entries are skipped, never fatal.
fn directory_footprint(directory: &Path) -> (u64, u64) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    let mut pending = vec![directory.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                pending.push(entry.path());
            } else if file_type.is_file()
                && let Ok(metadata) = entry.metadata()
            {
                bytes = bytes.saturating_add(metadata.len());
                files = files.saturating_add(1);
            }
        }
    }
    (bytes, files)
}

/// Process user+system CPU time via `getrusage(RUSAGE_SELF)`.
///
/// Unavoidable FFI (AGENTS.md): there is no safe std API for process CPU
/// time, and the daemon's `resource.rs` takes the same allow for its POSIX
/// calls.
#[cfg(unix)]
#[allow(unsafe_code)]
fn process_cpu_time() -> Option<Duration> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: `getrusage(RUSAGE_SELF, ptr)` writes a fully initialized
    // `rusage` into the caller-owned buffer on success (return 0), retains
    // no pointer, and touches nothing else.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: rc == 0 guarantees the kernel initialized the whole struct.
    let usage = unsafe { usage.assume_init() };
    let timeval_to_duration = |tv: libc::timeval| {
        Duration::from_secs(u64::try_from(tv.tv_sec).unwrap_or(0))
            + Duration::from_micros(u64::try_from(tv.tv_usec).unwrap_or(0))
    };
    Some(timeval_to_duration(usage.ru_utime) + timeval_to_duration(usage.ru_stime))
}

#[cfg(not(unix))]
fn process_cpu_time() -> Option<Duration> {
    None
}

impl QuillCassIndex {
    /// Open an existing CASS-schema index, creating it when absent.
    ///
    /// # Errors
    ///
    /// Returns an error when the directory cannot be created or the index
    /// cannot be opened under the CASS schema.
    pub fn open_or_create(path: &Path) -> Result<Self> {
        Self::open_or_create_with_config(path, &cass_quill_config())
    }

    /// [`Self::open_or_create`] under an explicit engine configuration; tests
    /// use it to isolate one knob against the engine's own behaviour.
    fn open_or_create_with_config(path: &Path, config: &QuillConfig) -> Result<Self> {
        std::fs::create_dir_all(path)?;
        let directory = path.to_path_buf();
        // Create ONLY when the directory holds no published manifest, in either
        // of its two names (see `published_manifest_path`).
        //
        // The obvious spelling — try `open_with_schema`, fall back to
        // `create_with_schema` on any error — is wrong: it converts every open
        // failure into "make a new index", so a corrupt manifest, a permission
        // error, or a schema mismatch would all silently produce an empty index
        // in place of the real one. Deciding on the marker's presence keeps
        // "absent" separate from "broken", and lets a genuine open failure
        // propagate.
        //
        // `create_with_schema` is create-or-open-compatible, so two processes
        // racing on a fresh directory both end up with the same index rather
        // than one failing.
        let index_exists = published_manifest_path(path).is_some();
        let index = drive(|cx| {
            let directory = directory.clone();
            let config = config.clone();
            async move {
                if index_exists {
                    QuillIndex::open_with_schema(&cx, directory, CASS_SEMANTIC_SCHEMA, config).await
                } else {
                    QuillIndex::create_with_schema(&cx, directory, CASS_SEMANTIC_SCHEMA, config)
                        .await
                }
            }
        })?
        .map_err(|error| {
            anyhow!(
                "{} Quill CASS index at {}: {error}",
                if index_exists { "opening" } else { "creating" },
                path.display()
            )
        })?;
        let mut index = Self {
            index,
            directory: path.to_path_buf(),
            last_merge_ts: 0,
            liveness: None,
        };
        // A freshly created index has a writer but no published manifest, so
        // nothing on disk yet announces it as an index and no reader can open
        // it. Publish the empty snapshot immediately: a caller that indexes
        // zero documents (an empty corpus, or a rebuild that finds nothing)
        // must still leave behind a readable, contract-valid index rather than
        // a directory that later reads as "no index here".
        if !index_exists {
            index.commit()?;
        }
        Ok(index)
    }

    /// GH #446: install (or, with `None`, remove) the liveness callback the
    /// sink invokes from real engine work — see [`EngineLivenessProbe`].
    /// The indexer passes `IndexingProgress::tick_activity`.
    pub fn set_heartbeat(&mut self, heartbeat: Option<EngineHeartbeat>) {
        self.liveness = heartbeat
            .map(|heartbeat| EngineLivenessProbe::spawn(vec![self.directory.clone()], heartbeat));
    }

    fn tick_heartbeat(&self) {
        if let Some(liveness) = &self.liveness {
            (liveness.heartbeat)();
        }
    }

    /// Run one opaque engine call (commit / merge / compact / accumulate)
    /// with the liveness sampler armed for its duration.
    fn with_engine_liveness<T>(&self, op: impl FnOnce() -> T) -> T {
        match &self.liveness {
            Some(liveness) => liveness.during(op),
            None => op(),
        }
    }

    /// Index one batch of CASS documents.
    ///
    /// # Errors
    ///
    /// Returns an error when admission or accumulation refuses the batch.
    pub fn add_cass_documents(&mut self, documents: &[QuillCassDocument]) -> Result<()> {
        if documents.is_empty() {
            return Ok(());
        }
        self.index_projected_documents(&project_cass_documents(documents))
    }

    /// Accumulate one non-empty batch already projected onto the CASS schema.
    fn index_projected_documents(&mut self, projected: &[SchemaDocument]) -> Result<()> {
        // Accumulation can seal a segment on budget, so it is sampled like a
        // commit; the completed batch then ticks synchronously.
        self.with_engine_liveness(|| {
            drive(|cx| {
                let index = &self.index;
                async move { index.index_schema_documents(&cx, projected).await }
            })
        })?
        .map_err(|error| {
            // Preserve the engine cause for retry classification without changing
            // the operator-facing diagnostic.
            let diagnostic = format!("indexing CASS documents into Quill: {error}");
            anyhow::Error::new(error).context(diagnostic)
        })?;
        self.tick_heartbeat();
        Ok(())
    }

    /// Upsert one batch of CASS documents under their stable identities
    /// (source id + source path + canonical conversation id + message idx).
    ///
    /// Unlike [`Self::add_cass_documents`], a document whose identity is
    /// already live REPLACES it instead of appending a duplicate — the
    /// primitive the qhiv2 / gh#382 targeted partial-prefix reconcile needs:
    /// retrying the same source set converges to exactly one live document
    /// per identity.
    ///
    /// # Errors
    ///
    /// Returns an error when admission, identity resolution, or accumulation
    /// refuses the batch.
    pub fn upsert_cass_documents(&mut self, documents: &[QuillCassDocument]) -> Result<()> {
        if documents.is_empty() {
            return Ok(());
        }
        self.upsert_projected_documents(&project_cass_documents(documents))
    }

    /// Upsert one non-empty batch already projected onto the CASS schema.
    fn upsert_projected_documents(&mut self, projected: &[SchemaDocument]) -> Result<()> {
        self.with_engine_liveness(|| {
            drive(|cx| {
                let index = &self.index;
                async move { index.upsert_schema_documents(&cx, projected).await }
            })
        })?
        .map_err(|error| {
            let diagnostic = format!("upserting CASS documents into Quill: {error}");
            anyhow::Error::new(error).context(diagnostic)
        })?;
        self.tick_heartbeat();
        Ok(())
    }

    /// Remove a bounded batch of stable CASS identities. Quill requires a
    /// committed writer for deletion, so publish any pending plain additions
    /// first. The removal publishes its own successor; these two publications
    /// are not one atomic whole-conversation replacement.
    pub fn delete_cass_document_ids(&mut self, document_ids: &[String]) -> Result<()> {
        if document_ids.is_empty() {
            return Ok(());
        }
        self.commit()?;
        self.delete_committed_cass_document_ids(document_ids)
            .map(|_| ())
    }

    /// Remove exact identities from the already committed generation without
    /// an intervening commit, compaction, or tier merge. A caller that checked
    /// a native content witness must delete the same resolved physical row;
    /// pending writes are an error rather than permission to change authority.
    pub fn delete_committed_cass_document_ids(&mut self, document_ids: &[String]) -> Result<usize> {
        if document_ids.is_empty() {
            return Ok(0);
        }
        anyhow::ensure!(
            !self.index.has_uncommitted_changes(),
            "witnessed CASS deletion requires a fully committed generation"
        );
        let ids: Vec<&str> = document_ids.iter().map(String::as_str).collect();
        let deleted = self
            .with_engine_liveness(|| {
                drive(|cx| {
                    let index = &self.index;
                    let ids = &ids;
                    async move { index.delete_documents(&cx, ids).await }
                })
            })?
            .map_err(|error| anyhow!("removing revised CASS documents from Quill: {error}"))?;
        self.tick_heartbeat();
        Ok(deleted)
    }

    /// Publish everything staged since the last commit.
    ///
    /// # Errors
    ///
    /// Returns an error when publication fails.
    pub fn commit(&mut self) -> Result<()> {
        self.with_engine_liveness(|| {
            drive(|cx| {
                let index = &self.index;
                async move { index.commit(&cx).await }
            })
        })?
        .map(|_| ())
        .map_err(|error| anyhow!("committing the Quill CASS index: {error}"))?;
        self.tick_heartbeat();
        Ok(())
    }

    /// Delete every live document and publish the empty successor.
    ///
    /// # Errors
    ///
    /// Returns an error when the successor cannot be published.
    pub fn delete_all(&mut self) -> Result<()> {
        drive(|cx| {
            let index = &self.index;
            async move { index.delete_all(&cx).await }
        })?
        .map_err(|error| anyhow!("clearing the Quill CASS index: {error}"))
    }

    /// Open a read handle on the published snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when the published snapshot cannot be opened.
    pub fn reader(&self) -> Result<QuillSearchIndex> {
        #[cfg(test)]
        READER_OPEN_COUNT.with(|count| count.set(count.get() + 1));
        let reader = self
            .with_engine_liveness(|| {
                drive(|cx| {
                    let directory = self.directory.clone();
                    async move {
                        QuillSearchIndex::open_with_schema(
                            &cx,
                            directory,
                            CASS_SEMANTIC_SCHEMA,
                            cass_quill_config(),
                        )
                        .await
                    }
                })
            })?
            .map_err(|error| anyhow!("opening the Quill CASS reader: {error}"))?;
        self.tick_heartbeat();
        Ok(reader)
    }

    /// Live document count in the published snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when publication authority cannot prove the snapshot
    /// readable.
    pub fn doc_count(&self) -> Result<u64> {
        // The writer verified its published snapshot when it opened or
        // committed it. A new reader would hash every segment again, which
        // is a full read of the lexical index per call. Reopen only when the
        // engine says publication may have moved past this writer's view.
        match self.index.doc_count() {
            Ok(count) => Ok(count),
            Err(error) => {
                tracing::debug!(
                    error = %error,
                    path = %self.directory.display(),
                    "writer snapshot cannot vouch for the published count; reopening a reader"
                );
                Ok(self.reader()?.doc_count()?)
            }
        }
    }

    /// Share the immutable generation admitted by this writer. Recovery must
    /// verify these exact segments, rather than independently opening a reader
    /// before the writer acquires its cross-process admission and runs recovery.
    /// Uncommitted additions are deliberately absent from this Keeper view.
    pub(crate) fn committed_snapshot(&self) -> Result<Arc<KeeperSnapshot>> {
        self.index.snapshot().map_err(|error| {
            anyhow::Error::new(error).context("reading the admitted Quill CASS generation")
        })
    }

    /// Move aside a MANIFEST proposal that an interrupted commit left behind.
    ///
    /// Quill writes `.tmp-manifest-{next}` before it claims that generation.
    /// Opening a writer retires a claimed leftover. One without a claim stays,
    /// and because a proposal carries its publish time, every new commit to the
    /// generation differs from it and fails, until the leftover is old enough
    /// for Quill's own sweep. This writer holds the index's exclusive lock, so
    /// no other live writer can own an unclaimed proposal.
    ///
    /// The file gets the name Quill gives a claimed leftover, which that sweep
    /// collects later. Call this before the writer's first commit.
    pub(crate) fn retire_unclaimed_manifest(&self) -> Result<()> {
        let is_file = |path: &Path| match std::fs::symlink_metadata(path) {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).with_context(|| format!("checking {}", path.display())),
        };
        let generation = self
            .committed_snapshot()?
            .loaded_manifest()
            .manifest
            .generation;
        let Some(next) = generation.checked_add(1) else {
            return Ok(());
        };
        if is_file(&self.directory.join(format!("gen-{next}.claim")))? {
            return Ok(());
        }
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        // The sidecar goes first: stopping between the two renames must not
        // leave it attached to a later proposal for the same generation.
        for suffix in [".fec", ""] {
            let proposal = self.directory.join(format!(".tmp-manifest-{next}{suffix}"));
            if !is_file(&proposal)? {
                continue;
            }
            let retired = self.directory.join(format!(
                ".tmp-abandoned-manifest-{next}-{nonce:016x}{suffix}"
            ));
            std::fs::rename(&proposal, &retired).with_context(|| {
                format!(
                    "moving the interrupted commit's {} aside",
                    proposal.display()
                )
            })?;
            tracing::warn!(
                path = %retired.display(),
                "moved an interrupted commit's unclaimed manifest aside"
            );
        }
        Ok(())
    }

    /// Durable directory backing this index.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.directory
    }

    /// Whether compaction is currently wanted, and why.
    #[must_use]
    pub fn merge_status(&self, segment_count: usize, now_ms: i64) -> CassMergeStatus {
        CassMergeStatus {
            segment_count,
            last_merge_ts: self.last_merge_ts,
            ms_since_last_merge: if self.last_merge_ts > 0 {
                now_ms - self.last_merge_ts
            } else {
                -1
            },
            merge_threshold: CASS_MERGE_SEGMENT_THRESHOLD,
            cooldown_ms: CASS_MERGE_COOLDOWN_MS,
        }
    }

    /// Record that a compaction completed at `now_ms`.
    pub fn note_merged(&mut self, now_ms: i64) {
        self.last_merge_ts = now_ms;
    }

    /// Index one batch of borrowed CASS documents.
    ///
    /// Quill's ingest owns its column values, so the borrowed form is
    /// materialized here. This keeps the caller's streaming shape — it never
    /// has to clone message bodies just to hold a batch — while paying the
    /// copy once, at the engine boundary, per document as it is projected
    /// (see [`project_cass_document_refs`]).
    ///
    /// # Errors
    ///
    /// Returns an error when admission or accumulation refuses the batch.
    pub fn add_cass_document_refs(&mut self, documents: &[CassDocumentRef<'_>]) -> Result<()> {
        if documents.is_empty() {
            return Ok(());
        }
        self.index_projected_documents(&project_cass_document_refs(documents))
    }

    /// Upsert one batch of borrowed CASS documents under their stable
    /// identities (see [`Self::upsert_cass_documents`]).
    ///
    /// # Errors
    ///
    /// Returns an error when admission, identity resolution, or accumulation
    /// refuses the batch.
    pub fn upsert_cass_document_refs(&mut self, documents: &[CassDocumentRef<'_>]) -> Result<()> {
        if documents.is_empty() {
            return Ok(());
        }
        self.upsert_projected_documents(&project_cass_document_refs(documents))
    }

    /// Live segment count in the published snapshot.
    ///
    /// Reuses the writer's validated snapshot, so observing the count does
    /// not re-open and hash every live segment. An empty published snapshot
    /// has zero segments; an unreadable publication is an error.
    ///
    /// # Errors
    ///
    /// Returns an error when neither the writer nor a fresh reader can prove
    /// the published snapshot readable.
    pub fn segment_count(&self) -> Result<usize> {
        match self.index.snapshot() {
            Ok(snapshot) => Ok(snapshot.segments().len()),
            Err(error) => {
                // As with doc_count, a failed publication can leave durable
                // authority ahead of the process-local view. Keep the full
                // reader admission for that exceptional reconciliation path.
                tracing::debug!(
                    error = %error,
                    path = %self.directory.display(),
                    "writer snapshot cannot vouch for the segment count; reopening a reader"
                );
                self.reader()?
                    .segment_count()
                    .map_err(|error| anyhow!("reading the Quill CASS segment count: {error}"))
            }
        }
    }

    /// Compact when the segment count and cooldown say it is worth doing.
    ///
    /// Runs the bounded policy in [`plan_capped_balanced_merge_runs`]: a
    /// balanced run of adjacent *small* segments is folded into one, so an
    /// append-only archive keeps large segments plus geometric tail tiers
    /// instead of accumulating a segment per session (#441) or rewriting the
    /// same large tail after each tiny append (#479). Comparable adjacent
    /// pairs may also fold; every nonempty output grows its largest input by
    /// at least half its live-document count.
    /// Tombstone-density compaction runs afterwards so replaced/deleted rows
    /// are reclaimed on the same cadence.
    ///
    /// Returns whether any merge or compaction actually ran.
    ///
    /// # Errors
    ///
    /// Returns an error when the publication cannot be read, or when a merge
    /// or compaction fails.
    pub fn optimize_if_idle(&mut self, now_ms: i64) -> Result<bool> {
        let segments = self.segment_count()?;
        if !self.merge_status(segments, now_ms).should_merge() {
            return Ok(false);
        }
        let merged = self.merge_small_segment_runs()?;
        let compacted = self.compact_tombstones()?;
        if merged || compacted {
            self.note_merged(now_ms);
        }
        Ok(merged || compacted)
    }

    /// At most one bounded merge, for use while a streaming ingest is running.
    ///
    /// Every concat merge is a publish, and every publish re-verifies each
    /// live segment's bytes, so [`Self::optimize_if_idle`] — which folds every
    /// planned run and then compacts — costs one full verification per run.
    /// Run mid-ingest on a multi-gigabyte generation, that loop held the
    /// consumer for more than ten minutes. This folds only the planned run
    /// that removes the most segments (normally the tail the run's own
    /// commits left), under the same threshold and cooldown, and leaves the
    /// rest to the post-run fold.
    ///
    /// Returns whether a merge ran.
    ///
    /// # Errors
    ///
    /// Returns an error when the publication cannot be read or the merge fails.
    pub fn fold_largest_small_run(&mut self, now_ms: i64) -> Result<bool> {
        let segments = self.segment_count()?;
        if !self.merge_status(segments, now_ms).should_merge() {
            return Ok(false);
        }
        let profile = self.published_segment_profile()?;
        let fold_profile = self.published_segment_fold_profile()?;
        let Some(run) = plan_capped_balanced_merge_runs(
            &profile,
            &fold_profile,
            lexical_merge_max_output_bytes(),
        )
        .into_iter()
        .max_by_key(Vec::len) else {
            return Ok(false);
        };
        let merged = self.concat_merge_run(&run, 1)?;
        if merged {
            self.note_merged(now_ms);
        }
        Ok(merged)
    }

    /// Fold the published segments into as few as the merge-output byte cap
    /// allows, regardless of the idle policy, then reclaim tombstones.
    ///
    /// This is the end-of-rebuild step: a from-scratch build seals one segment
    /// per ingest shard per accumulation budget, and the query planner's
    /// per-segment dictionary probes make segment count the dominant query
    /// cost (#441), so a freshly published generation should start small.
    ///
    /// It used to fold everything into ONE segment. The engine assembles a
    /// concat-merge output as a single in-memory buffer sized to the finished
    /// file and re-verifies it in place before writing, so that fold held the
    /// entire lexical generation in anonymous memory at once — the
    /// publish-tail RSS spike of GH #456 (36 GB on a 1.1M-message archive),
    /// and the 6.75 GB single segment of GH #453. The runs are now planned
    /// under [`lexical_merge_max_output_bytes`], which bounds the peak merge
    /// allocation by the cap and the generation by roughly
    /// `index_bytes / cap` segments — a handful, not the hundreds #441 was
    /// about. Each run also holds at most [`MAX_FOLD_OUTPUT_DOCS`] documents,
    /// so a multi-million-message archive folds into several segments rather
    /// than one whose common-token posting lists no reader could open (#498).
    /// The planned runs are disjoint, and several are built at once only
    /// while that many fit in available memory ([`lexical_fold_concurrency`]);
    /// they still publish one at a time in plan order.
    ///
    /// # Errors
    ///
    /// Returns an error when the merge or compaction fails. Requires a fully
    /// committed index (call [`Self::commit`] first).
    pub fn force_merge(&mut self) -> Result<()> {
        self.force_merge_with_output_cap(lexical_merge_max_output_bytes())
    }

    /// [`Self::force_merge`] with an explicit merge-output byte cap.
    ///
    /// # Errors
    ///
    /// Returns an error when the merge or compaction fails.
    pub fn force_merge_with_output_cap(&mut self, max_output_bytes: u64) -> Result<()> {
        self.fold_capped_runs(
            max_output_bytes,
            usize::MAX,
            lexical_fold_concurrency_override(),
        )?;
        self.compact_tombstones()?;
        Ok(())
    }

    /// Test-only: the first `runs` publications of [`Self::force_merge`] and
    /// nothing after, the state a process killed between two of them leaves.
    #[cfg(test)]
    pub(crate) fn force_merge_first_runs_for_test(&mut self, runs: usize) -> Result<()> {
        self.fold_capped_runs(
            lexical_merge_max_output_bytes(),
            runs,
            lexical_fold_concurrency_override(),
        )
    }

    /// Publish the first `limit` runs of the capped fold plan, in plan order.
    ///
    /// The plan's runs are disjoint, so up to [`lexical_fold_concurrency`] of
    /// them are built at once, where the one-run path built them one after
    /// another. The engine still publishes them one at a time in plan order,
    /// each exactly as its own `concat_merge` would, so a process stopped
    /// mid-fold leaves the same published prefix of runs.
    fn fold_capped_runs(
        &mut self,
        max_output_bytes: u64,
        limit: usize,
        concurrency_override: Option<NonZeroUsize>,
    ) -> Result<()> {
        let profile = self.published_segment_fold_profile()?;
        let mut runs = plan_capped_merge_runs(&profile, max_output_bytes);
        runs.truncate(limit);
        let largest_run_bytes = largest_planned_fold_output_bytes(&profile, &runs);
        let available_memory_bytes = crate::indexer::responsiveness::available_memory_bytes();
        let concurrency = lexical_fold_concurrency(
            runs.len(),
            largest_run_bytes,
            concurrency_override,
            available_memory_bytes,
        );
        tracing::info!(
            segments = profile.len(),
            runs = runs.len(),
            concurrency = concurrency.get(),
            largest_run_bytes,
            ?available_memory_bytes,
            "planned the capped lexical fold"
        );
        let planned = plan_fold_publications(&profile, runs, unix_now_s());
        self.publish_fold_runs(&planned, concurrency)
    }

    /// Publish `planned` in order, building up to `concurrency` runs at once.
    fn publish_fold_runs(
        &mut self,
        planned: &[ConcatMergeRun],
        concurrency: NonZeroUsize,
    ) -> Result<()> {
        if concurrency.get() == 1 || planned.len() < 2 {
            for run in planned {
                if !self.concat_merge_planned(run)? {
                    self.fold_smaller_runs(run, planned, FoldRetry::Rebuild)?;
                }
            }
            return Ok(());
        }
        let outcome = self.with_engine_liveness(|| {
            drive(|cx| {
                let index = &self.index;
                async move { index.concat_merge_runs(&cx, planned, concurrency).await }
            })
        })?;
        // Runs publish in plan order, so the published ones are a prefix: each
        // is one unit of completed work, as in the one-run path. A published
        // run's sources have left the manifest and its output has joined it.
        let error = match outcome {
            Ok(_) => {
                for _ in planned {
                    self.tick_heartbeat();
                }
                return Ok(());
            }
            Err(error) => error,
        };
        let live = self.published_segment_profile().with_context(|| {
            format!("reading the Quill CASS publication after a failed concat merge: {error}")
        })?;
        let is_live = |segment_id: u64| live.iter().any(|(id, _)| *id == segment_id);
        let published = planned
            .iter()
            .take_while(|run| {
                is_live(run.output_segment_id)
                    && !run.source_segment_ids.iter().copied().any(is_live)
            })
            .count();
        for _ in 0..published {
            self.tick_heartbeat();
        }
        let Some((failed, remaining)) = planned[published..].split_first() else {
            return Err(anyhow!(
                "confirming the published Quill CASS merges: {error}"
            ));
        };
        if !matches!(
            error,
            QuillIndexError::Keeper(KeeperError::ConcatMerge {
                source: ConcatMergeError::OutputTooLarge
            })
        ) {
            return Err(anyhow!(
                "concat-merging {} Quill CASS segments: {error}",
                failed.source_segment_ids.len()
            ));
        }
        self.fold_smaller_runs(failed, remaining, FoldRetry::Rebuild)?;
        // Keep the already published prefix. The remaining runs are disjoint
        // from every piece of the refused run and retain their output IDs.
        self.publish_fold_runs(remaining, NonZeroUsize::MIN)
    }

    /// The fold profile of every published segment, in manifest (docid)
    /// order: what the merge-output cap plans against.
    fn published_segment_fold_profile(&self) -> Result<Vec<SegmentFoldProfile>> {
        let snapshot = self
            .index
            .snapshot()
            .map_err(|error| anyhow!("reading the Quill CASS manifest: {error}"))?;
        Ok(snapshot
            .segments()
            .iter()
            .map(|segment| {
                let manifest = segment.manifest();
                SegmentFoldProfile {
                    segment_id: manifest.segment_id,
                    file_len: manifest.file_len,
                    docid_lo: manifest.docid_lo,
                    docid_hi: manifest.docid_hi,
                    doc_count: u64::from(manifest.doc_count),
                }
            })
            .collect())
    }

    /// `(segment_id, live_doc_count)` for every published segment, in manifest
    /// (docid) order — the order [`QuillIndex::concat_merge`] requires a source
    /// run to be consecutive in.
    fn published_segment_profile(&self) -> Result<Vec<(u64, u64)>> {
        let snapshot = self
            .index
            .snapshot()
            .map_err(|error| anyhow!("reading the Quill CASS manifest: {error}"))?;
        Ok(snapshot
            .segments()
            .iter()
            .map(|segment| {
                (
                    segment.manifest().segment_id,
                    u64::from(segment.manifest().live_doc_count()),
                )
            })
            .collect())
    }

    /// Apply [`plan_capped_balanced_merge_runs`] until it has nothing left to fold.
    /// Returns whether at least one merge ran.
    ///
    /// GH #456: the document-tiered run is split under the merge-output byte
    /// cap before it is folded, for the same reason as [`Self::force_merge`]:
    /// a fragmented generation whose segments are all "small" by document
    /// share is one run covering the whole index, and folding it at once
    /// materialises the whole index in memory during an ordinary
    /// `cass index`. A pass that can fold nothing under the cap ends the loop.
    fn merge_small_segment_runs(&mut self) -> Result<bool> {
        let max_output_bytes = lexical_merge_max_output_bytes();
        let mut merged_any = false;
        // Each productive iteration strictly reduces the segment count, so
        // this loop is bounded by the initial count; the cap is a
        // belt-and-braces guard.
        for _ in 0..MAX_BOUNDED_MERGE_PASSES {
            let profile = self.published_segment_profile()?;
            let fold_profile = self.published_segment_fold_profile()?;
            let sub_runs =
                plan_capped_balanced_merge_runs(&profile, &fold_profile, max_output_bytes);
            if sub_runs.is_empty() {
                break;
            }
            let mut merged_this_pass = false;
            for sub_run in sub_runs {
                merged_this_pass |= self.concat_merge_run(&sub_run, usize::MAX)?;
            }
            if !merged_this_pass {
                break;
            }
            merged_any = true;
        }
        Ok(merged_any)
    }

    /// Q1-preserving concat merge of one consecutive manifest run into a
    /// fresh segment. The output id is random and collision-checked against
    /// the live manifest, matching the engine's own id discipline.
    fn concat_merge_run(&mut self, source_segment_ids: &[u64], limit: usize) -> Result<bool> {
        let output_segment_id = fresh_segment_id(&self.published_segment_profile()?);
        let run = ConcatMergeRun {
            source_segment_ids: source_segment_ids.to_vec(),
            output_segment_id,
            created_unix_s: unix_now_s(),
        };
        if self.concat_merge_planned(&run)? {
            return Ok(true);
        }
        self.fold_smaller_runs(&run, &[], FoldRetry::Incremental { limit })
    }

    /// Bisect only a run refused by the engine's pre-publication size check.
    /// Each candidate is an uninterrupted slice of the original MANIFEST.
    /// An unrepresentable pair stays live as two independently readable segments.
    fn fold_smaller_runs(
        &mut self,
        refused: &ConcatMergeRun,
        reserved: &[ConcatMergeRun],
        retry: FoldRetry,
    ) -> Result<bool> {
        let ids = &refused.source_segment_ids;
        if ids.len() <= 2 {
            return Ok(false);
        }
        let profile = self.published_segment_profile()?;
        let sources = profile
            .iter()
            .position(|&(id, _)| id == ids[0])
            .and_then(|start| profile[start..].get(..ids.len()))
            .filter(|sources| sources.iter().map(|&(id, _)| id).eq(ids.iter().copied()))
            .context("refused Quill CASS merge sources are no longer consecutive")?;
        // Reserve pending publication IDs as well as the live IDs. Sibling
        // pieces can publish before later pieces or later planned runs.
        let mut taken = profile.clone();
        taken.extend(reserved.iter().map(|run| (run.output_segment_id, 0)));
        let (left, right) = sources.split_at(sources.len().div_ceil(2));
        let mut pending = vec![right, left];
        let mut published = 0;
        while let Some(mut part) = pending.pop() {
            if part.len() < 2 {
                continue;
            }
            if let FoldRetry::Incremental { .. } = retry {
                // A balanced run can have unbalanced halves (#479).
                // Retain the incremental policy's minimum 50% growth.
                if let Some((offset, len)) = balanced_segment_subrun(part) {
                    part = &part[offset..offset + len];
                } else if part.len() != 2 || !comparable_merge_pair(part[0].1, part[1].1) {
                    continue;
                }
            }
            let output_segment_id = fresh_segment_id(&taken);
            let child = ConcatMergeRun {
                source_segment_ids: part.iter().map(|&(id, _)| id).collect(),
                output_segment_id,
                created_unix_s: refused.created_unix_s,
            };
            if self.concat_merge_planned(&child)? {
                taken.push((output_segment_id, 0));
                published += 1;
                if matches!(retry, FoldRetry::Incremental { limit } if published >= limit) {
                    break;
                }
            } else if part.len() > 2 {
                let (left, right) = part.split_at(part.len().div_ceil(2));
                pending.extend([right, left]);
            }
        }
        Ok(published > 0)
    }

    /// Return false only for a typed, pre-publication output-layout refusal.
    fn concat_merge_planned(&mut self, run: &ConcatMergeRun) -> Result<bool> {
        let source_segment_ids = run.source_segment_ids.as_slice();
        let (output_segment_id, created_unix_s) = (run.output_segment_id, run.created_unix_s);
        let outcome = self.with_engine_liveness(|| {
            drive(|cx| {
                let index = &self.index;
                async move {
                    index
                        .concat_merge(&cx, source_segment_ids, output_segment_id, created_unix_s)
                        .await
                }
            })
        })?;
        match outcome {
            Ok(_) => {
                self.tick_heartbeat();
                Ok(true)
            }
            Err(QuillIndexError::Keeper(KeeperError::ConcatMerge {
                source: ConcatMergeError::OutputTooLarge,
            })) => Ok(false),
            Err(error) => Err(anyhow!(
                "concat-merging {} Quill CASS segments: {error}",
                source_segment_ids.len()
            )),
        }
    }

    /// Density-driven tombstone compaction; a no-op on an append-only index.
    fn compact_tombstones(&mut self) -> Result<bool> {
        let changed = self
            .with_engine_liveness(|| {
                drive(|cx| {
                    let index = &self.index;
                    async move {
                        index
                            .compact(&cx, frankensearch::quill::CompactionPolicy::default())
                            .await
                    }
                })
            })?
            .map(|report| report.changed())
            .map_err(|error| anyhow!("compacting the Quill CASS index: {error}"))?;
        self.tick_heartbeat();
        Ok(changed)
    }

    /// Bulk-load merge policy hook.
    ///
    /// Tantivy needed its merge policy relaxed during a bulk load so the writer
    /// did not merge continuously while ingesting. Quill seals segments on
    /// budget and lease boundaries and compacts only when asked, so there is no
    /// equivalent knob and nothing to relax. Retained as a no-op so the
    /// caller's bulk-load sequence keeps its shape.
    pub const fn configure_bulk_load_merge_policy(&self) {}
}

#[derive(Clone, Copy)]
enum FoldRetry {
    Rebuild,
    Incremental { limit: usize },
}

/// Upper bound on bounded-merge passes per `optimize_if_idle` call. Each pass
/// removes at least one segment, so this can only bind on a manifest with
/// thousands of segments — and then it merely defers the remainder to the next
/// maintenance window instead of holding the writer for the whole backlog.
const MAX_BOUNDED_MERGE_PASSES: usize = 256;

/// Indexes at or below this many live documents have no protected big segments,
/// but still require balanced merge inputs. One Q1 lease is the boundary.
const BOUNDED_MERGE_SMALL_INDEX_DOCS: u64 = 1 << 16;

/// A segment holding at least `total / BOUNDED_MERGE_BIG_DIVISOR` live docs is
/// "big" and never rewritten by the bounded policy; only runs of small
/// segments are folded. There are at most eight protected big segments;
/// smaller segments accumulate in geometric size tiers between them.
const BOUNDED_MERGE_BIG_DIVISOR: u64 = 8;

/// Pick the next run of adjacent segments to concat-merge, or `None` when the
/// manifest is already converged.
///
/// `profile` is `(segment_id, live_doc_count)` in manifest order. The policy
/// is size-tiered by *document count*, deliberately not by docid width: the
/// engine's own tier merge classifies by docid-range width and refuses runs
/// whose hull is more than half holes, and a CASS archive built session by
/// session is nothing but holes (every writer session leases fresh 65,536-wide
/// docid blocks per shard and burns the unused tail). A Q1 concat merge
/// preserves ids and tolerates those gaps, so counting live rows is the
/// measure that actually predicts merge cost and query cost here.
///
/// Returns the longest balanced run of adjacent small segments. The largest
/// input must not exceed the other inputs combined: an existing tail cannot
/// be rewritten on every tiny append (GH #479). Ties go to the earliest run.
#[cfg(test)]
fn plan_bounded_segment_merge(profile: &[(u64, u64)]) -> Option<Vec<u64>> {
    let mut best: Option<(usize, usize)> = None;
    for (start, end) in small_segment_ranges(profile) {
        if let Some((offset, len)) = balanced_segment_subrun(&profile[start..end])
            && best.is_none_or(|(_, best_len)| len > best_len)
        {
            best = Some((start + offset, len));
        }
    }
    best.map(|(start, len)| {
        profile[start..start + len]
            .iter()
            .map(|(id, _)| *id)
            .collect()
    })
}

fn small_segment_ranges(profile: &[(u64, u64)]) -> Vec<(usize, usize)> {
    let total: u64 = profile
        .iter()
        .map(|(_, live)| *live)
        .fold(0, u64::saturating_add);
    if total <= BOUNDED_MERGE_SMALL_INDEX_DOCS {
        return vec![(0, profile.len())];
    }
    let big_threshold = (total / BOUNDED_MERGE_BIG_DIVISOR).max(1);
    let mut runs = Vec::new();
    let mut run_start: Option<usize> = None;
    for (index, (_, live)) in profile.iter().enumerate() {
        let small = *live < big_threshold;
        match (small, run_start) {
            (true, None) => run_start = Some(index),
            (false, Some(start)) => {
                runs.push((start, index));
                run_start = None;
            }
            _ => {}
        }
    }
    if let Some(start) = run_start {
        runs.push((start, profile.len()));
    }
    runs
}

/// Find a contiguous run whose largest input is no larger than its peers
/// combined. An unbalanced run has one dominant input; no subrun containing
/// that input can qualify, so search independently on either side of it.
/// Every split removes more than half the run's live-document mass, bounding
/// depth by 128 for the u128 aggregate. Each level visits disjoint slices;
/// zero-mass slices are skipped. The explicit stack avoids recursion.
fn balanced_segment_subrun(profile: &[(u64, u64)]) -> Option<(usize, usize)> {
    let mut pending = vec![(0, profile.len())];
    let mut best: Option<(usize, usize)> = None;
    while let Some((start, end)) = pending.pop() {
        let len = end - start;
        if len < 2 || best.is_some_and(|(_, best_len)| len < best_len) {
            continue;
        }
        let mut total = 0_u128;
        let mut largest = 0_u128;
        let mut largest_index = start;
        for (offset, (_, live)) in profile[start..end].iter().enumerate() {
            let weight = u128::from(*live);
            total += weight;
            if weight > largest {
                largest = weight;
                largest_index = start + offset;
            }
        }
        if largest == 0 {
            continue;
        }
        if largest <= total - largest {
            if best.is_none_or(|(best_start, best_len)| {
                len > best_len || (len == best_len && start < best_start)
            }) {
                best = Some((start, len));
            }
        } else {
            pending.push((largest_index + 1, end));
            pending.push((start, largest_index));
        }
    }
    best
}

fn comparable_merge_pair(left: u64, right: u64) -> bool {
    left.min(right) > 0 && u128::from(left.max(right)) <= 2 * u128::from(left.min(right))
}

/// A byte-cap split must retain geometric balance too: a balanced overall
/// run can otherwise become an expensive large-plus-tiny prefix after capping.
fn plan_capped_balanced_merge_runs(
    profile: &[(u64, u64)],
    fold_profile: &[SegmentFoldProfile],
    max_output_bytes: u64,
) -> Vec<Vec<u64>> {
    let live_counts: std::collections::HashMap<_, _> = profile.iter().copied().collect();
    let folds: std::collections::HashMap<_, _> = fold_profile
        .iter()
        .map(|segment| (segment.segment_id, *segment))
        .collect();
    let mut planned = Vec::new();
    let mut used = std::collections::HashSet::new();
    for (start, end) in small_segment_ranges(profile) {
        let run = &profile[start..end];
        let Some(run_folds) = run
            .iter()
            .map(|(id, _)| folds.get(id).copied())
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        for capped in plan_capped_merge_runs(&run_folds, max_output_bytes) {
            let sub_profile: Vec<_> = capped
                .iter()
                .filter_map(|id| live_counts.get(id).map(|live| (*id, *live)))
                .collect();
            if let Some((offset, len)) = balanced_segment_subrun(&sub_profile) {
                let ids: Vec<_> = sub_profile[offset..offset + len]
                    .iter()
                    .map(|(id, _)| *id)
                    .collect();
                used.extend(ids.iter().copied());
                planned.push(ids);
            }
        }
        // Recover comparable siblings across artificial greedy-cap boundaries.
        // Do not revisit any input already selected above or by an earlier pair.
        for (pair, pair_folds) in run.windows(2).zip(run_folds.windows(2)) {
            let (left_id, left) = pair[0];
            let (right_id, right) = pair[1];
            if !used.contains(&left_id)
                && !used.contains(&right_id)
                && comparable_merge_pair(left, right)
                && fold_fits(pair_folds, max_output_bytes)
            {
                used.insert(left_id);
                used.insert(right_id);
                planned.push(vec![left_id, right_id]);
            }
        }
    }
    planned
}

/// GH #456: default upper bound on the estimated output of one concat merge
/// (1 GiB; see [`estimated_fold_output_bytes`]).
///
/// The engine builds a merge output as one in-memory buffer sized to the
/// finished segment file, then re-verifies it in place before writing, so the
/// peak anonymous allocation of a fold is about the output size plus the
/// inputs' term dictionaries. Without a cap the end-of-rebuild fold (and an
/// incremental fold over a fully fragmented generation) is sized to the whole
/// lexical index. With it, a generation converges to roughly
/// `index_bytes / cap` segments — a handful even at 10 GB — and the fold's
/// memory no longer grows with archive size.
pub const CASS_LEXICAL_MERGE_MAX_OUTPUT_BYTES_DEFAULT: u64 = 1 << 30;

/// Environment override for [`CASS_LEXICAL_MERGE_MAX_OUTPUT_BYTES_DEFAULT`]
/// (bytes; underscores allowed; `0`/unparsable keep the default).
pub const CASS_LEXICAL_MERGE_MAX_OUTPUT_BYTES_ENV: &str = "CASS_LEXICAL_MERGE_MAX_OUTPUT_BYTES";

#[cfg(test)]
thread_local! {
    /// Test-only: the merge-output cap for folds planned on this thread, in
    /// place of [`CASS_LEXICAL_MERGE_MAX_OUTPUT_BYTES_ENV`]. Setting the
    /// process variable changes the cap for every test running beside the one
    /// that set it, and the hull term of [`estimated_fold_output_bytes`] makes
    /// even a 32 MiB cap split a fold of a handful of one-document sessions.
    static LEXICAL_MERGE_MAX_OUTPUT_BYTES_FOR_TEST: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
}

/// Restores this thread's previous test merge-output cap when dropped.
#[cfg(test)]
pub(crate) struct LexicalMergeCapTestGuard {
    previous: Option<u64>,
}

#[cfg(test)]
impl Drop for LexicalMergeCapTestGuard {
    fn drop(&mut self) {
        LEXICAL_MERGE_MAX_OUTPUT_BYTES_FOR_TEST.with(|cap| cap.set(self.previous));
    }
}

/// Test-only: plan this thread's folds under `max_output_bytes` until the
/// returned guard drops.
#[cfg(test)]
pub(crate) fn lexical_merge_max_output_bytes_for_test(
    max_output_bytes: u64,
) -> LexicalMergeCapTestGuard {
    let previous =
        LEXICAL_MERGE_MAX_OUTPUT_BYTES_FOR_TEST.with(|cap| cap.replace(Some(max_output_bytes)));
    LexicalMergeCapTestGuard { previous }
}

/// The effective merge-output byte cap (GH #456).
#[must_use]
pub fn lexical_merge_max_output_bytes() -> u64 {
    #[cfg(test)]
    if let Some(max_output_bytes) =
        LEXICAL_MERGE_MAX_OUTPUT_BYTES_FOR_TEST.with(std::cell::Cell::get)
    {
        return max_output_bytes;
    }
    lexical_merge_max_output_bytes_from(
        dotenvy::var(CASS_LEXICAL_MERGE_MAX_OUTPUT_BYTES_ENV)
            .ok()
            .as_deref(),
    )
}

fn lexical_merge_max_output_bytes_from(raw: Option<&str>) -> u64 {
    raw.map(|value| value.trim().replace('_', ""))
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|&bytes| bytes > 0)
        .unwrap_or(CASS_LEXICAL_MERGE_MAX_OUTPUT_BYTES_DEFAULT)
}

/// What the merge-output cap plans against for one published segment
/// (GH #456): its file bytes and its Q1 docid range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SegmentFoldProfile {
    pub segment_id: u64,
    pub file_len: u64,
    pub docid_lo: u64,
    pub docid_hi: u64,
    /// Physical documents the segment holds, tombstoned ones included until
    /// compaction: everything its posting lists can cover (GH #498).
    pub doc_count: u64,
}

/// GH #498: the most physical documents one concat-merge output may hold.
///
/// Every Quill reader parses a term's posting list under the engine's
/// `DEFAULT_MAX_POSTINGS_PER_TERM` (2^22) and the concat merge refuses to
/// assemble a list it could not reopen, so an output where a common token is
/// in more documents than that fails with "posting validation limit 4194304
/// exceeded". A term's postings cover at most every document the sources
/// hold, so a fold within this bound cannot hit the limit whatever the text.
pub(crate) const MAX_FOLD_OUTPUT_DOCS: u64 =
    frankensearch::quill::quiver::DEFAULT_MAX_POSTINGS_PER_TERM as u64;

/// Physical documents a concat merge of `run` would hold (GH #498).
fn fold_doc_count(run: &[SegmentFoldProfile]) -> u64 {
    run.iter()
        .map(|segment| segment.doc_count)
        .fold(0_u64, u64::saturating_add)
}

/// Whether a concat merge of `run` stays under both the output byte cap
/// (GH #456) and the posting limit (GH #498).
fn fold_fits(run: &[SegmentFoldProfile], max_output_bytes: u64) -> bool {
    estimated_fold_output_bytes(run) <= max_output_bytes
        && fold_doc_count(run) <= MAX_FOLD_OUTPUT_DOCS
}

/// Conservative per-docid cost of the docid *hull* a concat-merge output
/// spans (GH #456). A Q1-preserving merge keeps global docids, so its output
/// carries per-docid structures for every id between the first input's
/// `docid_lo` and the last input's `docid_hi` — holes included. Two 3 KB
/// session segments one lease apart merge into a 4,624,714-byte file over a
/// 65,538-docid hull (measured on quill 0.2.3: ~70.5 bytes per hull docid);
/// an archive built session by session is nothing but such holes, which is
/// how #453's incremental fold of 1,605 session segments produced one
/// 6.75 GB file. 128 leaves headroom over the measurement so the estimate
/// stays an upper bound (`force_merge_under_a_byte_cap_…` asserts it).
pub(crate) const FOLD_HULL_BYTES_PER_DOCID: u64 = 128;

/// Upper-bound estimate of the file a concat merge of `run` would assemble
/// (and therefore hold in memory): the inputs' bytes plus the hull cost.
fn estimated_fold_output_bytes(run: &[SegmentFoldProfile]) -> u64 {
    let bytes = run
        .iter()
        .map(|segment| segment.file_len)
        .fold(0_u64, u64::saturating_add);
    let lo = run
        .iter()
        .map(|segment| segment.docid_lo)
        .min()
        .unwrap_or(0);
    let hi = run
        .iter()
        .map(|segment| segment.docid_hi)
        .max()
        .unwrap_or(0);
    bytes.saturating_add(
        hi.saturating_sub(lo)
            .saturating_mul(FOLD_HULL_BYTES_PER_DOCID),
    )
}

/// Split a manifest-ordered fold profile into consecutive runs whose
/// estimated merge output ([`estimated_fold_output_bytes`]) stays at or below
/// `max_output_bytes` and whose documents stay within
/// [`MAX_FOLD_OUTPUT_DOCS`], keeping only runs of two or more segments (a
/// single segment has nothing to fold into). A segment that exceeds either
/// bound on its own closes the run before it and is left as it is. Greedy and
/// deterministic in manifest order, so the runs stay consecutive — the shape
/// a Q1-preserving concat merge requires — and merging one run never breaks
/// the adjacency of another.
pub(crate) fn plan_capped_merge_runs(
    profile: &[SegmentFoldProfile],
    max_output_bytes: u64,
) -> Vec<Vec<u64>> {
    let mut runs: Vec<Vec<u64>> = Vec::new();
    let mut current: Vec<SegmentFoldProfile> = Vec::new();
    let mut current_bytes = 0_u64;
    let mut current_docs = 0_u64;
    let mut current_lo = 0_u64;
    let mut current_hi = 0_u64;
    let close = |current: &mut Vec<SegmentFoldProfile>, runs: &mut Vec<Vec<u64>>| {
        if current.len() >= 2 {
            runs.push(current.iter().map(|segment| segment.segment_id).collect());
        }
        current.clear();
    };
    for &segment in profile {
        if !current.is_empty() {
            let next_bytes = current_bytes.saturating_add(segment.file_len);
            let next_docs = current_docs.saturating_add(segment.doc_count);
            let next_lo = current_lo.min(segment.docid_lo);
            let next_hi = current_hi.max(segment.docid_hi);
            let next_estimate = next_bytes.saturating_add(
                next_hi
                    .saturating_sub(next_lo)
                    .saturating_mul(FOLD_HULL_BYTES_PER_DOCID),
            );
            if next_estimate > max_output_bytes || next_docs > MAX_FOLD_OUTPUT_DOCS {
                close(&mut current, &mut runs);
            } else {
                current.push(segment);
                current_bytes = next_bytes;
                current_docs = next_docs;
                current_lo = next_lo;
                current_hi = next_hi;
                continue;
            }
        }
        if !fold_fits(std::slice::from_ref(&segment), max_output_bytes) {
            // Oversized on its own: never a merge input under these bounds.
            continue;
        }
        current.push(segment);
        current_bytes = segment.file_len;
        current_docs = segment.doc_count;
        current_lo = segment.docid_lo;
        current_hi = segment.docid_hi;
    }
    close(&mut current, &mut runs);
    runs
}

/// A random, nonzero segment id absent from `profile`.
fn fresh_segment_id(profile: &[(u64, u64)]) -> u64 {
    loop {
        let candidate: u64 = rand::random();
        if candidate != 0 && profile.iter().all(|(id, _)| *id != candidate) {
            return candidate;
        }
    }
}

/// Seconds since the Unix epoch for a merged segment's header (0 before it).
fn unix_now_s() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Give each planned fold run its output identity: a random nonzero id absent
/// from the live manifest and from every earlier run's output, and the
/// header time. When a run publishes, the live manifest is the initial one
/// minus earlier runs' sources plus their outputs, so its id is still free,
/// as the one-run path's per-publication pick would be.
fn plan_fold_publications(
    profile: &[SegmentFoldProfile],
    runs: Vec<Vec<u64>>,
    created_unix_s: i64,
) -> Vec<ConcatMergeRun> {
    let mut taken: Vec<(u64, u64)> = profile
        .iter()
        .map(|segment| (segment.segment_id, 0))
        .collect();
    runs.into_iter()
        .map(|source_segment_ids| {
            let output_segment_id = fresh_segment_id(&taken);
            taken.push((output_segment_id, 0));
            ConcatMergeRun {
                source_segment_ids,
                output_segment_id,
                created_unix_s,
            }
        })
        .collect()
}

/// The largest [`estimated_fold_output_bytes`] among `runs`, each a
/// consecutive slice of `profile` by segment id.
fn largest_planned_fold_output_bytes(profile: &[SegmentFoldProfile], runs: &[Vec<u64>]) -> u64 {
    runs.iter()
        .filter_map(|run| {
            let start = profile
                .iter()
                .position(|segment| Some(&segment.segment_id) == run.first())?;
            profile
                .get(start..start + run.len())
                .map(estimated_fold_output_bytes)
        })
        .max()
        .unwrap_or(0)
}

/// Environment override for how many fold runs the end-of-rebuild fold
/// builds at once (a positive integer; `0` or unparsable keeps the
/// memory-bounded default of [`lexical_fold_concurrency`]; `1` folds one run
/// at a time).
pub const CASS_LEXICAL_FOLD_CONCURRENCY_ENV: &str = "CASS_LEXICAL_FOLD_CONCURRENCY";

/// Resident bytes budgeted for one fold run in flight, per byte of its
/// estimated output. A run holds its assembled output plus the section
/// buffers it is built from. Measured on a CASS-shaped generation folded in
/// 1 GiB runs, each run in flight added about 2.4 times its output to the
/// anonymous peak (one at a time +2.5 GiB, four at once +9.5 GiB) and about
/// 2.5 times to the resident high-water mark; 4 leaves room for allocator
/// slack and the mapped source pages.
const FOLD_RUN_RESIDENT_BYTES_PER_OUTPUT_BYTE: u64 = 4;

/// The fold plans to occupy at most `1 / FOLD_MEMORY_SHARE_DIVISOR` of the
/// memory available when it starts.
const FOLD_MEMORY_SHARE_DIVISOR: u64 = 2;

fn lexical_fold_concurrency_override() -> Option<NonZeroUsize> {
    lexical_fold_concurrency_override_from(
        dotenvy::var(CASS_LEXICAL_FOLD_CONCURRENCY_ENV)
            .ok()
            .as_deref(),
    )
}

fn lexical_fold_concurrency_override_from(raw: Option<&str>) -> Option<NonZeroUsize> {
    raw.map(|value| value.trim().replace('_', ""))
        .and_then(|value| value.parse::<usize>().ok())
        .and_then(NonZeroUsize::new)
}

/// How many of `run_count` disjoint fold runs to build at once.
///
/// An override is honoured up to the run count. Otherwise every run in flight
/// is budgeted at [`FOLD_RUN_RESIDENT_BYTES_PER_OUTPUT_BYTE`] times the
/// largest run's estimated output, the runs in flight must fit in
/// `1 / FOLD_MEMORY_SHARE_DIVISOR` of `available_memory_bytes`, and the
/// engine's [`DEFAULT_CONCAT_MERGE_RUN_CONCURRENCY`] is the ceiling (the
/// engine further caps it at the available parallelism). With unknown
/// memory, or room for only one run, the fold runs one at a time as before.
fn lexical_fold_concurrency(
    run_count: usize,
    largest_run_bytes: u64,
    concurrency_override: Option<NonZeroUsize>,
    available_memory_bytes: Option<u64>,
) -> NonZeroUsize {
    let runs = NonZeroUsize::new(run_count).unwrap_or(NonZeroUsize::MIN);
    if let Some(requested) = concurrency_override {
        return requested.min(runs);
    }
    let Some(available) = available_memory_bytes else {
        return NonZeroUsize::MIN;
    };
    let per_run = largest_run_bytes
        .saturating_mul(FOLD_RUN_RESIDENT_BYTES_PER_OUTPUT_BYTE)
        .max(1);
    let fit =
        usize::try_from(available / FOLD_MEMORY_SHARE_DIVISOR / per_run).unwrap_or(usize::MAX);
    NonZeroUsize::new(fit)
        .unwrap_or(NonZeroUsize::MIN)
        .min(DEFAULT_CONCAT_MERGE_RUN_CONCURRENCY)
        .min(runs)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Segments referenced by the published MANIFEST, read through the same
    /// validated snapshot the merge policy consults.
    fn published_segment_count(index: &QuillCassIndex) -> usize {
        index.segment_count().expect("published segment count")
    }

    #[test]
    fn fuel_budget_override_parses_positive_integers_only() {
        assert_eq!(query_fuel_budget_override(None), None);
        assert_eq!(query_fuel_budget_override(Some("")), None);
        assert_eq!(query_fuel_budget_override(Some("0")), None);
        assert_eq!(query_fuel_budget_override(Some("lots")), None);
        assert_eq!(
            query_fuel_budget_override(Some(" 25000000 ")),
            Some(25_000_000)
        );
        assert_eq!(
            query_fuel_budget_override(Some("25_000_000")),
            Some(25_000_000)
        );
    }

    #[test]
    fn cass_config_publishes_only_on_explicit_commit() {
        let config = cass_quill_config();
        assert_eq!(
            config.max_visibility_lag_ms,
            u64::MAX,
            "#440/#441: the engine must never publish a MANIFEST underneath the rebuild checkpoint"
        );
        assert!(
            config.validate().is_ok(),
            "the CASS config must pass engine validation"
        );
        let default = QuillConfig::default();
        assert_eq!(
            config.tier_fanout,
            usize::MAX,
            "#498: the engine's unbounded tier merge must never run under CASS"
        );
        assert_eq!(
            config.scribe_shard_budget_bytes,
            default.scribe_shard_budget_bytes
        );
        assert_eq!(config.query_fuel_budget, default.query_fuel_budget);
        assert_eq!(config.max_ingest_shards, 1);
        assert!(!config.deterministic_ingest);
    }

    #[derive(Debug, PartialEq, Eq)]
    struct IncrementalIngestWitness {
        high_watermark: u64,
        segment_ranges: Vec<(u64, u64)>,
        // External identity, global docid, and exact score bits, sorted by identity.
        hits: Vec<(String, u32, u32)>,
    }

    /// Recreate ordinary incremental writer lifetimes inside an explicit Rayon
    /// pool. Small batches take the engine's scalar route, which still rotates
    /// between ingest shards unless CASS bounds the shard count.
    fn incremental_ingest_witnesses(
        directory: &Path,
        workers: usize,
        config: &QuillConfig,
        sessions: std::ops::Range<u64>,
    ) -> Vec<IncrementalIngestWitness> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()
            .expect("incremental ingest pool");
        pool.install(|| {
            sessions
                .map(|session| {
                    let mut writer = QuillCassIndex::open_or_create_with_config(directory, config)
                        .expect("open incremental writer");
                    for batch in 0..3_u64 {
                        let documents: Vec<_> = (0..2)
                            .map(|offset| {
                                sample(
                                    "gh556",
                                    session * 6 + batch * 2 + offset,
                                    "gh556cohort dense append",
                                )
                            })
                            .collect();
                        if batch % 2 == 0 {
                            writer.add_cass_documents(&documents).expect("owned append");
                        } else {
                            let borrowed: Vec<_> =
                                documents.iter().map(QuillCassDocument::as_ref).collect();
                            writer
                                .add_cass_document_refs(&borrowed)
                                .expect("borrowed append");
                        }
                    }
                    writer.commit().expect("publish incremental session");
                    drop(writer);

                    // Check durable state through a fresh strict reader after
                    // the writer has relinquished all allocation state.
                    let reader = open_cass_reader(directory).expect("reopen durable reader");
                    let parser =
                        frankensearch::quill::query::CassQueryParser::new(CASS_SEMANTIC_SCHEMA)
                            .expect("CASS parser");
                    let query = parser.parse(
                        "gh556cohort",
                        &frankensearch::quill::query::CassQueryFilters::default(),
                    );
                    let expected = usize::try_from((session + 1) * 6).expect("fixture count");
                    let page = search_paginated(&reader, &query.query, expected + 1, 0, true)
                        .expect("query every appended document");
                    assert_eq!(page.doc_count, expected);
                    assert_eq!(page.total_count, Some(expected));
                    assert_eq!(page.hits.len(), expected);
                    let mut hits: Vec<_> = page
                        .hits
                        .into_iter()
                        .map(|hit| (hit.document_id, hit.global_docid, hit.bm25_score.to_bits()))
                        .collect();
                    hits.sort_unstable_by(|left, right| left.0.cmp(&right.0));
                    let manifest = frankensearch::quill::load_manifest_pair(directory)
                        .expect("read published manifest")
                        .manifest;
                    IncrementalIngestWitness {
                        high_watermark: manifest.docid_high_watermark,
                        segment_ranges: manifest
                            .segments
                            .iter()
                            .map(|segment| (segment.docid_lo, segment.docid_hi))
                            .collect(),
                        hits,
                    }
                })
                .collect()
        })
    }

    #[test]
    fn gh556_incremental_docids_do_not_depend_on_cpu_count() {
        let single = tempfile::tempdir().expect("one-worker index");
        let multiple = tempfile::tempdir().expect("eight-worker index");
        let control = tempfile::tempdir().expect("multi-shard control index");
        let config = cass_quill_config();
        let one_worker = incremental_ingest_witnesses(single.path(), 1, &config, 0..4);
        let eight_workers = incremental_ingest_witnesses(multiple.path(), 8, &config, 0..4);
        assert_eq!(
            eight_workers, one_worker,
            "CPU count must not change durable ranges, identities, docids or scores"
        );
        for (session, witness) in one_worker.iter().enumerate() {
            let expected = u64::try_from((session + 1) * 6).expect("fixture count");
            assert_eq!(witness.high_watermark, expected);
            let mut next = 0;
            for &(lo, hi) in &witness.segment_ranges {
                assert_eq!(lo, next, "incremental sessions must leave no lease holes");
                next = hi;
            }
            assert_eq!(next, expected);
        }

        // Keep the reported failure mode live in the same test: restore only
        // the prior CPU-derived shard cap, using the same documents and opens.
        let incumbent = QuillConfig {
            max_ingest_shards: QuillConfig::default().max_ingest_shards,
            ..config
        };
        let holes = incremental_ingest_witnesses(control.path(), 8, &incumbent, 0..4);
        for (old, fixed) in holes.iter().zip(&one_worker) {
            assert!(
                old.high_watermark > fixed.high_watermark,
                "control must reproduce unused doc-id lease tails"
            );
            assert_eq!(
                old.hits
                    .iter()
                    .map(|hit| (&hit.0, hit.2))
                    .collect::<Vec<_>>(),
                fixed
                    .hits
                    .iter()
                    .map(|hit| (&hit.0, hit.2))
                    .collect::<Vec<_>>(),
                "allocation policy must preserve document identities and exact scores"
            );
        }
    }

    #[test]
    fn gh556_reopening_a_sparse_index_does_not_burn_more_lease_tails() {
        let directory = tempfile::tempdir().expect("existing sparse index");
        let config = cass_quill_config();
        let incumbent = QuillConfig {
            max_ingest_shards: QuillConfig::default().max_ingest_shards,
            ..config.clone()
        };
        let history = incremental_ingest_witnesses(directory.path(), 8, &incumbent, 0..2);
        let before = history.last().expect("published sparse history");
        assert!(
            before.high_watermark > 12,
            "control must contain lease holes"
        );

        let appended = incremental_ingest_witnesses(directory.path(), 8, &config, 2..4);
        for (session, after) in appended.iter().enumerate() {
            let added = u64::try_from((session + 1) * 6).expect("fixture count");
            assert_eq!(
                after.high_watermark,
                before.high_watermark + added,
                "a reopened existing index allocates exactly its new documents"
            );
            for (identity, global_docid, _) in &before.hits {
                assert!(
                    after
                        .hits
                        .iter()
                        .any(|hit| &hit.0 == identity && hit.1 == *global_docid),
                    "changing ingest policy must preserve existing document {identity}"
                );
            }
        }
    }

    /// Segments and documents published after `commits` single-document
    /// commits under `config`, pinned to one deterministic ingest shard so
    /// every sealed segment is adjacent in one docid lease — the shape the
    /// engine's tier merge folds.
    fn segments_after_single_document_commits(commits: usize, tier_fanout: usize) -> (usize, u64) {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let config = QuillConfig {
            deterministic_ingest: true,
            tier_fanout,
            ..cass_quill_config()
        };
        let mut index =
            QuillCassIndex::open_or_create_with_config(directory.path(), &config).expect("open");
        for commit in 0..commits {
            let msg_idx = u64::try_from(commit).expect("small count");
            index
                .add_cass_documents(&[sample("tier", msg_idx, "tier fold message")])
                .expect("index document");
            index.commit().expect("commit");
        }
        (
            published_segment_count(&index),
            index.doc_count().expect("doc count"),
        )
    }

    /// GH #498: CASS commits never run the engine's own tier merge, while the
    /// engine default folds the same commits. That merge has no upper bound
    /// on its top tier; CASS's capped planners are the only merge authority.
    #[test]
    fn cass_commits_never_run_the_engine_tier_merge() {
        let fanout = frankensearch::quill::config::DEFAULT_TIER_FANOUT;
        let commits = fanout + 1;
        let (engine_segments, engine_docs) =
            segments_after_single_document_commits(commits, fanout);
        assert!(
            engine_segments < commits,
            "control: the engine default must tier-merge {commits} adjacent segments, left {engine_segments}"
        );
        let (cass_segments, cass_docs) =
            segments_after_single_document_commits(commits, cass_quill_config().tier_fanout);
        assert_eq!(
            cass_segments, commits,
            "a CASS commit must publish its segment without an engine fold"
        );
        let expected_docs = u64::try_from(commits).expect("small count");
        assert_eq!(engine_docs, expected_docs);
        assert_eq!(cass_docs, expected_docs);
    }

    /// GH #498 end to end on the real engine, along the reporter's path
    /// (`phase=checkpoint_after_fold`): a rebuild's own fold leaves eight
    /// "large" segments — each wider than the engine's 524,288-docid medium
    /// tier — holding 4,240,000 documents that share a token, and the next
    /// commit runs the engine tier merge over them. Under the engine's
    /// default fanout that commit fails exactly as reported; under the CASS
    /// config it publishes, and the CASS fold stays within the posting limit
    /// and keeps the token searchable.
    ///
    /// Ignored by default (4.24M documents); run with
    /// `cargo test --lib gh498_multi_million -- --ignored --nocapture`.
    #[test]
    #[ignore = "ingests 4.24M documents; run explicitly for #498 evidence"]
    fn gh498_multi_million_document_generation_commits_and_folds() {
        const LARGE_SEGMENT_DOCS: u64 = 530_000;
        const LARGE_SEGMENTS: u64 = 8;
        let config_with_fanout = |tier_fanout: usize| QuillConfig {
            deterministic_ingest: true,
            tier_fanout,
            // Seal at commit, not on the 64 MiB accumulation budget.
            scribe_shard_budget_bytes: 4 << 30,
            ..cass_quill_config()
        };
        let common = |source: &str, msg_idx: u64| sample(source, msg_idx, "common posting token");
        let directory = tempfile::tempdir().expect("bridge index directory");

        // Ingest without engine merges, then fold consecutive segments as a
        // rebuild's capped fold does, into eight large segments.
        let mut index = QuillCassIndex::open_or_create_with_config(
            directory.path(),
            &config_with_fanout(usize::MAX),
        )
        .expect("open");
        for commit in 0..LARGE_SEGMENTS {
            let batch: Vec<_> = (0..LARGE_SEGMENT_DOCS)
                .map(|offset| common(&format!("gh498-{commit}"), offset))
                .collect();
            index.add_cass_documents(&batch).expect("index batch");
            index.commit().expect("commit batch");
        }
        let mut run = Vec::new();
        let mut run_docs = 0_u64;
        for segment in index
            .published_segment_fold_profile()
            .expect("fold profile")
        {
            run.push(segment.segment_id);
            run_docs += segment.doc_count;
            if run_docs >= LARGE_SEGMENT_DOCS {
                if run.len() > 1 {
                    index
                        .concat_merge_run(&run, usize::MAX)
                        .expect("fold into one large segment");
                }
                run.clear();
                run_docs = 0;
            }
        }
        let large = index
            .published_segment_fold_profile()
            .expect("fold profile");
        eprintln!("gh498 large generation: {large:?}");
        assert_eq!(
            large.len(),
            usize::try_from(LARGE_SEGMENTS).expect("small count")
        );
        assert!(
            large
                .iter()
                .all(|segment| segment.docid_hi - segment.docid_lo
                    > frankensearch::quill::config::DEFAULT_TIER_MEDIUM_MAX_DOCID_WIDTH),
            "every folded segment must be in the engine's large tier: {large:?}"
        );
        assert!(fold_doc_count(&large) > MAX_FOLD_OUTPUT_DOCS);
        drop(index);

        // Control: the next commit under the engine default tier-merges them.
        let mut control = QuillCassIndex::open_or_create_with_config(
            directory.path(),
            &config_with_fanout(frankensearch::quill::config::DEFAULT_TIER_FANOUT),
        )
        .expect("reopen under the engine default");
        control
            .add_cass_documents(&[common("gh498-control", 0)])
            .expect("index one more document");
        let error = format!(
            "{:#}",
            control
                .commit()
                .expect_err("control: the engine tier merge must refuse the oversized fold")
        );
        eprintln!("gh498 control error: {error}");
        assert!(
            error.contains("posting validation limit 4194304 exceeded"),
            "control must reproduce #498: {error}"
        );
        drop(control);

        // Fix: the same commit under the CASS config publishes, and the CASS
        // fold splits the generation within the posting limit.
        let mut index = QuillCassIndex::open_or_create_with_config(
            directory.path(),
            &config_with_fanout(cass_quill_config().tier_fanout),
        )
        .expect("reopen under the CASS config");
        index
            .add_cass_documents(&[common("gh498-fixed", 0)])
            .expect("index one more document");
        index
            .commit()
            .expect("a CASS commit never runs the engine tier merge");
        let total = index.doc_count().expect("doc count");
        assert!(total > MAX_FOLD_OUTPUT_DOCS);
        let before = index.segment_count().expect("segment count before folding");
        index
            .force_merge_with_output_cap(u64::MAX)
            .expect("the fold is planned within the posting limit");
        let folded = index
            .published_segment_fold_profile()
            .expect("fold profile");
        eprintln!("gh498 folded generation: {folded:?}");
        assert!(
            folded.len() >= 2 && folded.len() < before,
            "the fold must merge, but not into one segment: {folded:?}"
        );
        assert!(
            folded
                .iter()
                .all(|segment| segment.doc_count <= MAX_FOLD_OUTPUT_DOCS),
            "{folded:?}"
        );
        assert_eq!(index.doc_count().expect("doc count"), total);
        let reader = index.reader().expect("reader over the folded generation");
        let parser = frankensearch::quill::query::CassQueryParser::new(CASS_SEMANTIC_SCHEMA)
            .expect("CASS query parser");
        let parsed = parser.parse(
            "common",
            &frankensearch::quill::query::CassQueryFilters::default(),
        );
        let page = search_paginated(&reader, &parsed.query, 10, 0, false)
            .expect("the common token's posting lists reopen");
        assert_eq!(page.hits.len(), 10);
    }

    #[test]
    fn bounded_merge_plan_folds_small_runs_and_leaves_big_segments_alone() {
        // Tiny index: everything merges.
        assert_eq!(
            plan_bounded_segment_merge(&[(1, 10), (2, 20), (3, 30)]),
            Some(vec![1, 2, 3])
        );
        // Nothing to do with fewer than two segments.
        assert_eq!(plan_bounded_segment_merge(&[(1, 10)]), None);
        assert_eq!(plan_bounded_segment_merge(&[]), None);

        // Large index (total 800k, big threshold 100k): one big head, then a
        // run of small tail segments -> the tail run is the plan and the big
        // segment is untouched.
        let profile = [(7, 700_000), (8, 40_000), (9, 30_000), (10, 30_000)];
        assert_eq!(plan_bounded_segment_merge(&profile), Some(vec![8, 9, 10]));

        // Two runs: the longest wins; ties go to the earliest.
        let profile = [
            (1, 500_000),
            (2, 10),
            (3, 10),
            (4, 500_000),
            (5, 10),
            (6, 10),
            (7, 10),
        ];
        assert_eq!(plan_bounded_segment_merge(&profile), Some(vec![5, 6, 7]));
        let profile = [
            (1, 500_000),
            (2, 10),
            (3, 10),
            (4, 500_000),
            (5, 10),
            (6, 10),
        ];
        assert_eq!(plan_bounded_segment_merge(&profile), Some(vec![2, 3]));

        // Converged: only big segments, or isolated smalls between bigs.
        let profile = [(1, 300_000), (2, 300_000), (3, 300_000)];
        assert_eq!(plan_bounded_segment_merge(&profile), None);
        let profile = [(1, 300_000), (2, 5), (3, 300_000), (4, 5)];
        assert_eq!(plan_bounded_segment_merge(&profile), None);
    }

    #[test]
    fn bounded_merge_plan_defers_disproportionate_tail_rewrites() {
        let profile = [
            (1, 160_000),
            (2, 160_000),
            (3, 160_000),
            (4, 63_385),
            (5, 1_615),
        ];
        assert_eq!(plan_bounded_segment_merge(&profile), None);
        let with_new_sibling = [
            (1, 160_000),
            (2, 160_000),
            (3, 160_000),
            (4, 63_385),
            (5, 1_615),
            (6, 1_615),
        ];
        assert_eq!(
            plan_bounded_segment_merge(&with_new_sibling),
            Some(vec![5, 6])
        );
        assert_eq!(plan_bounded_segment_merge(&[(1, 60_000), (2, 1)]), None);
        assert_eq!(
            plan_bounded_segment_merge(&[(1, 60_000), (2, 1), (3, 1)]),
            Some(vec![2, 3])
        );
        assert_eq!(
            balanced_segment_subrun(&[(1, 1), (2, 1), (3, 100), (4, 1), (5, 1)]),
            Some((0, 2))
        );
        assert_eq!(balanced_segment_subrun(&[(1, 0), (2, 0)]), None);
        assert_eq!(
            balanced_segment_subrun(&[(1, u64::MAX), (2, u64::MAX)]),
            Some((0, 2))
        );
    }

    #[test]
    fn bounded_merge_plan_repeated_appends_have_logarithmic_rewrite_work() {
        let mut profile = Vec::new();
        let mut rewritten_docs = 0_u64;
        let mut next_id = 1_u64;
        for _ in 0..256 {
            profile.push((next_id, 1));
            next_id += 1;
            loop {
                let folds: Vec<_> = profile
                    .iter()
                    .enumerate()
                    .map(|(position, (id, docs))| SegmentFoldProfile {
                        segment_id: *id,
                        file_len: *docs,
                        docid_lo: position as u64,
                        docid_hi: position as u64 + 1,
                        doc_count: 1,
                    })
                    .collect();
                let runs = plan_capped_balanced_merge_runs(&profile, &folds, u64::MAX);
                if runs.is_empty() {
                    break;
                }
                for run in runs {
                    let start = profile.iter().position(|(id, _)| *id == run[0]).unwrap();
                    let end = start + run.len();
                    let docs: u64 = profile[start..end].iter().map(|(_, docs)| docs).sum();
                    rewritten_docs += docs;
                    profile.splice(start..end, [(next_id, docs)]);
                    next_id += 1;
                }
            }
            assert!(profile.len() <= 16, "geometric tail stays bounded");
        }
        assert_eq!(profile.iter().map(|(_, docs)| docs).sum::<u64>(), 256);
        assert!(
            rewritten_docs <= 256 * 16,
            "geometric growth bounds rewritten documents, got {rewritten_docs}"
        );
    }

    #[test]
    fn bounded_merge_plan_byte_cap_preserves_balance() {
        let profile = [(1, 100), (2, 1), (3, 1), (4, 100)];
        let fold_profile: Vec<_> = profile
            .iter()
            .map(|(id, _)| SegmentFoldProfile {
                segment_id: *id,
                file_len: 100,
                docid_lo: *id - 1,
                docid_hi: *id,
                doc_count: 1,
            })
            .collect();
        let cap = 3 * (100 + FOLD_HULL_BYTES_PER_DOCID);
        assert_eq!(
            plan_capped_merge_runs(&fold_profile, cap),
            vec![vec![1, 2, 3]]
        );
        assert_eq!(
            plan_capped_balanced_merge_runs(&profile, &fold_profile, cap),
            vec![vec![2, 3]],
            "cap must not force the large first segment to absorb two tiny inputs"
        );
        assert!(estimated_fold_output_bytes(&fold_profile[1..3]) <= cap);
    }

    #[test]
    fn bounded_merge_plan_recovers_siblings_across_cap_boundaries() {
        let profile = [
            (1, 1_000_000),
            (2, 100),
            (3, 1),
            (4, 1),
            (5, 100),
            (6, 1_000_000),
            (7, 1),
            (8, 1),
        ];
        let folds: Vec<_> = profile
            .iter()
            .map(|(id, _)| SegmentFoldProfile {
                segment_id: *id,
                file_len: 100,
                docid_lo: *id - 1,
                docid_hi: *id,
                doc_count: 1,
            })
            .collect();
        let cap = 2 * (100 + FOLD_HULL_BYTES_PER_DOCID);
        assert_eq!(
            plan_capped_balanced_merge_runs(&profile, &folds, cap),
            vec![vec![3, 4], vec![7, 8]],
            "recover middle siblings and do not starve a later protected-small run"
        );
        assert_eq!(
            plan_capped_balanced_merge_runs(&[(1, 100), (2, 60)], &folds[..2], cap),
            vec![vec![1, 2]],
            "comparable unequal inputs still make geometric progress"
        );
        assert!(
            plan_capped_balanced_merge_runs(&[(1, 0), (2, 0)], &folds[..2], u64::MAX).is_empty(),
            "empty inputs must not repeatedly rewrite a large empty segment"
        );
        assert!(
            plan_capped_balanced_merge_runs(&[(1, 0), (2, 1)], &folds[..2], u64::MAX).is_empty()
        );
    }

    #[test]
    fn fresh_segment_id_avoids_live_ids_and_zero() {
        let profile = [(1, 1), (2, 1)];
        for _ in 0..64 {
            let id = fresh_segment_id(&profile);
            assert!(id != 0 && id != 1 && id != 2);
        }
    }

    #[test]
    fn fold_concurrency_override_parses_positive_integers_only() {
        assert_eq!(lexical_fold_concurrency_override_from(None), None);
        assert_eq!(lexical_fold_concurrency_override_from(Some("")), None);
        assert_eq!(lexical_fold_concurrency_override_from(Some("0")), None);
        assert_eq!(lexical_fold_concurrency_override_from(Some("-2")), None);
        assert_eq!(lexical_fold_concurrency_override_from(Some("many")), None);
        assert_eq!(
            lexical_fold_concurrency_override_from(Some(" 3 ")),
            NonZeroUsize::new(3)
        );
        assert_eq!(
            lexical_fold_concurrency_override_from(Some("1_0")),
            NonZeroUsize::new(10)
        );
    }

    /// Every run in flight is budgeted at the per-output-byte factor; the
    /// runs in flight fit in the available-memory share, never exceed the
    /// engine default or the run count, and an override wins.
    #[test]
    fn fold_concurrency_is_bounded_by_memory_runs_and_the_engine_default() {
        let n = |value: usize| NonZeroUsize::new(value).expect("nonzero");
        let gib = 1_u64 << 30;
        let per_run = gib * FOLD_RUN_RESIDENT_BYTES_PER_OUTPUT_BYTE;
        let share = FOLD_MEMORY_SHARE_DIVISOR;
        // Nothing to overlap, or no memory reading: one run at a time.
        assert_eq!(lexical_fold_concurrency(0, gib, None, Some(u64::MAX)), n(1));
        assert_eq!(lexical_fold_concurrency(1, gib, None, Some(u64::MAX)), n(1));
        assert_eq!(lexical_fold_concurrency(8, gib, None, None), n(1));
        // The runs in flight fit in the share of available memory.
        assert_eq!(
            lexical_fold_concurrency(8, gib, None, Some(share * per_run * 2 - 1)),
            n(1)
        );
        assert_eq!(
            lexical_fold_concurrency(8, gib, None, Some(share * per_run * 2)),
            n(2)
        );
        assert_eq!(
            lexical_fold_concurrency(8, gib, None, Some(share * per_run * 3)),
            n(3)
        );
        assert_eq!(
            lexical_fold_concurrency(8, gib / 4, None, Some(share * per_run)),
            n(4),
            "smaller runs fit more at once"
        );
        // The engine default is the ceiling, and the run count bounds it.
        assert_eq!(
            lexical_fold_concurrency(8, gib, None, Some(u64::MAX)),
            DEFAULT_CONCAT_MERGE_RUN_CONCURRENCY
        );
        assert_eq!(lexical_fold_concurrency(3, gib, None, Some(u64::MAX)), n(3));
        assert_eq!(lexical_fold_concurrency(2, 0, None, Some(1)), n(1));
        assert_eq!(lexical_fold_concurrency(2, 0, None, Some(u64::MAX)), n(2));
        // An override is honoured up to the run count, whatever the memory.
        assert_eq!(lexical_fold_concurrency(8, gib, Some(n(6)), None), n(6));
        assert_eq!(lexical_fold_concurrency(3, gib, Some(n(6)), Some(0)), n(3));
        assert_eq!(
            lexical_fold_concurrency(8, gib, Some(n(1)), Some(u64::MAX)),
            n(1)
        );
    }

    /// Copy a closed index directory tree.
    fn copy_index_tree(from: &Path, to: &Path) {
        for entry in std::fs::read_dir(from).expect("read index directory") {
            let entry = entry.expect("index directory entry");
            let target = to.join(entry.file_name());
            if entry.file_type().expect("entry type").is_dir() {
                std::fs::create_dir_all(&target).expect("create directory");
                copy_index_tree(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), &target).expect("copy index file");
            }
        }
    }

    /// Two byte-identical copies of a closed, single-shard generation of
    /// `segments` committed segments of uneven content.
    fn copied_fold_fixtures(segments: u64) -> (tempfile::TempDir, tempfile::TempDir) {
        let first = tempfile::tempdir().expect("fold fixture directory");
        {
            let config = QuillConfig {
                deterministic_ingest: true,
                ..cass_quill_config()
            };
            let mut index = QuillCassIndex::open_or_create_with_config(first.path(), &config)
                .expect("open fold fixture");
            for segment in 0..segments {
                let batch: Vec<_> = (0..6 + segment % 3)
                    .map(|msg_idx| {
                        sample(
                            &format!("fold-{segment}"),
                            msg_idx,
                            &format!("fold token{} wave{} message", msg_idx % 5, segment % 4),
                        )
                    })
                    .collect();
                index.add_cass_documents(&batch).expect("index fold batch");
                index.commit().expect("commit fold batch");
            }
        }
        let second = tempfile::tempdir().expect("fold fixture copy");
        copy_index_tree(first.path(), second.path());
        (first, second)
    }

    fn manifest_segments(index: &QuillCassIndex) -> Vec<frankensearch::quill::ManifestSegment> {
        index
            .index
            .snapshot()
            .expect("snapshot")
            .segments()
            .iter()
            .map(|segment| segment.manifest().clone())
            .collect()
    }

    fn fixed_fold_run(sources: &[u64], output_segment_id: u64) -> ConcatMergeRun {
        ConcatMergeRun {
            source_segment_ids: sources.to_vec(),
            output_segment_id,
            created_unix_s: 1_700_000_000,
        }
    }

    const FOLD_QUERIES: [&str; 5] = ["fold", "token3", "wave1 message", "token*", "fold-7"];

    /// Publish a large allocated-ID gap without creating a large segment.
    /// Every input remains dense. Only a concat crossing the gap would need
    /// multi-GiB dense metadata, so Quill's real size check refuses it.
    fn gh556_sparse_fold_fixture() -> tempfile::TempDir {
        let directory = tempfile::tempdir().expect("sparse fold directory");
        for half in 0..2 {
            if half == 1 {
                let path = directory.path();
                drive(|cx| async move {
                    let mut keeper =
                        KeeperSnapshot::open_writer(&cx, path, CASS_SEMANTIC_SCHEMA).await?;
                    let mut next = keeper.snapshot()?.next_manifest()?;
                    next.docid_high_watermark = 1 << 29;
                    keeper
                        .publish_with_intent(
                            &cx,
                            &next,
                            frankensearch::quill::PublishIntent::PreserveLiveDocuments,
                        )
                        .await?;
                    Ok::<(), KeeperError>(())
                })
                .expect("drive fixture publication")
                .expect("publish reserved document IDs");
            }
            let mut index =
                QuillCassIndex::open_or_create(directory.path()).expect("open fixture writer");
            for offset in 0..4 {
                index
                    .add_cass_documents(&[sample("sparse", 4 * half + offset, "fold sparse")])
                    .expect("append searchable document");
                index.commit().expect("publish dense segment");
            }
        }
        directory
    }

    #[test]
    fn gh556_oversized_fold_keeps_published_prefix_and_finishes_remaining_runs() {
        for concurrency in [NonZeroUsize::MIN, NonZeroUsize::new(3).expect("nonzero")] {
            let directory = gh556_sparse_fold_fixture();
            let mut index = QuillCassIndex::open_or_create(directory.path()).expect("reopen");
            let before = manifest_segments(&index);
            assert_eq!(before.len(), 8);
            assert!(before[4].docid_lo >= 1 << 29);
            let ids: Vec<_> = before.iter().map(|segment| segment.segment_id).collect();
            let planned = [
                fixed_fold_run(&ids[..2], 0xF01D_0101),
                fixed_fold_run(&ids[2..6], 0xF01D_0102),
                fixed_fold_run(&ids[6..], 0xF01D_0103),
            ];
            let hits = |index: &QuillCassIndex| {
                generation_witness(index, &["fold"])
                    .into_iter()
                    .filter(|line| !line.starts_with("segment "))
                    .collect::<Vec<_>>()
            };
            let expected = hits(&index);
            assert!(!index.concat_merge_planned(&planned[1]).expect("size check"));
            assert_eq!(
                manifest_segments(&index),
                before,
                "refusal must not publish"
            );
            index
                .publish_fold_runs(&planned, concurrency)
                .expect("fold both sides of the refused run and its neighbors");
            let after = manifest_segments(&index);
            assert_eq!(after.len(), 4);
            assert_eq!(after[0].segment_id, planned[0].output_segment_id);
            assert_eq!(after[3].segment_id, planned[2].output_segment_id);
            for (merged, sources) in after.iter().zip(before.as_chunks::<2>().0) {
                assert_eq!(merged.docid_lo, sources[0].docid_lo);
                assert_eq!(merged.docid_hi, sources[1].docid_hi);
                assert_eq!(merged.doc_count, 2);
            }
            // The irreducible two-segment refusal is a no-op, without a
            // phantom publication or a retry against the same pair.
            let across = [after[1].segment_id, after[2].segment_id];
            assert!(
                !index
                    .concat_merge_run(&across, usize::MAX)
                    .expect("leave pair")
            );
            assert_eq!(manifest_segments(&index), after);
            drop(index);
            let mut reopened = QuillCassIndex::open_or_create(directory.path()).expect("reopen");
            assert_eq!(hits(&reopened), expected, "ranks, identities and counts");
            reopened
                .add_cass_documents(&[sample("sparse", 8, "next append")])
                .expect("append after bounded fold");
            reopened.commit().expect("publish later document");
            assert_eq!(reopened.doc_count().expect("count later document"), 9);
        }
    }

    #[test]
    fn gh556_mid_ingest_fold_publishes_at_most_one_smaller_run() {
        let directory = gh556_sparse_fold_fixture();
        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("reopen");
        let _cap = lexical_merge_max_output_bytes_for_test(u64::MAX);
        assert!(
            index
                .fold_largest_small_run(i64::MAX)
                .expect("bounded fold")
        );
        let after = manifest_segments(&index);
        assert_eq!(after.len(), 5);
        assert_eq!(after[0].doc_count, 4);
        assert!(after[1..].iter().all(|segment| segment.doc_count == 1));
    }

    /// Under the same output identities, the concurrent fold publishes the
    /// serial fold's segments byte for byte (same `file_xxh3`, length, docid
    /// range, seal sequence) in plan order, and a stop after any prefix of
    /// runs leaves the serial fold's state.
    #[test]
    fn concurrent_fold_publishes_the_serial_folds_bytes_in_plan_order() {
        let (serial_dir, concurrent_dir) = copied_fold_fixtures(12);
        let mut serial = QuillCassIndex::open_or_create(serial_dir.path()).expect("open serial");
        let mut concurrent =
            QuillCassIndex::open_or_create(concurrent_dir.path()).expect("open concurrent");
        let before = manifest_segments(&serial);
        assert_eq!(before, manifest_segments(&concurrent), "copies start equal");
        let ids: Vec<u64> = before.iter().map(|segment| segment.segment_id).collect();
        assert_eq!(ids.len(), 12);
        let outputs = [0xF01D_0001_u64, 0xF01D_0002, 0xF01D_0003, 0xF01D_0004];
        assert!(outputs.iter().all(|output| !ids.contains(output)));
        // Disjoint consecutive runs of uneven length; segment 5 stays alone.
        let planned = [
            fixed_fold_run(&ids[0..2], outputs[0]),
            fixed_fold_run(&ids[2..5], outputs[1]),
            fixed_fold_run(&ids[6..8], outputs[2]),
            fixed_fold_run(&ids[8..12], outputs[3]),
        ];
        let four = NonZeroUsize::new(4).expect("nonzero");

        serial
            .publish_fold_runs(&planned[..2], NonZeroUsize::MIN)
            .expect("serial prefix");
        concurrent
            .publish_fold_runs(&planned[..2], four)
            .expect("concurrent prefix");
        assert_eq!(
            manifest_segments(&serial),
            manifest_segments(&concurrent),
            "a stop after two runs leaves the same published prefix"
        );

        serial
            .publish_fold_runs(&planned[2..], NonZeroUsize::MIN)
            .expect("serial rest");
        concurrent
            .publish_fold_runs(&planned[2..], four)
            .expect("concurrent rest");
        let folded = manifest_segments(&serial);
        assert_eq!(folded, manifest_segments(&concurrent));
        assert_eq!(
            folded
                .iter()
                .map(|segment| segment.segment_id)
                .collect::<Vec<_>>(),
            vec![outputs[0], outputs[1], ids[5], outputs[2], outputs[3]],
            "outputs replace their runs in manifest order"
        );
        assert!(
            folded
                .windows(2)
                .all(|pair| pair[0].docid_hi <= pair[1].docid_lo),
            "{folded:?}"
        );
        assert_eq!(
            generation_witness(&serial, &FOLD_QUERIES),
            generation_witness(&concurrent, &FOLD_QUERIES)
        );
        let expected_docs: u64 = (0..12).map(|segment| 6 + segment % 3).sum();
        assert_eq!(serial.doc_count().expect("doc count"), expected_docs);
        assert_eq!(concurrent.doc_count().expect("doc count"), expected_docs);
    }

    /// A run that cannot publish fails the concurrent fold with the serial
    /// fold's error, naming that run, after the same earlier runs published.
    #[test]
    fn concurrent_fold_fails_where_the_serial_fold_fails_and_keeps_its_prefix() {
        let (serial_dir, concurrent_dir) = copied_fold_fixtures(10);
        let mut serial = QuillCassIndex::open_or_create(serial_dir.path()).expect("open serial");
        let mut concurrent =
            QuillCassIndex::open_or_create(concurrent_dir.path()).expect("open concurrent");
        let ids: Vec<u64> = manifest_segments(&serial)
            .iter()
            .map(|segment| segment.segment_id)
            .collect();
        // The second run's output id is still live (a source of the third).
        let planned = [
            fixed_fold_run(&ids[0..2], 0xF01D_0011),
            fixed_fold_run(&ids[2..5], ids[6]),
            fixed_fold_run(&ids[5..9], 0xF01D_0013),
        ];
        let serial_error = format!(
            "{:#}",
            serial
                .publish_fold_runs(&planned, NonZeroUsize::MIN)
                .expect_err("serial fold must refuse a live output id")
        );
        let concurrent_error = format!(
            "{:#}",
            concurrent
                .publish_fold_runs(&planned, NonZeroUsize::new(4).expect("nonzero"))
                .expect_err("concurrent fold must refuse a live output id")
        );
        assert_eq!(concurrent_error, serial_error);
        assert!(
            serial_error.starts_with("concat-merging 3 Quill CASS segments: "),
            "{serial_error}"
        );
        let after = manifest_segments(&concurrent);
        assert_eq!(after, manifest_segments(&serial));
        assert_eq!(after.len(), 9, "only the first run published");
        assert_eq!(after[0].segment_id, 0xF01D_0011);
        assert_eq!(
            generation_witness(&serial, &FOLD_QUERIES),
            generation_witness(&concurrent, &FOLD_QUERIES)
        );
    }

    /// The production capped fold, concurrent and one run at a time, folds
    /// the same plan into the same generation: segment layout, seal order,
    /// live count, and ranked answers with score bits. Only the randomly
    /// drawn output ids (random in the serial fold as well) differ.
    #[test]
    fn concurrent_capped_fold_folds_the_serial_plan_into_the_same_generation() {
        let (serial_dir, concurrent_dir) = copied_fold_fixtures(12);
        let mut serial = QuillCassIndex::open_or_create(serial_dir.path()).expect("open serial");
        let mut concurrent =
            QuillCassIndex::open_or_create(concurrent_dir.path()).expect("open concurrent");
        let before = serial
            .published_segment_fold_profile()
            .expect("fold profile");
        let cap = estimated_fold_output_bytes(&before[..3]);
        let planned = plan_capped_merge_runs(&before, cap);
        assert!(planned.len() >= 3, "several runs to overlap: {planned:?}");
        let folded_away: usize = planned.iter().map(|run| run.len() - 1).sum();

        serial
            .fold_capped_runs(cap, usize::MAX, NonZeroUsize::new(1))
            .expect("serial capped fold");
        concurrent
            .fold_capped_runs(cap, usize::MAX, NonZeroUsize::new(4))
            .expect("concurrent capped fold");
        let layout = |index: &QuillCassIndex| {
            manifest_segments(index)
                .into_iter()
                .map(|segment| {
                    (
                        segment.seal_seq,
                        segment.docid_lo,
                        segment.docid_hi,
                        segment.doc_count,
                        segment.tombstones,
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(layout(&serial), layout(&concurrent));
        assert_eq!(layout(&serial).len(), before.len() - folded_away);
        assert_eq!(
            generation_witness(&serial, &FOLD_QUERIES),
            generation_witness(&concurrent, &FOLD_QUERIES)
        );
        let input_ids: Vec<u64> = before.iter().map(|segment| segment.segment_id).collect();
        let new_ids: Vec<u64> = manifest_segments(&concurrent)
            .iter()
            .map(|segment| segment.segment_id)
            .filter(|id| !input_ids.contains(id))
            .collect();
        assert_eq!(new_ids.len(), planned.len(), "one fresh id per run");
    }

    // GH #446: the sampler's decision core — first sample is a baseline, then
    // footprint growth OR a real CPU advance counts as engine work; a frozen
    // engine (nothing written, no CPU) never ticks.
    #[test]
    fn engine_liveness_tracker_ticks_on_footprint_or_cpu_advance_only() {
        let sample = |bytes: u64, files: u64, cpu_ms: u64| EngineLivenessSample {
            directory_footprint: (bytes, files),
            process_cpu_time: Some(Duration::from_millis(cpu_ms)),
        };
        let mut tracker = EngineLivenessTracker::default();
        assert!(!tracker.observe(sample(100, 2, 1_000)), "baseline");
        assert!(
            !tracker.observe(sample(100, 2, 1_010)),
            "wedged: 10ms CPU, no writes"
        );
        assert!(
            tracker.observe(sample(4_096, 3, 1_012)),
            "segment file written"
        );
        assert!(!tracker.observe(sample(4_096, 3, 1_020)), "quiet again");
        assert!(
            tracker.observe(sample(4_096, 3, 1_120)),
            "CPU-bound merge stretch"
        );
        assert!(
            tracker.observe(sample(2_048, 3, 1_121)),
            "size-neutral rewrite shrank"
        );
        assert!(tracker.observe(sample(2_048, 2, 1_122)), "file count moved");

        // Without CPU telemetry only the footprint can prove progress.
        let mut tracker = EngineLivenessTracker::default();
        let no_cpu = |bytes: u64| EngineLivenessSample {
            directory_footprint: (bytes, 1),
            process_cpu_time: None,
        };
        assert!(!tracker.observe(no_cpu(1)));
        assert!(!tracker.observe(no_cpu(1)));
        assert!(tracker.observe(no_cpu(2)));
    }

    /// GH #450: a long blocking call that keeps growing a watched file must
    /// post liveness ticks so the #258 stall detector does not call it a stall.
    #[test]
    fn run_with_liveness_ticks_reports_progress_for_a_long_growing_op() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let watched = tmp.path().join("archive.db");
        std::fs::write(&watched, b"seed").expect("seed");
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let heartbeat: EngineHeartbeat = {
            let ticks = Arc::clone(&ticks);
            Arc::new(move || {
                ticks.fetch_add(1, Ordering::Relaxed);
            })
        };

        let result = run_with_liveness_ticks(vec![watched.clone()], heartbeat, || {
            // Three sample intervals: one to take the baseline, two that can
            // observe growth.
            for step in 0..3 {
                std::fs::write(&watched, vec![b'x'; 1024 * (step + 1)]).expect("grow");
                std::thread::sleep(ENGINE_LIVENESS_SAMPLE_INTERVAL + Duration::from_millis(250));
            }
            "done"
        });

        assert_eq!(result, "done");
        assert!(
            ticks.load(Ordering::Relaxed) > 0,
            "a growing archive must post at least one liveness tick"
        );
    }

    /// Dropping a probe ends its sampler at once. It used to sleep out the
    /// rest of a whole sample interval first, which put a one-second floor
    /// on every storage open and Quill index drop: an empty `cass index`
    /// took 2.4 s, all of it in two such waits.
    #[test]
    fn dropping_a_liveness_probe_does_not_wait_out_the_sample_interval() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let probe = EngineLivenessProbe::spawn(vec![tmp.path().to_path_buf()], Arc::new(|| {}));
        // Let the sampler enter its wait.
        std::thread::sleep(Duration::from_millis(50));
        let started = std::time::Instant::now();
        drop(probe);
        let elapsed = started.elapsed();
        assert!(
            elapsed < ENGINE_LIVENESS_SAMPLE_INTERVAL / 2,
            "dropping the probe took {elapsed:?}"
        );
    }

    #[test]
    fn engine_liveness_sample_reads_real_footprint_and_cpu() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join("nested")).expect("nested dir");
        std::fs::write(tmp.path().join("a.bin"), [0u8; 10]).expect("a");
        std::fs::write(tmp.path().join("nested").join("b.bin"), [0u8; 5]).expect("b");
        let sample = EngineLivenessSample::capture(&[tmp.path().to_path_buf()]);
        assert_eq!(sample.directory_footprint, (15, 2));
        // GH #450: a watch target may be a plain file (a database and its
        // sidecars) or missing entirely.
        assert_eq!(
            watch_target_footprint(&[
                tmp.path().join("a.bin"),
                tmp.path().join("nested").join("b.bin"),
                tmp.path().join("absent.bin"),
            ]),
            (15, 2),
            "file targets sum their own sizes; a missing target contributes nothing"
        );
        assert_eq!(
            directory_footprint(&tmp.path().join("does-not-exist")),
            (0, 0),
            "an unreadable directory is an empty footprint, never an error"
        );
        if cfg!(unix) {
            assert!(
                sample.process_cpu_time.is_some(),
                "getrusage must work on unix"
            );
        }
    }

    #[test]
    fn quill_reader_validation_ticks_the_installed_heartbeat() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let mut index = QuillCassIndex::open_or_create(tmp.path()).expect("open");
        index
            .add_cass_documents(&[sample("s1", 0, "verified reader work")])
            .expect("accumulate");
        index.commit().expect("commit");
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sink = Arc::clone(&ticks);
        index.set_heartbeat(Some(Arc::new(move || {
            sink.fetch_add(1, Ordering::Relaxed);
        })));
        index.reader().expect("validated reader");
        assert!(ticks.load(Ordering::Relaxed) > 0);
        index.set_heartbeat(None);
        let before = ticks.load(Ordering::Relaxed);
        index.reader().expect("read without heartbeat");
        assert_eq!(ticks.load(Ordering::Relaxed), before);
    }

    /// Real sink work must reach the heartbeat: accumulate and commit each
    /// tick synchronously, and clearing the heartbeat stops the ticks.
    #[test]
    fn quill_sink_work_ticks_the_installed_heartbeat() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let mut index = QuillCassIndex::open_or_create(tmp.path()).expect("open");
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sink = Arc::clone(&ticks);
        index.set_heartbeat(Some(Arc::new(move || {
            sink.fetch_add(1, Ordering::Relaxed);
        })));

        index
            .add_cass_documents(&[sample("s1", 0, "alpha beta"), sample("s1", 1, "gamma")])
            .expect("accumulate");
        let after_accumulate = ticks.load(Ordering::Relaxed);
        assert!(
            after_accumulate >= 1,
            "accumulate must tick: {after_accumulate}"
        );
        index.commit().expect("commit");
        let after_commit = ticks.load(Ordering::Relaxed);
        assert!(after_commit > after_accumulate, "commit must tick");
        index.force_merge().expect("merge");
        let after_merge = ticks.load(Ordering::Relaxed);
        assert!(after_merge > after_commit, "compaction must tick");

        index.set_heartbeat(None);
        index
            .add_cass_documents(&[sample("s2", 0, "delta")])
            .expect("accumulate without heartbeat");
        index.commit().expect("commit without heartbeat");
        assert_eq!(
            ticks.load(Ordering::Relaxed),
            after_merge,
            "a cleared heartbeat must never be invoked again"
        );
        assert_eq!(index.doc_count().expect("doc count"), 3);
    }

    fn sample(source_id: &str, msg_idx: u64, content: &str) -> QuillCassDocument {
        QuillCassDocument {
            agent: "claude".to_owned(),
            workspace: Some("cass".to_owned()),
            workspace_original: Some("cass".to_owned()),
            source_path: format!("/transcripts/{source_id}.jsonl"),
            msg_idx,
            created_at: Some(1_700_000_000),
            title: Some("bridge session".to_owned()),
            content: content.to_owned(),
            source_id: source_id.to_owned(),
            origin_kind: "local".to_owned(),
            origin_host: None,
            conversation_id: Some(1),
        }
    }

    /// A batch varied in every column the projection reads: absent optional
    /// fields, non-ASCII words, content past the edge-ngram prefix and preview
    /// caps, and empty content.
    fn projection_batch(len: u64) -> Vec<QuillCassDocument> {
        (0..len)
            .map(|msg_idx| {
                let mut document = sample(&format!("source-{}", msg_idx % 7), msg_idx, "");
                document.content = match msg_idx % 5 {
                    0 => String::new(),
                    1 => "naïve café — 東京 🦀 rust-lang ".repeat(1 + (msg_idx % 3) as usize),
                    2 => format!("token{msg_idx} longwordprefixcapture ").repeat(300),
                    3 => format!("short message {msg_idx}"),
                    _ => format!("error: test {msg_idx} failed in function import TODO"),
                };
                if msg_idx % 3 == 0 {
                    document.title = None;
                }
                if msg_idx % 4 == 0 {
                    document.workspace = None;
                    document.workspace_original = None;
                }
                if msg_idx % 6 == 0 {
                    document.origin_host = Some(format!("host-{}", msg_idx % 2));
                }
                document.conversation_id = (msg_idx % 11 != 0).then_some((msg_idx / 10) as i64);
                document.created_at = (msg_idx % 13 != 0).then_some(1_700_000_000 + msg_idx as i64);
                document
            })
            .collect()
    }

    /// Projecting on the rayon pool must hand the engine exactly the serial
    /// projection, document for document and in input order, from both the
    /// owned and the borrowed entry points.
    #[test]
    fn pooled_projection_matches_the_serial_projection_in_input_order() {
        let documents = projection_batch(1_500);
        let serial: Vec<SchemaDocument> = documents
            .iter()
            .map(legacy_v9::to_schema_document)
            .collect();
        let refs: Vec<CassDocumentRef<'_>> =
            documents.iter().map(QuillCassDocument::as_ref).collect();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("projection pool");
        let (owned, borrowed) = pool.install(|| {
            (
                project_cass_documents(&documents),
                project_cass_document_refs(&refs),
            )
        });
        assert_eq!(owned, serial, "owned batch");
        assert_eq!(borrowed, serial, "borrowed batch");
        set_serial_projection_for_ab(true);
        let incumbent = project_cass_document_refs(&refs);
        set_serial_projection_for_ab(false);
        assert_eq!(incumbent, serial, "the A/B incumbent arm");
        assert!(project_cass_document_refs(&[]).is_empty());
        assert!(project_cass_documents(&[]).is_empty());
    }

    /// Segment layout, live count, and ranked hits (score bits, global docid,
    /// document id) of one committed generation.
    fn generation_witness(index: &QuillCassIndex, queries: &[&str]) -> Vec<String> {
        let mut witness: Vec<String> = index
            .published_segment_fold_profile()
            .expect("segment profile")
            .iter()
            .map(|segment| {
                format!(
                    "segment {}..{} docs {}",
                    segment.docid_lo, segment.docid_hi, segment.doc_count
                )
            })
            .collect();
        witness.push(format!("live {}", index.doc_count().expect("doc count")));
        let reader = index.reader().expect("reader");
        let parser = frankensearch::quill::query::CassQueryParser::new(CASS_SEMANTIC_SCHEMA)
            .expect("CASS query parser");
        for query in queries {
            let parsed = parser.parse(
                query,
                &frankensearch::quill::query::CassQueryFilters::default(),
            );
            let page = search_paginated(&reader, &parsed.query, 500, 0, true).expect("search");
            witness.push(format!("{query:?} total {:?}", page.total_count));
            witness.extend(page.hits.iter().map(|hit| {
                format!(
                    "{:08x} {} {}",
                    hit.bm25_score.to_bits(),
                    hit.global_docid,
                    hit.document_id
                )
            }));
        }
        witness
    }

    /// The pooled projection must build the same generation as the serial
    /// one through the add and the upsert entry points.
    #[test]
    fn pooled_projection_indexes_the_same_generation_as_the_serial_projection() {
        let documents = projection_batch(600);
        let refs: Vec<CassDocumentRef<'_>> =
            documents.iter().map(QuillCassDocument::as_ref).collect();
        let queries = ["error", "token5*", "café", "東京", "short message", "rust"];
        let build = |serial: bool| {
            set_serial_projection_for_ab(serial);
            let directory = tempfile::tempdir().expect("bridge index directory");
            let mut index =
                QuillCassIndex::open_or_create(directory.path()).expect("open or create");
            for batch in refs.chunks(128) {
                index.add_cass_document_refs(batch).expect("add batch");
            }
            index.commit().expect("commit adds");
            let added = generation_witness(&index, &queries);
            index
                .upsert_cass_document_refs(&refs[100..300])
                .expect("upsert batch");
            index.commit().expect("commit upserts");
            let upserted = generation_witness(&index, &queries);
            set_serial_projection_for_ab(false);
            (added, upserted)
        };
        let incumbent = build(true);
        let candidate = build(false);
        assert!(incumbent.0.len() > queries.len() + 2, "{:?}", incumbent.0);
        assert_eq!(candidate.0, incumbent.0, "added generation");
        assert_eq!(candidate.1, incumbent.1, "upserted generation");
    }

    /// The bridge must drive a full write/commit/read cycle from sync code.
    ///
    /// This is the claim the whole module exists to support: cass's
    /// synchronous lexical layer can operate an async engine without any
    /// caller becoming `async`.
    #[test]
    fn bridge_round_trips_documents_without_an_async_caller() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("open or create");
        index
            .add_cass_documents(&[
                sample("alpha", 0, "the borrow checker rejected this lifetime"),
                sample("beta", 1, "tokenizer throughput regressed"),
            ])
            .expect("index documents");
        index.commit().expect("commit");
        assert_eq!(index.doc_count().expect("doc count"), 2);
    }

    /// A commit stopped between writing its MANIFEST proposal and claiming the
    /// generation leaves a file that no later commit can match.
    #[test]
    fn an_unclaimed_manifest_proposal_no_longer_blocks_the_next_commit() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let path = directory.path();
        let mut index = QuillCassIndex::open_or_create(path).expect("open or create");
        index
            .add_cass_documents(&[sample("alpha", 0, "published document")])
            .expect("index one document");
        index.commit().expect("commit");
        drop(index);
        let next = frankensearch::quill::load_manifest_pair(path)
            .expect("published manifest")
            .manifest
            .generation
            + 1;
        let proposal = path.join(format!(".tmp-manifest-{next}"));
        let sidecar = path.join(format!(".tmp-manifest-{next}.fec"));
        let unrelated = path.join(format!(".tmp-manifest-{}", next + 1));
        for (file, bytes) in [
            (&proposal, "interrupted proposal"),
            (&sidecar, "its sidecar"),
            (&unrelated, "another generation"),
        ] {
            std::fs::write(file, bytes).expect("plant a leftover");
        }

        // Control: opening the writer does not recover this by itself.
        let mut blocked = QuillCassIndex::open_or_create(path).expect("reopen");
        blocked
            .add_cass_documents(&[sample("beta", 1, "blocked document")])
            .expect("accumulate a document");
        let error = blocked.commit().expect_err("the leftover blocks a commit");
        assert!(
            error.to_string().contains("temp conflicts"),
            "unexpected failure: {error}"
        );
        drop(blocked);

        let mut index = QuillCassIndex::open_or_create(path).expect("reopen");
        index
            .retire_unclaimed_manifest()
            .expect("move the leftover aside");
        assert!(!proposal.exists() && !sidecar.exists());
        assert_eq!(
            std::fs::read(&unrelated).expect("other generation"),
            b"another generation"
        );
        let mut retired: Vec<_> = std::fs::read_dir(path)
            .expect("index directory")
            .map(|entry| entry.expect("index entry").path())
            .filter(|file| {
                file.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with(&format!(".tmp-abandoned-manifest-{next}-"))
                    })
            })
            .map(|file| std::fs::read_to_string(file).expect("retired bytes"))
            .collect();
        retired.sort();
        assert_eq!(retired, ["interrupted proposal", "its sidecar"]);

        index
            .add_cass_documents(&[sample("beta", 1, "second published document")])
            .expect("index another document");
        index.commit().expect("commit after recovery");
        assert_eq!(index.doc_count().expect("doc count"), 2);
    }

    /// A claimed generation belongs to Quill's own recovery, and only a regular
    /// file can be an interrupted proposal.
    #[test]
    fn only_an_unclaimed_regular_manifest_proposal_is_retired() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let path = directory.path();
        let index = QuillCassIndex::open_or_create(path).expect("open or create");
        index
            .retire_unclaimed_manifest()
            .expect("nothing to retire is not an error");
        let next = frankensearch::quill::load_manifest_pair(path)
            .expect("published manifest")
            .manifest
            .generation
            + 1;
        let proposal = path.join(format!(".tmp-manifest-{next}"));
        let sidecar = path.join(format!(".tmp-manifest-{next}.fec"));
        std::fs::create_dir(&sidecar).expect("a directory in the sidecar's place");
        index
            .retire_unclaimed_manifest()
            .expect("a directory is left alone");
        assert!(sidecar.is_dir());

        std::fs::write(&proposal, "claimed proposal").expect("plant a proposal");
        let claim = path.join(format!("gen-{next}.claim"));
        std::fs::write(&claim, "").expect("plant a claim");
        index
            .retire_unclaimed_manifest()
            .expect("a claimed generation is left alone");
        assert_eq!(
            std::fs::read(&proposal).expect("claimed proposal"),
            b"claimed proposal"
        );
        assert!(claim.is_file());
    }

    /// Counting documents on a writer reads its verified snapshot. A reader
    /// open re-hashes every segment, so a no-op `cass index` that asked for
    /// the count several times read the whole lexical index each time.
    #[test]
    fn writer_doc_count_tracks_commits_without_opening_a_reader() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("open or create");
        index
            .add_cass_documents(&[sample("alpha", 0, "first published document")])
            .expect("index one document");
        index.commit().expect("commit");
        let opens = reader_open_count();
        assert_eq!(index.doc_count().expect("doc count"), 1);
        index
            .add_cass_documents(&[sample("beta", 1, "second published document")])
            .expect("index another document");
        assert_eq!(
            index.doc_count().expect("doc count before commit"),
            1,
            "an uncommitted document is not published"
        );
        index.commit().expect("commit");
        assert_eq!(index.doc_count().expect("doc count"), 2);
        assert_eq!(reader_open_count(), opens, "doc_count opened a reader");
        // A fresh reader agrees with the writer's count.
        assert_eq!(
            index.reader().expect("reader").doc_count().expect("count"),
            2
        );
    }

    /// GH #539: merge-policy and progress observations must not admit a new
    /// reader (and hash the whole archive) after every incremental commit.
    #[test]
    fn writer_segment_count_tracks_commits_without_opening_a_reader() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("open or create");
        let opens = reader_open_count();
        assert_eq!(index.segment_count().expect("empty segment count"), 0);
        assert_eq!(index.doc_count().expect("empty document count"), 0);

        for batch in 0..3_u64 {
            index
                .add_cass_documents(&[sample(
                    &format!("batch-{batch}"),
                    0,
                    "a committed segment count fixture",
                )])
                .expect("index one document");
            assert_eq!(
                index.segment_count().expect("count before commit"),
                usize::try_from(batch).expect("small count"),
                "uncommitted documents do not add a published segment"
            );
            assert_eq!(index.doc_count().expect("count before commit"), batch);
            index.commit().expect("commit batch");
            for _ in 0..3 {
                assert_eq!(
                    index.segment_count().expect("count after commit"),
                    usize::try_from(batch + 1).expect("small count")
                );
                assert_eq!(index.doc_count().expect("count after commit"), batch + 1);
            }
            index.commit().expect("no-op commit");
            assert_eq!(
                index.segment_count().expect("count after no-op commit"),
                usize::try_from(batch + 1).expect("small count"),
                "a no-op commit does not add a segment"
            );
        }
        assert_eq!(
            reader_open_count(),
            opens,
            "observing committed counts opened a reader"
        );
        let reader = index.reader().expect("independent reader");
        assert_eq!(reader.segment_count().expect("reader segment count"), 3);
        assert_eq!(reader.doc_count().expect("reader document count"), 3);
    }

    #[test]
    fn writer_segment_count_tracks_merge_and_deletion_without_opening_a_reader() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("open or create");
        for batch in 0..5_u64 {
            index
                .add_cass_documents(&[sample(
                    &format!("batch-{batch}"),
                    0,
                    "merge and deletion count fixture",
                )])
                .expect("index one document");
            index.commit().expect("commit batch");
        }
        let opens = reader_open_count();
        assert_eq!(index.segment_count().expect("count before merge"), 5);
        assert!(
            index
                .optimize_if_idle(1_700_000_000_000)
                .expect("merge idle segments")
        );
        assert_eq!(index.segment_count().expect("count after merge"), 1);
        assert_eq!(index.doc_count().expect("document count after merge"), 5);
        assert!(
            !index
                .optimize_if_idle(1_700_000_000_001)
                .expect("no-op optimization")
        );
        assert_eq!(
            reader_open_count(),
            opens,
            "the merge decision or count opened a reader"
        );
        {
            let reader = index.reader().expect("independent merged reader");
            assert_eq!(reader.segment_count().expect("reader segment count"), 1);
            assert_eq!(reader.doc_count().expect("reader document count"), 5);
        }

        let opens = reader_open_count();
        let removed = sample("batch-0", 0, "merge and deletion count fixture");
        let removed_id = legacy_v9::cass_document_identity(
            &removed.source_id,
            frankensearch::quill::cass::CassConversationKey::new(
                &removed.source_path,
                removed.conversation_id,
            ),
            removed.msg_idx,
        );
        index
            .delete_cass_document_ids(&[removed_id])
            .expect("delete one document");
        assert_eq!(index.segment_count().expect("count after deletion"), 1);
        assert_eq!(index.doc_count().expect("document count after deletion"), 4);
        assert_eq!(reader_open_count(), opens, "deletion count opened a reader");
        {
            let reader = index.reader().expect("independent reader after deletion");
            assert_eq!(reader.segment_count().expect("reader segment count"), 1);
            assert_eq!(reader.doc_count().expect("reader document count"), 4);
        }

        let opens = reader_open_count();
        index.delete_all().expect("publish empty successor");
        index.commit().expect("no-op commit after clearing");
        assert_eq!(index.segment_count().expect("empty segment count"), 0);
        assert_eq!(index.doc_count().expect("empty document count"), 0);
        assert_eq!(reader_open_count(), opens, "empty count opened a reader");
        let reader = index.reader().expect("independent empty reader");
        assert_eq!(reader.segment_count().expect("reader segment count"), 0);
        assert_eq!(reader.doc_count().expect("reader document count"), 0);
    }

    /// Without an admitted writer, the path-only observation keeps reader
    /// validation and distinguishes an unavailable publication from zero.
    #[test]
    fn live_segment_count_requires_a_readable_published_index() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let opens = reader_open_count();
        assert_eq!(live_segment_count(directory.path()), None);
        assert_eq!(
            reader_open_count(),
            opens,
            "missing manifest opened a reader"
        );

        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("open or create");
        assert_eq!(live_segment_count(directory.path()), Some(0));
        index
            .add_cass_documents(&[sample("alpha", 0, "validated segment count")])
            .expect("index one document");
        index.commit().expect("commit");
        drop(index);
        assert_eq!(live_segment_count(directory.path()), Some(1));

        // Both slots must be corrupt: a valid previous MANIFEST is a
        // legitimate recovery source, so damaging only the current slot
        // would not make the publication unreadable.
        std::fs::write(
            directory.path().join(QUILL_INDEX_MARKER),
            b"corrupt manifest",
        )
        .expect("corrupt current manifest");
        std::fs::write(
            directory.path().join("MANIFEST.prev"),
            b"corrupt previous manifest",
        )
        .expect("corrupt previous manifest");
        assert_eq!(
            live_segment_count(directory.path()),
            None,
            "unreadable is not an empty index"
        );
    }

    /// A reentrant bridge call must not re-enter `block_on` on one runtime.
    ///
    /// The thread-local slot is emptied while a future is in flight precisely
    /// so this nests instead of panicking; without that, any Quill call made
    /// from inside another Quill call would abort.
    #[test]
    fn bridge_nests_without_reentering_one_runtime() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let index = QuillCassIndex::open_or_create(directory.path()).expect("open or create");
        let nested = drive(|_cx| async {
            // A second bridge call while the first future is being driven.
            index.doc_count()
        });
        assert_eq!(
            nested
                .expect("initialize nested bridge")
                .expect("nested doc count"),
            0
        );
    }

    /// Linux cannot reserve a worker stack larger than its user address
    /// space. Exercise that real startup error without changing global limits
    /// or replacing the runtime with a fake failure, then retry normal indexing.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn bridge_runtime_spawn_failure_is_recoverable() -> Result<()> {
        assert!(
            shutdown_driver(),
            "clear any cached bridge before the refusal"
        );
        let operation_started = std::cell::Cell::new(false);
        let failure = drive_with_runtime_builder(
            || RuntimeBuilder::current_thread().thread_stack_size(1_usize << 60),
            |_cx| {
                operation_started.set(true);
                async {}
            },
        );
        let error = failure.expect_err("Linux must reject the impossible worker stack");
        let runtime_error = error
            .downcast_ref::<asupersync::error::Error>()
            .expect("retain the concrete Asupersync startup error");
        assert_eq!(runtime_error.kind(), asupersync::error::ErrorKind::Internal);
        assert!(
            runtime_error
                .to_string()
                .contains("failed to spawn worker thread"),
            "{error:#}"
        );
        assert!(
            error
                .to_string()
                .contains("check available memory and process/thread limits, then retry"),
            "{error:#}"
        );
        assert!(
            !operation_started.get(),
            "startup failure must not invoke the operation"
        );
        assert!(DRIVER.with(|slot| slot.borrow().is_none()));

        // The failed initialization must not poison either retry or publication.
        // Use the ordinary facade and a searchable document, not a success stub.
        let directory = tempfile::tempdir()?;
        let mut index = QuillCassIndex::open_or_create(directory.path())?;
        index.add_cass_documents(&[sample(
            "runtime-retry",
            0,
            "recoveredneedle after a runtime startup refusal",
        )])?;
        index.commit()?;
        let reader = index.reader()?;
        let parser = frankensearch::quill::query::CassQueryParser::new(CASS_SEMANTIC_SCHEMA)
            .expect("CASS query parser");
        let parsed = parser.parse(
            "recoveredneedle",
            &frankensearch::quill::query::CassQueryFilters::default(),
        );
        let page = search_paginated(&reader, &parsed.query, 10, 0, true)?;
        assert_eq!(page.hits.len(), 1);
        assert_eq!(page.total_count, Some(1));
        assert_eq!(page.doc_count, 1);
        drop(reader);
        drop(index);
        assert!(shutdown_driver(), "the retried bridge must drain");
        Ok(())
    }

    #[test]
    fn lexical_round_trip_restores_full_and_restricted_callers() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("outer runtime");
        runtime.block_on(async {
            let parent = Cx::current().expect("outer runtime context");
            for restricted in [false, true] {
                let restriction =
                    restricted.then(|| Cx::push_restriction(asupersync::cx::CapMask::none()));
                let caller = Cx::current().expect("caller context");
                let assert_caller = || {
                    let current = Cx::current().expect("restored caller context");
                    assert_eq!(current.task_id(), caller.task_id());
                    assert_eq!(current.region_id(), caller.region_id());
                    assert_eq!(current.capabilities(), caller.capabilities());
                    if restricted {
                        assert!(!current.capabilities().spawn);
                        assert!(!current.capabilities().io);
                    }
                };
                let directory = tempfile::tempdir().expect("bridge index directory").keep();
                eprintln!(
                    "retained lexical caller-restoration fixture: {}",
                    directory.display()
                );
                let mut index = QuillCassIndex::open_or_create(&directory).expect("open index");
                assert_caller();
                let content = "migration preserves the caller and searchable content";
                index
                    .add_cass_documents(&[sample("bridge", 0, content)])
                    .expect("stage document");
                index.commit().expect("publish document");
                assert_caller();

                let nested = drive(|_cx| async {
                    let mapping = Cx::current().expect("nested bridge context");
                    let count = index.doc_count().expect("nested published count");
                    let restored = Cx::current().expect("restored nested bridge context");
                    assert_eq!(restored.task_id(), mapping.task_id());
                    assert_eq!(restored.region_id(), mapping.region_id());
                    assert_eq!(restored.capabilities(), mapping.capabilities());
                    count
                });
                assert_eq!(nested.expect("initialize nested bridge"), 1);
                assert_caller();
                let reader = index.reader().expect("published reader");
                let parser =
                    frankensearch::quill::query::CassQueryParser::new(CASS_SEMANTIC_SCHEMA)
                        .expect("CASS query parser");
                let parsed = parser.parse(
                    "migration",
                    &frankensearch::quill::query::CassQueryFilters::default(),
                );
                let page = search_paginated(&reader, &parsed.query, 10, 0, true)
                    .expect("query published document");
                assert_eq!(page.hits.len(), 1);
                assert_eq!(page.total_count, Some(1));
                // Content is searchable but not stored in CASS_SEMANTIC_SCHEMA.
                // Exercise stored-field hydration with the fixture's title.
                assert_eq!(
                    stored_text(
                        &reader,
                        QuillCassFields::compiled().title,
                        page.hits[0].global_docid
                    )
                    .expect("hydrate title"),
                    Some("bridge session".to_owned())
                );
                assert_caller();
                drop(reader);
                drop(index);
                assert_caller();
                drop(restriction);
                let restored = Cx::current().expect("restored outer runtime context");
                assert_eq!(restored.task_id(), parent.task_id());
                assert_eq!(restored.region_id(), parent.region_id());
                assert_eq!(restored.capabilities(), parent.capabilities());
            }
        });
        assert!(shutdown_driver(), "Quill bridge runtime must drain");
        assert!(runtime.shutdown_timeout(Duration::from_secs(30)));
    }

    /// #440: the engine must not publish a MANIFEST on its own visibility
    /// cadence. With the engine default (1 s) a second ingest call after a
    /// one-second pause seals and publishes everything staged so far, which
    /// is precisely how a staging index ran ahead of the rebuild checkpoint.
    #[test]
    fn engine_publishes_only_on_explicit_commit() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("open or create");
        index
            .add_cass_documents(&[sample("alpha", 0, "first staged batch")])
            .expect("stage first batch");
        std::thread::sleep(std::time::Duration::from_millis(1_200));
        index
            .add_cass_documents(&[sample("alpha", 1, "second staged batch")])
            .expect("stage second batch");
        assert_eq!(
            index.doc_count().expect("published doc count"),
            0,
            "nothing may be published before CASS commits"
        );
        index.commit().expect("commit");
        assert_eq!(index.doc_count().expect("published doc count"), 2);
    }

    /// #440: a resumed rebuild re-adds documents the published authority may
    /// already hold. The upsert path must converge to one live document per
    /// identity where a plain add is (correctly) refused as a duplicate.
    #[test]
    fn upsert_refs_converge_where_add_refuses_duplicates() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("open or create");
        let published = [
            sample("alpha", 0, "published before the interruption"),
            sample("alpha", 1, "also published before the interruption"),
        ];
        index
            .add_cass_documents(&published)
            .expect("index published documents");
        index.commit().expect("publish");

        let duplicate = index.add_cass_documents(&published[..1]);
        assert!(
            duplicate
                .as_ref()
                .is_err_and(|error| error.to_string().contains("duplicate live document id")),
            "a plain re-add of a live identity must be refused: {duplicate:?}"
        );
        assert!(
            duplicate.as_ref().is_err_and(|error| {
                error
                    .downcast_ref::<frankensearch::quill::QuillIndexError>()
                    .is_some()
            }),
            "ingest errors must retain the typed engine cause: {duplicate:?}"
        );

        assert_eq!(index.doc_count().expect("unchanged published count"), 2);

        let replay = [
            published[0].clone(),
            published[1].clone(),
            sample("alpha", 2, "new after the interruption"),
        ];
        let refs: Vec<_> = replay.iter().map(QuillCassDocument::as_ref).collect();
        index
            .upsert_cass_document_refs(&refs)
            .expect("upsert converges on the published identities");
        index.commit().expect("publish replay");
        assert_eq!(index.doc_count().expect("doc count"), 3);
    }

    /// GH #456: the merge planner keeps every run under the byte cap, skips
    /// oversized segments, and never emits a single-segment run.
    #[test]
    fn capped_merge_runs_respect_the_output_byte_cap() {
        // Dense: every segment's hull is exactly its own docids, so the
        // estimate is bytes plus `FOLD_HULL_BYTES_PER_DOCID` per docid.
        let dense = |id: u64, bytes: u64, lo: u64, docs: u64| SegmentFoldProfile {
            segment_id: id,
            file_len: bytes,
            docid_lo: lo,
            docid_hi: lo + docs,
            doc_count: docs,
        };
        let profile = [
            dense(1, 300, 0, 1),
            dense(2, 300, 1, 1),
            dense(3, 300, 2, 1),
            dense(4, 300, 3, 1),
            dense(5, 2_000, 4, 1),
            dense(6, 100, 5, 1),
            dense(7, 100, 6, 1),
        ];
        let h = FOLD_HULL_BYTES_PER_DOCID;
        // 1..=3: 900 + 3h fits exactly; adding 4 -> 1200 + 4h does not.
        // 5 alone: 2000 + h is oversized. 6+7: 200 + 2h fits.
        assert_eq!(
            plan_capped_merge_runs(&profile, 900 + 3 * h),
            vec![vec![1, 2, 3], vec![6, 7]],
            "four 300-byte segments do not fit; segment 5 is oversized; 4 stands alone"
        );
        assert_eq!(
            plan_capped_merge_runs(&profile, u64::MAX),
            vec![vec![1, 2, 3, 4, 5, 6, 7]],
            "an unbounded cap folds everything into one run"
        );
        assert_eq!(
            plan_capped_merge_runs(&profile, 200 + 2 * h),
            vec![vec![6, 7]],
            "only the two 100-byte segments fit together"
        );
        assert!(
            plan_capped_merge_runs(&profile, 100 + h - 1).is_empty(),
            "a cap below every segment folds nothing"
        );
        assert!(plan_capped_merge_runs(&[dense(9, 10, 0, 1)], 1_000).is_empty());
        assert!(plan_capped_merge_runs(&[], 1_000).is_empty());

        // Sparse: two tiny segments a whole lease apart cost the hull, not
        // their bytes — the shape of a session-built archive (#453).
        let lease = 65_536_u64;
        let sparse = [
            dense(1, 3_000, 0, 2),
            dense(2, 3_000, lease, 2),
            dense(3, 3_000, 2 * lease, 2),
        ];
        let hull_two = 6_000 + (lease + 2) * FOLD_HULL_BYTES_PER_DOCID;
        assert!(
            plan_capped_merge_runs(&sparse, hull_two - 1).is_empty(),
            "under the two-lease hull cost nothing folds"
        );
        assert_eq!(
            plan_capped_merge_runs(&sparse, hull_two),
            vec![vec![1, 2]],
            "exactly the two-lease hull folds the first pair and leaves the third"
        );
        assert_eq!(
            plan_capped_merge_runs(&sparse, u64::MAX),
            vec![vec![1, 2, 3]]
        );
    }

    /// GH #498: no planned fold may hold more documents than a Quill posting
    /// list can reopen, however generous the byte cap. The reporter's
    /// generation was 7,113,816 documents; a single fold of it failed with
    /// "posting validation limit 4194304 exceeded by declared doc_freq".
    #[test]
    fn capped_merge_runs_never_exceed_the_engine_posting_limit() {
        assert_eq!(
            MAX_FOLD_OUTPUT_DOCS, 4_194_304,
            "the bound must be the limit the engine reports in #498"
        );
        let dense = |id: u64, lo: u64, docs: u64| SegmentFoldProfile {
            segment_id: id,
            file_len: docs,
            docid_lo: lo,
            docid_hi: lo + docs,
            doc_count: docs,
        };
        let docs = 889_227_u64;
        let generation: Vec<_> = (0..8_u64)
            .map(|index| dense(index + 1, index * docs, docs))
            .collect();
        assert!(
            fold_doc_count(&generation) > MAX_FOLD_OUTPUT_DOCS,
            "the whole generation is one fold the engine would refuse"
        );
        let runs = plan_capped_merge_runs(&generation, u64::MAX);
        assert_eq!(runs, vec![vec![1, 2, 3, 4], vec![5, 6, 7, 8]]);
        for run in &runs {
            let folded: Vec<_> = generation
                .iter()
                .filter(|segment| run.contains(&segment.segment_id))
                .copied()
                .collect();
            assert!(fold_doc_count(&folded) <= MAX_FOLD_OUTPUT_DOCS, "{run:?}");
        }

        // The bound is inclusive: exactly the limit folds, one more does not.
        let half = MAX_FOLD_OUTPUT_DOCS / 2;
        assert_eq!(
            plan_capped_merge_runs(&[dense(1, 0, half), dense(2, half, half)], u64::MAX),
            vec![vec![1, 2]]
        );
        assert!(
            plan_capped_merge_runs(&[dense(1, 0, half), dense(2, half, half + 1)], u64::MAX)
                .is_empty()
        );

        // Tombstoned documents keep their postings until compaction, so the
        // bound counts physical documents, not live ones: two segments whose
        // live rows are small but whose physical rows sum past the limit stay
        // apart, including through the comparable-sibling recovery pass.
        let big = 40_000_000_u64;
        let live = [(1, big), (2, 1_000), (3, 1_000), (4, big)];
        let physical = |second: u64| {
            [
                dense(1, 0, big),
                dense(2, big, second),
                dense(3, big + second, second),
                dense(4, big + 2 * second, big),
            ]
        };
        assert!(
            plan_capped_balanced_merge_runs(&live, &physical(half + 1), u64::MAX).is_empty(),
            "a pair past the posting limit must not fold"
        );
        assert_eq!(
            plan_capped_balanced_merge_runs(&live, &physical(half), u64::MAX),
            vec![vec![2, 3]],
            "the same pair within the limit folds"
        );
    }

    #[test]
    fn merge_output_cap_env_parsing_keeps_the_default_on_junk() {
        assert_eq!(
            lexical_merge_max_output_bytes_from(None),
            CASS_LEXICAL_MERGE_MAX_OUTPUT_BYTES_DEFAULT
        );
        assert_eq!(
            lexical_merge_max_output_bytes_from(Some("0")),
            CASS_LEXICAL_MERGE_MAX_OUTPUT_BYTES_DEFAULT
        );
        assert_eq!(
            lexical_merge_max_output_bytes_from(Some("lots")),
            CASS_LEXICAL_MERGE_MAX_OUTPUT_BYTES_DEFAULT
        );
        assert_eq!(
            lexical_merge_max_output_bytes_from(Some(" 268_435_456 ")),
            268_435_456
        );
    }

    /// A reader that looks between the two renames of a publish, and every run
    /// after a crash there, must find the index that the engine still serves.
    #[test]
    fn a_publish_cut_off_between_its_renames_keeps_its_index() {
        use crate::search::tantivy::{
            searchable_index_exists, searchable_index_fingerprint, searchable_index_modified_time,
            searchable_index_summary,
        };

        let directory = tempfile::tempdir().expect("bridge index directory");
        let path = directory.path();
        let current = path.join(QUILL_INDEX_MARKER);
        let previous = path.join(QUILL_PREVIOUS_MARKER);
        assert_eq!(published_manifest_path(path), None);

        let mut index = QuillCassIndex::open_or_create(path).expect("create");
        for name in ["alpha", "beta"] {
            index
                .add_cass_documents(&[sample(name, 0, "kept across the interrupted publish")])
                .expect("index one document");
            index.commit().expect("commit");
        }
        drop(index);
        assert_eq!(published_manifest_path(path), Some(current.clone()));
        let fingerprint = searchable_index_fingerprint(path).expect("fingerprint");
        assert!(fingerprint.is_some());
        let segments = (live_segment_count(path), segment_file_count(path));

        std::fs::rename(&current, &previous).expect("the first rename of a publish");
        assert_eq!(published_manifest_path(path), Some(previous.clone()));
        assert!(searchable_index_exists(path));
        assert_eq!(
            searchable_index_fingerprint(path).expect("fingerprint"),
            fingerprint,
            "the same generation is served"
        );
        assert!(searchable_index_modified_time(path).is_some());
        let summary = searchable_index_summary(path)
            .expect("summary")
            .expect("an index");
        assert_eq!(summary.docs, 2);
        assert_eq!(
            (live_segment_count(path), segment_file_count(path)),
            segments
        );
        assert!(quill_directory_footprint(path).is_some());

        // The writer continues this index; it does not start an empty one.
        let mut index = QuillCassIndex::open_or_create(path).expect("reopen");
        assert_eq!(index.doc_count().expect("document count"), 2);
        index
            .add_cass_documents(&[sample("gamma", 0, "written after the crash")])
            .expect("index one document");
        index.commit().expect("commit");
        drop(index);
        assert!(
            current.is_file(),
            "the next publish installs MANIFEST again"
        );
        let reader = open_cass_reader(path).expect("reader");
        assert_eq!(reader.doc_count().expect("document count"), 3);

        // An old engine's folder stays one, with its own marker deciding.
        std::fs::rename(&current, path.join("meta.json")).expect("legacy shape");
        assert!(previous.is_file());
        assert_eq!(published_manifest_path(path), None);
        assert!(searchable_index_exists(path));
    }

    /// The test-only merge cap is seen by the thread that set it and by no
    /// other, and its guard restores the effective cap: the forced-resume
    /// tests set a 32 MiB cap through the process environment, which split
    /// the folds of the segment-count tests running beside them.
    #[test]
    fn test_merge_output_cap_stays_on_the_thread_that_set_it() {
        let effective = || {
            lexical_merge_max_output_bytes_from(
                dotenvy::var(CASS_LEXICAL_MERGE_MAX_OUTPUT_BYTES_ENV)
                    .ok()
                    .as_deref(),
            )
        };
        let small = 32 * 1024 * 1024;
        {
            let _cap = lexical_merge_max_output_bytes_for_test(small);
            assert_eq!(lexical_merge_max_output_bytes(), small);
            {
                let _inner = lexical_merge_max_output_bytes_for_test(small / 2);
                assert_eq!(lexical_merge_max_output_bytes(), small / 2);
            }
            assert_eq!(
                lexical_merge_max_output_bytes(),
                small,
                "a nested guard restores the outer cap"
            );
            let elsewhere = std::thread::spawn(lexical_merge_max_output_bytes)
                .join()
                .expect("cap on another thread");
            assert_eq!(elsewhere, effective(), "another thread keeps its own cap");
        }
        assert_eq!(lexical_merge_max_output_bytes(), effective());
    }

    /// GH #456: under a cap that fits only some of the session segments, the
    /// end-of-rebuild fold still folds what fits, keeps every document
    /// searchable, and never assembles more than the cap in one output.
    #[test]
    fn force_merge_under_a_byte_cap_folds_partially_and_keeps_every_document() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let sessions = 6_u64;
        for session in 0..sessions {
            let mut index = QuillCassIndex::open_or_create(directory.path()).expect("open session");
            index
                .add_cass_documents(&[
                    sample(&format!("cap{session}"), 0, "capped fold alpha message"),
                    sample(&format!("cap{session}"), 1, "capped fold beta message"),
                ])
                .expect("index session documents");
            index.commit().expect("commit session");
        }
        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("reopen");
        let before = index
            .published_segment_fold_profile()
            .expect("fold profile");
        assert!(before.len() >= usize::try_from(sessions).expect("small"));
        // Room for exactly the first two session segments (their hull plus
        // bytes), which is less than any three.
        let cap = estimated_fold_output_bytes(&before[..2]);
        assert!(estimated_fold_output_bytes(&before[..3]) > cap);
        let planned = plan_capped_merge_runs(&before, cap);
        assert!(
            !planned.is_empty() && planned.iter().all(|run| run.len() == 2),
            "the cap admits pairs only: {planned:?}"
        );

        index
            .force_merge_with_output_cap(cap)
            .expect("capped force merge");
        let after = index
            .published_segment_fold_profile()
            .expect("fold profile");
        assert_eq!(
            after.len(),
            before.len() - planned.len(),
            "every planned pair folded into one segment: {before:?} -> {after:?}"
        );
        assert!(
            after.len() > 1,
            "the cap must stop the fold short of a single segment: {after:?}"
        );
        // The estimate is an upper bound on what the engine actually wrote,
        // which is what makes the cap a memory bound: every merged output
        // stays under the cap it was planned for.
        let merged_ids: std::collections::BTreeSet<u64> = after
            .iter()
            .map(|segment| segment.segment_id)
            .filter(|id| !before.iter().any(|segment| segment.segment_id == *id))
            .collect();
        assert_eq!(merged_ids.len(), planned.len());
        assert!(
            after
                .iter()
                .filter(|segment| merged_ids.contains(&segment.segment_id))
                .all(|segment| segment.file_len <= cap),
            "a merged output exceeded the cap {cap} it was planned under: {after:?}"
        );
        assert_eq!(index.doc_count().expect("doc count"), sessions * 2);

        index
            .force_merge_with_output_cap(u64::MAX)
            .expect("uncapped force merge");
        assert_eq!(published_segment_count(&index), 1);
        assert_eq!(index.doc_count().expect("doc count"), sessions * 2);
    }

    /// GH #457: the MANIFEST-only live count must track what the engine
    /// serves — every sealed document before any deletion, zero once
    /// `delete_all` publishes the hollow successor — without a reader open.
    #[test]
    fn manifest_live_doc_count_tracks_served_documents_without_a_reader() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        assert_eq!(
            manifest_live_doc_count(directory.path()),
            None,
            "no MANIFEST has been published yet"
        );
        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("open");
        index
            .add_cass_documents(&[
                sample("hollow", 0, "alpha"),
                sample("hollow", 1, "beta"),
                sample("hollow", 2, "gamma"),
            ])
            .expect("index documents");
        index.commit().expect("commit");

        let live = manifest_live_doc_count(directory.path()).expect("published manifest");
        assert_eq!(live.live_docs, 3);
        assert_eq!(live.sealed_docs, 3);
        assert_eq!(live.tombstones, 0);
        assert!(live.segments >= 1, "a commit seals at least one segment");
        assert_eq!(live.source, QuillManifestSource::Current);
        assert_eq!(live.live_docs, index.doc_count().expect("engine count"));

        index.delete_all().expect("publish the hollow successor");
        let hollow = manifest_live_doc_count(directory.path()).expect("hollow manifest");
        assert_eq!(hollow.live_docs, 0);
        assert_eq!(hollow.segments, 0);
        assert!(
            hollow.generation > live.generation,
            "the hollow successor is a later generation"
        );
        assert_eq!(index.doc_count().expect("engine count"), 0);
    }

    /// mknmt: the live count names the slot it was read from. A corrupt
    /// current MANIFEST is read through `MANIFEST.prev`, which lacks the
    /// newest publish, and a writer open only retires the corrupt slot:
    /// without durability sidecars nothing on disk restores that publish.
    #[test]
    fn manifest_source_names_the_slot_a_read_serves() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("open");
        index
            .add_cass_documents(&[sample("slot", 0, "alpha")])
            .expect("first batch");
        index.commit().expect("first publish");
        index
            .add_cass_documents(&[sample("slot", 1, "beta")])
            .expect("second batch");
        index.commit().expect("second publish");
        drop(index);
        let current = manifest_live_doc_count(directory.path()).expect("current slot");
        assert_eq!(current.source, QuillManifestSource::Current);
        assert_eq!(current.live_docs, 2);

        let manifest = directory.path().join(QUILL_INDEX_MARKER);
        let mut bytes = std::fs::read(&manifest).expect("read MANIFEST");
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xff;
        std::fs::write(&manifest, &bytes).expect("corrupt MANIFEST");
        let corrupt = manifest_live_doc_count(directory.path()).expect("previous slot");
        assert_eq!(
            corrupt.source,
            QuillManifestSource::PreviousAfterCorruptCurrent
        );
        assert!(corrupt.generation < current.generation);
        assert_eq!(
            corrupt.live_docs, 1,
            "MANIFEST.prev lacks the newest publish"
        );

        drop(QuillCassIndex::open_or_create(directory.path()).expect("writer open"));
        let retired = manifest_live_doc_count(directory.path()).expect("previous slot");
        assert_eq!(
            retired.source,
            QuillManifestSource::PreviousAfterMissingCurrent,
            "a writer open retires the corrupt slot; it cannot restore the newest publish"
        );
        assert_eq!(retired.live_docs, 1);
    }

    /// The streaming-ingest fold merges one run per call and then honours the
    /// cooldown, so a mid-run call costs at most one extra publish.
    #[test]
    fn fold_largest_small_run_merges_one_run_then_cools_down() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let sessions = 5_u64;
        for session in 0..sessions {
            let mut index = QuillCassIndex::open_or_create(directory.path()).expect("open session");
            index
                .add_cass_documents(&[sample(&format!("s{session}"), 0, "session alpha")])
                .expect("index session documents");
            index.commit().expect("commit session");
        }
        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("reopen");
        let before = published_segment_count(&index);
        assert!(before >= 5, "each session leaves a segment, got {before}");

        assert!(
            index
                .fold_largest_small_run(1_700_000_000_000)
                .expect("fold")
        );
        let after = published_segment_count(&index);
        assert!(after < before, "{after} segments after folding {before}");
        assert_eq!(index.doc_count().expect("doc count"), sessions);

        // Enough later commits to clear the merge threshold, so only the
        // cooldown can hold the next fold back.
        for late in 0..CASS_MERGE_SEGMENT_THRESHOLD {
            index
                .add_cass_documents(&[sample(&format!("late{late}"), 0, "late session alpha")])
                .expect("index late documents");
            index.commit().expect("commit late");
        }
        let grown = published_segment_count(&index);
        assert!(
            grown >= CASS_MERGE_SEGMENT_THRESHOLD,
            "got {grown} segments"
        );
        assert!(
            !index
                .fold_largest_small_run(1_700_000_000_001)
                .expect("fold inside cooldown"),
            "a call inside the cooldown must not merge"
        );
        assert_eq!(published_segment_count(&index), grown);
    }

    /// #441: one writer session per open leases fresh docid blocks, so every
    /// session leaves at least one segment the engine's width-tiered merge
    /// will never fold. The bounded policy must fold them and keep the corpus
    /// searchable.
    #[test]
    fn bounded_merge_folds_session_segments_into_one() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let sessions = 5_u64;
        for session in 0..sessions {
            let mut index = QuillCassIndex::open_or_create(directory.path()).expect("open session");
            index
                .add_cass_documents(&[
                    sample(&format!("s{session}"), 0, "session zero message alpha"),
                    sample(&format!("s{session}"), 1, "session one message beta"),
                ])
                .expect("index session documents");
            index.commit().expect("commit session");
        }
        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("reopen");
        let before = published_segment_count(&index);
        assert!(
            before >= usize::try_from(sessions).expect("small count"),
            "each session must have left at least one segment, got {before}"
        );
        assert_eq!(index.doc_count().expect("doc count"), sessions * 2);

        // Cooldown never elapsed and nothing merged yet -> policy fires.
        let merged = index.optimize_if_idle(1_700_000_000_000).expect("optimize");
        assert!(merged, "five session segments exceed the merge threshold");
        assert_eq!(published_segment_count(&index), 1);
        assert_eq!(index.doc_count().expect("doc count"), sessions * 2);

        // A reader opened on the merged generation still finds every session.
        // The CASS-schema reader is preparsed-only, so go through the CASS
        // parser exactly as the search layer does.
        let reader = index.reader().expect("reader");
        let parser = frankensearch::quill::query::CassQueryParser::new(CASS_SEMANTIC_SCHEMA)
            .expect("CASS query parser");
        let parsed = parser.parse(
            "alpha",
            &frankensearch::quill::query::CassQueryFilters::default(),
        );
        let page = search_paginated(&reader, &parsed.query, 100, 0, false)
            .expect("search merged generation");
        assert_eq!(
            page.hits.len(),
            usize::try_from(sessions).expect("small count")
        );

        // Converged: another pass inside the cooldown is a no-op.
        assert!(!index.optimize_if_idle(1_700_000_000_001).expect("optimize"));

        // A further session appends a segment; force_merge folds it back.
        index
            .add_cass_documents(&[sample("late", 0, "late session alpha")])
            .expect("index late session");
        index.commit().expect("commit late session");
        assert!(published_segment_count(&index) >= 2);
        index.force_merge().expect("force merge");
        assert_eq!(published_segment_count(&index), 1);
        assert_eq!(index.doc_count().expect("doc count"), sessions * 2 + 1);
    }

    /// GH #518 (frankensearch#41): a two-word query's dictionary work grows
    /// with the segment count, not its square. Quill 0.3.4 (cass 0.10.0)
    /// re-charged one dictionary unit per segment for every cached term
    /// statistic, so each segment of each of the query's eight term streams
    /// (two words x title, content and both prefix fields) paid for every
    /// segment: about 8 x 120 x 120 = 115,200 units here, and the whole
    /// 10,000,000 in the report. The budget below sits far under that and far
    /// over a linear charge.
    #[test]
    fn gh518_two_word_query_fuel_is_linear_in_segment_count() {
        const SEGMENTS: usize = 120;
        const BUDGET: u64 = 40_000;
        let directory = tempfile::tempdir().expect("bridge index directory");
        let config = QuillConfig {
            deterministic_ingest: true,
            ..cass_quill_config()
        };
        let mut index =
            QuillCassIndex::open_or_create_with_config(directory.path(), &config).expect("open");
        for session in 0..SEGMENTS {
            index
                .add_cass_documents(&[sample(&format!("gh518-{session}"), 0, "git fixture setup")])
                .expect("index document");
            index.commit().expect("commit");
        }
        assert_eq!(published_segment_count(&index), SEGMENTS);

        let open_with_budget = |query_fuel_budget: u64| {
            let path = directory.path().to_path_buf();
            drive(|cx| async move {
                QuillSearchIndex::open_with_schema(
                    &cx,
                    path,
                    CASS_SEMANTIC_SCHEMA,
                    QuillConfig {
                        query_fuel_budget,
                        ..cass_quill_config()
                    },
                )
                .await
            })
            .expect("initialize reader bridge")
            .expect("open reader")
        };
        let parser = frankensearch::quill::query::CassQueryParser::new(CASS_SEMANTIC_SCHEMA)
            .expect("CASS query parser");
        let query = parser
            .parse(
                "git fixture",
                &frankensearch::quill::query::CassQueryFilters::default(),
            )
            .query;

        let page = search_paginated(&open_with_budget(BUDGET), &query, 4, 0, false)
            .expect("a two-word query over 120 segments fits a linear budget");
        assert_eq!(page.hits.len(), 4);

        // Control: this reader meters the query, so the pass above is the
        // budget holding rather than metering being off.
        let error = search_paginated(&open_with_budget(10), &query, 4, 0, false)
            .expect_err("ten units cannot cover 120 segments");
        assert!(is_query_fuel_exhausted(&error), "{error:#}");
    }

    /// Fuel exhaustion is recognised by the engine's own error text, anywhere
    /// in the cause chain, and only that text (GH #441 degrade path).
    #[test]
    fn query_fuel_exhaustion_is_recognised_through_the_cause_chain() {
        let inner = anyhow!("scalar Quill query fuel exhausted after 10000000/10000000 units");
        let wrapped = inner.context("executing a Quill lexical query");
        assert!(is_query_fuel_exhausted(&wrapped));
        assert!(!is_query_fuel_exhausted(&anyhow!(
            "opening the Quill CASS reader: manifest missing"
        )));
    }

    /// GH #499: the invariant classifier is keyed to the engine's own Display
    /// text, so an upstream rewording fails here instead of quietly turning a
    /// deterministic failure back into a retryable one. Fuel exhaustion,
    /// cancellation, and reader faults must stay outside the class.
    #[test]
    fn cursor_invariant_failure_is_recognised_from_the_engine_display() {
        use frankensearch::quill::QuillIndexError;
        use frankensearch::quill::argus::ArgusError;

        let engine_error = |error: ArgusError| {
            anyhow!(
                "executing a Quill lexical query: {}",
                QuillIndexError::from(error)
            )
        };
        let invariant = engine_error(ArgusError::CursorInvariant(
            "Boolean children belong to different segment domains",
        ));
        assert!(is_engine_invariant_failure(&invariant));
        assert!(!is_query_fuel_exhausted(&invariant));

        let fuel = engine_error(ArgusError::QueryFuelExhausted {
            budget: 10,
            consumed: 10,
            segments_touched: 1,
            dictionary_blocks: 0,
            posting_blocks: 10,
            position_docs: 0,
        });
        assert!(is_query_fuel_exhausted(&fuel));
        assert!(!is_engine_invariant_failure(&fuel));
        assert!(!is_engine_invariant_failure(&engine_error(
            ArgusError::QueryCancelled { phase: "collect" }
        )));
        assert!(!is_engine_invariant_failure(&anyhow!(
            "opening the Quill CASS reader: manifest missing"
        )));
    }

    /// GH #441: an archive only ever appends, so tombstone-driven compaction
    /// never fires and every commit seals a segment the engine's own tier
    /// policy does not fold (measured here: 40 commits → 40 segments with the
    /// production configuration alone). What bounds growth in production is
    /// the post-run maintenance step `cass index` calls after every
    /// incremental run (`optimize_if_idle`) — so that is the invariant this
    /// pins: after forty append-only commits, one maintenance pass folds the
    /// generation well below the merge threshold and keeps every document.
    /// No-claim: this proves consolidation happens, not its cost.
    #[test]
    fn post_run_maintenance_bounds_segment_growth_on_append_only_commits() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("open or create");
        let commits = 40_u64;
        for commit in 0..commits {
            let batch: Vec<QuillCassDocument> = (0..8)
                .map(|slot| {
                    let source = format!("session-{commit}");
                    sample(
                        &source,
                        slot,
                        &format!("commit {commit} message {slot} about borrow checker lifetimes"),
                    )
                })
                .collect();
            index.add_cass_documents(&batch).expect("index batch");
            index.commit().expect("commit batch");
        }
        let before = published_segment_count(&index);
        assert!(
            before >= CASS_MERGE_SEGMENT_THRESHOLD,
            "precondition: append-only commits must leave unfolded segments (got {before})"
        );

        let merged = index.optimize_if_idle(1_700_000_000_000).expect("optimize");
        assert!(
            merged,
            "the post-run maintenance pass must fold {before} segments"
        );
        let after = published_segment_count(&index);
        assert!(
            after < CASS_MERGE_SEGMENT_THRESHOLD,
            "maintenance left {after} segments (threshold {CASS_MERGE_SEGMENT_THRESHOLD})"
        );
        assert_eq!(index.doc_count().expect("doc count"), commits * 8);
    }

    /// WS-B.1a: the metadata-only segment-file count that `status`/`doctor`
    /// report must track the live segment count as an upper bound, without
    /// opening the engine. Positive observable: after a run of append-only
    /// commits the file count is at least the reader's live count and grows
    /// with it; after a merge it is still at least the (now small) live
    /// count. Planted negative: a directory without a MANIFEST is `None`,
    /// never a fake zero. No-claim: this does not pin when the engine removes
    /// folded segment files, only that the bound holds.
    #[test]
    fn segment_file_count_bounds_the_live_segment_count_without_opening_the_engine() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        assert_eq!(
            segment_file_count(directory.path()),
            None,
            "a directory without a MANIFEST is not a Quill index"
        );

        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("open or create");
        for commit in 0..6_u64 {
            index
                .add_cass_documents(&[sample(
                    &format!("session-{commit}"),
                    0,
                    "segment file count fixture",
                )])
                .expect("index batch");
            index.commit().expect("commit batch");
        }
        let live = published_segment_count(&index);
        let files = segment_file_count(directory.path()).expect("published index");
        assert!(
            files >= live && live >= 2,
            "segment files ({files}) must bound the live segment count ({live})"
        );

        index.force_merge().expect("force merge");
        let live_after = published_segment_count(&index);
        let files_after = segment_file_count(directory.path()).expect("published index");
        assert_eq!(live_after, 1);
        assert!(
            files_after >= live_after,
            "segment files ({files_after}) must still bound the live count ({live_after})"
        );
    }

    /// #453: the byte split behind doctor's full-rebuild headroom. After a
    /// merge the folded inputs are still on disk but no longer referenced by
    /// the MANIFEST; they must land in `retired_bytes`, never in
    /// `live_bytes`, and the two must add up to the directory's regular
    /// files.
    #[test]
    fn quill_directory_footprint_splits_manifest_referenced_bytes_from_retired_inputs() {
        let directory = tempfile::tempdir().expect("bridge index directory");
        assert_eq!(
            quill_directory_footprint(directory.path()),
            None,
            "a directory without a MANIFEST is not a Quill index"
        );

        let mut index = QuillCassIndex::open_or_create(directory.path()).expect("open or create");
        for commit in 0..4_u64 {
            index
                .add_cass_documents(&[sample(
                    &format!("session-{commit}"),
                    0,
                    "footprint fixture with a few distinct tokens",
                )])
                .expect("index batch");
            index.commit().expect("commit batch");
        }
        let before = quill_directory_footprint(directory.path()).expect("published index");
        assert_eq!(before.retired_bytes, 0, "nothing is folded yet: {before:?}");
        assert_eq!(before.retired_segment_files, 0);
        assert!(before.live_bytes > 0);

        index.force_merge().expect("force merge");
        assert_eq!(published_segment_count(&index), 1);
        let after = quill_directory_footprint(directory.path()).expect("published index");
        let files_after = segment_file_count(directory.path()).expect("published index");
        assert_eq!(
            after.retired_segment_files,
            files_after - 1,
            "every segment file but the merge output is retired: {after:?}"
        );
        assert!(after.retired_bytes > 0, "{after:?}");

        // The split is exhaustive over the directory's regular files.
        let regular_bytes: u64 = std::fs::read_dir(directory.path())
            .expect("read index directory")
            .filter_map(Result::ok)
            .filter_map(|entry| entry.metadata().ok())
            .filter(|metadata| metadata.is_file())
            .map(|metadata| metadata.len())
            .sum();
        assert_eq!(after.live_bytes + after.retired_bytes, regular_bytes);

        // The live figure is exactly what the MANIFEST references plus the
        // non-segment bookkeeping files.
        let manifest = frankensearch::quill::load_manifest_pair(directory.path())
            .expect("load manifest")
            .manifest;
        let referenced: u64 = manifest
            .segments
            .iter()
            .map(|segment| segment.file_len)
            .sum();
        let bookkeeping: u64 = std::fs::read_dir(directory.path())
            .expect("read index directory")
            .filter_map(Result::ok)
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                !(name.starts_with(QUILL_SEGMENT_FILE_PREFIX)
                    && (name.ends_with(QUILL_SEGMENT_FILE_SUFFIX)
                        || name.ends_with(QUILL_RETIREMENT_RECEIPT_SUFFIX)))
            })
            .filter_map(|entry| entry.metadata().ok())
            .filter(|metadata| metadata.is_file())
            .map(|metadata| metadata.len())
            .sum();
        assert_eq!(after.live_bytes, referenced + bookkeeping);
    }

    /// Words of the fold A/B corpus: rank `r` of a 60,000-word vocabulary
    /// drawn with weight about `1 / (r + 8)`, so common words have long
    /// posting lists and most words are rare, as in agent transcripts.
    struct FoldAbVocabulary {
        cumulative: Vec<f64>,
    }

    impl FoldAbVocabulary {
        fn new() -> Self {
            let mut total = 0.0;
            let cumulative = (0..60_000_u32)
                .map(|rank| {
                    total += 1.0 / (f64::from(rank) + 8.0);
                    total
                })
                .collect();
            Self { cumulative }
        }

        /// Append `bytes` (about) of text for message `seed` to `out`.
        fn text(&self, seed: u64, bytes: usize, out: &mut String) {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let total = *self.cumulative.last().expect("vocabulary");
            while out.len() < bytes {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let draw = (state >> 11) as f64 / (1_u64 << 53) as f64 * total;
                let rank = self.cumulative.partition_point(|&edge| edge < draw);
                out.push_str(&format!("w{rank:x} "));
            }
        }
    }

    /// Message length of document `doc`: an uneven mix around `mean` bytes
    /// with an occasional long tool-output-like body.
    fn fold_ab_message_bytes(doc: u64, mean: usize) -> usize {
        const MIX: [usize; 8] = [1, 2, 4, 8, 8, 12, 14, 15];
        if doc.is_multiple_of(97) {
            return mean * 8;
        }
        (mean * MIX[usize::try_from(doc % 8).expect("small")] / 8).max(16)
    }

    fn fold_ab_status_mib(field: &str) -> f64 {
        std::fs::read_to_string("/proc/self/status")
            .unwrap_or_default()
            .lines()
            .find_map(|line| {
                line.strip_prefix(field)?
                    .trim()
                    .trim_end_matches("kB")
                    .trim()
                    .parse::<f64>()
                    .ok()
            })
            .map_or(f64::NAN, |kib| kib / 1024.0)
    }

    const FOLD_AB_QUERIES: [&str; 6] = ["w3", "w1f", "w2a7", "w5 w9", "\"w0 w1\"", "w1a*"];

    /// Child half of `fold_concurrency_benchmark_arms`: fold a fresh copy of
    /// the parent's generation with the production `force_merge` (its fold
    /// concurrency from the environment the parent set), sampling RSS every
    /// 50 ms. Prints one `FOLD_AB_RUN` line.
    fn fold_ab_child(arm: &str) {
        let var = |key: &str| dotenvy::var(key).expect(key);
        let base = PathBuf::from(var("CASS_FOLD_AB_BASE"));
        let round: usize = var("CASS_FOLD_AB_ROUND").parse().expect("round");
        let scratch =
            tempfile::TempDir::new_in(var("CASS_FOLD_AB_DIR")).expect("child scratch directory");
        let copy_started = std::time::Instant::now();
        copy_index_tree(&base, scratch.path());
        let copy_ms = copy_started.elapsed().as_secs_f64() * 1000.0;
        let mut index = QuillCassIndex::open_or_create(scratch.path()).expect("open the copy");
        let profile = index
            .published_segment_fold_profile()
            .expect("fold profile");
        let runs = plan_capped_merge_runs(&profile, lexical_merge_max_output_bytes());
        let largest_run_bytes = largest_planned_fold_output_bytes(&profile, &runs);
        let concurrency = lexical_fold_concurrency(
            runs.len(),
            largest_run_bytes,
            lexical_fold_concurrency_override(),
            crate::indexer::responsiveness::available_memory_bytes(),
        );
        let rss_before = fold_ab_status_mib("VmRSS:");
        let anon_before = fold_ab_status_mib("RssAnon:");
        let stop = Arc::new(AtomicBool::new(false));
        let sampler = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let (mut rss_max, mut anon_max) = (0.0_f64, 0.0_f64);
                while !stop.load(Ordering::Relaxed) {
                    rss_max = rss_max.max(fold_ab_status_mib("VmRSS:"));
                    anon_max = anon_max.max(fold_ab_status_mib("RssAnon:"));
                    std::thread::sleep(Duration::from_millis(50));
                }
                (rss_max, anon_max)
            })
        };
        let started = std::time::Instant::now();
        index.force_merge().expect("fold the copy");
        let fold_ms = started.elapsed().as_secs_f64() * 1000.0;
        stop.store(true, Ordering::Relaxed);
        let (fold_rss_max, fold_anon_max) = sampler.join().expect("sampler");
        let witness = generation_witness(&index, &FOLD_AB_QUERIES);
        let mut hasher = blake3::Hasher::new();
        for line in &witness {
            hasher.update(line.as_bytes());
            hasher.update(b"\n");
        }
        let run = serde_json::json!({
            "arm": arm,
            "round": round,
            "fold_ms": fold_ms,
            "copy_ms": copy_ms,
            "segments_before": profile.len(),
            "segments_after": index.segment_count().expect("segment count"),
            "docs": index.doc_count().expect("doc count"),
            "runs": runs.len(),
            "largest_run_bytes": largest_run_bytes,
            "concurrency": concurrency.get(),
            "rss_before_mib": rss_before,
            "anon_before_mib": anon_before,
            "fold_rss_max_mib": fold_rss_max,
            "fold_anon_max_mib": fold_anon_max,
            "hwm_mib": fold_ab_status_mib("VmHWM:"),
            "witness": hasher.finalize().to_hex().to_string(),
            "witness_lines": witness.len(),
        });
        eprintln!("FOLD_AB_RUN {run}");
    }

    /// Same-binary A/B of the end-of-rebuild fold: the parent ingests one
    /// production-config generation (`CASS_FOLD_AB_DOCS` CASS documents of
    /// `CASS_FOLD_AB_MESSAGE_BYTES` mean bytes in batches of 6,400, committed
    /// every `CASS_FOLD_AB_COMMIT_EVERY` documents), then re-runs this test
    /// binary once per arm and round (alternating order, one unrecorded
    /// warm-up round). Each child folds its own copy with `force_merge`. The
    /// incumbent and null arms fold one run at a time
    /// (`CASS_LEXICAL_FOLD_CONCURRENCY=1`); the candidate uses the production
    /// default, or `CASS_FOLD_AB_CANDIDATE_CONCURRENCY`. Every child must
    /// publish the same layout and the same ranked answers (score bits).
    #[test]
    #[ignore = "fold concurrency A/B; run explicitly with --ignored --nocapture"]
    fn fold_concurrency_benchmark_arms() {
        if let Ok(arm) = dotenvy::var("CASS_FOLD_AB_CHILD_ARM") {
            fold_ab_child(&arm);
            return;
        }
        let size = |key: &str, default: u64| {
            dotenvy::var(key)
                .ok()
                .and_then(|value| value.replace('_', "").parse::<u64>().ok())
                .filter(|value| *value > 0)
                .unwrap_or(default)
        };
        let docs = size("CASS_FOLD_AB_DOCS", 1 << 21);
        let mean_bytes = usize::try_from(size("CASS_FOLD_AB_MESSAGE_BYTES", 1024)).expect("bytes");
        let commit_every = size("CASS_FOLD_AB_COMMIT_EVERY", 1 << 19);
        let rounds = size("CASS_FOLD_AB_ROUNDS", 3);
        let root = dotenvy::var("CASS_FOLD_AB_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        let base = tempfile::TempDir::new_in(&root).expect("base generation directory");

        let build_started = std::time::Instant::now();
        {
            let vocabulary = FoldAbVocabulary::new();
            let mut index = QuillCassIndex::open_or_create(base.path()).expect("open base");
            let mut doc = 0_u64;
            let mut since_commit = 0_u64;
            while doc < docs {
                let end = (doc + 6_400).min(docs);
                let batch: Vec<QuillCassDocument> = (doc..end)
                    .into_par_iter()
                    .map(|doc| {
                        let conversation = doc / 256;
                        let mut content = String::new();
                        vocabulary.text(doc, fold_ab_message_bytes(doc, mean_bytes), &mut content);
                        QuillCassDocument {
                            agent: ["codex", "claude", "gemini"]
                                [usize::try_from(conversation % 3).expect("small")]
                            .to_owned(),
                            workspace: Some(format!("/work/ws{}", conversation % 16)),
                            workspace_original: None,
                            source_path: format!("/sessions/fold-ab-{conversation:06}.jsonl"),
                            msg_idx: doc % 256,
                            created_at: Some(1_700_000_000 + i64::try_from(doc).expect("small")),
                            title: Some(format!("fold ab session {conversation}")),
                            content,
                            source_id: "local".to_owned(),
                            origin_kind: "local".to_owned(),
                            origin_host: None,
                            conversation_id: Some(i64::try_from(conversation).expect("small")),
                        }
                    })
                    .collect();
                index.add_cass_documents(&batch).expect("index base batch");
                since_commit += end - doc;
                doc = end;
                if since_commit >= commit_every || doc == docs {
                    index.commit().expect("commit base");
                    since_commit = 0;
                }
            }
        }
        let index = QuillCassIndex::open_or_create(base.path()).expect("reopen base");
        let profile = index.published_segment_fold_profile().expect("profile");
        let runs = plan_capped_merge_runs(&profile, lexical_merge_max_output_bytes());
        eprintln!(
            "FOLD_AB_SHAPE {}",
            serde_json::json!({
                "docs": docs,
                "mean_message_bytes": mean_bytes,
                "commit_every": commit_every,
                "segments": profile.len(),
                "generation_bytes": profile.iter().map(|segment| segment.file_len).sum::<u64>(),
                "runs": runs.len(),
                "run_sources": runs.iter().map(Vec::len).collect::<Vec<_>>(),
                "largest_run_bytes": largest_planned_fold_output_bytes(&profile, &runs),
                "build_ms": build_started.elapsed().as_millis() as u64,
                "rounds": rounds,
                "available_parallelism":
                    std::thread::available_parallelism().map_or(1, usize::from),
                "available_memory_bytes": crate::indexer::responsiveness::available_memory_bytes(),
            })
        );
        drop(index);

        let arms = ["incumbent", "candidate", "null"];
        let exe = std::env::current_exe().expect("test binary");
        let mut runs_seen: Vec<serde_json::Value> = Vec::new();
        for round in 0..=rounds {
            let order: Vec<&str> = if round % 2 == 0 {
                arms.to_vec()
            } else {
                arms.iter().rev().copied().collect()
            };
            for arm in order {
                let mut command = std::process::Command::new(&exe);
                command
                    .args([
                        "search::quill_bridge::tests::fold_concurrency_benchmark_arms",
                        "--exact",
                        "--ignored",
                        "--nocapture",
                        "--test-threads=1",
                    ])
                    .env("CASS_FOLD_AB_CHILD_ARM", arm)
                    .env("CASS_FOLD_AB_BASE", base.path())
                    .env("CASS_FOLD_AB_DIR", &root)
                    .env("CASS_FOLD_AB_ROUND", round.to_string());
                match (arm, dotenvy::var("CASS_FOLD_AB_CANDIDATE_CONCURRENCY")) {
                    ("candidate", Ok(requested)) => {
                        command.env(CASS_LEXICAL_FOLD_CONCURRENCY_ENV, requested);
                    }
                    ("candidate", Err(_)) => {
                        command.env_remove(CASS_LEXICAL_FOLD_CONCURRENCY_ENV);
                    }
                    _ => {
                        command.env(CASS_LEXICAL_FOLD_CONCURRENCY_ENV, "1");
                    }
                }
                let output = command.output().expect("run fold A/B child");
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    output.status.success(),
                    "fold A/B child {arm} round {round} failed: {}",
                    stderr.lines().rev().take(40).collect::<Vec<_>>().join("\n")
                );
                for line in stderr.lines() {
                    if let Some(json) = line.strip_prefix("FOLD_AB_RUN ") {
                        eprintln!("{line}");
                        runs_seen.push(serde_json::from_str(json).expect("run json"));
                    }
                }
            }
        }

        let percentile = |mut samples: Vec<f64>, q: f64| {
            samples.sort_by(f64::total_cmp);
            samples
                .get(((samples.len().max(1) - 1) as f64 * q).round() as usize)
                .copied()
                .unwrap_or(f64::NAN)
        };
        let recorded: Vec<&serde_json::Value> = runs_seen
            .iter()
            .filter(|run| run["round"].as_u64() != Some(0))
            .collect();
        for arm in arms {
            let mut summary = serde_json::Map::new();
            summary.insert("arm".into(), serde_json::json!(arm));
            for metric in [
                "fold_ms",
                "hwm_mib",
                "fold_rss_max_mib",
                "fold_anon_max_mib",
            ] {
                let mine: Vec<&&serde_json::Value> =
                    recorded.iter().filter(|run| run["arm"] == arm).collect();
                let values: Vec<f64> = mine.iter().filter_map(|run| run[metric].as_f64()).collect();
                let ratios: Vec<f64> = mine
                    .iter()
                    .filter_map(|run| {
                        let incumbent = recorded.iter().find(|other| {
                            other["arm"] == "incumbent" && other["round"] == run["round"]
                        })?;
                        Some(run[metric].as_f64()? / incumbent[metric].as_f64()?)
                    })
                    .collect();
                summary.insert(
                    metric.into(),
                    serde_json::json!({
                        "p50": percentile(values.clone(), 0.5),
                        "min": percentile(values.clone(), 0.0),
                        "max": percentile(values, 1.0),
                        "ratio_p50": percentile(ratios.clone(), 0.5),
                        "ratio_min": percentile(ratios.clone(), 0.0),
                        "ratio_max": percentile(ratios, 1.0),
                    }),
                );
            }
            eprintln!("FOLD_AB_SUMMARY {}", serde_json::Value::Object(summary));
        }
        let distinct: std::collections::BTreeSet<String> = runs_seen
            .iter()
            .map(|run| {
                format!(
                    "{} {} {} {}",
                    run["witness"], run["witness_lines"], run["docs"], run["segments_after"]
                )
            })
            .collect();
        assert_eq!(
            distinct.len(),
            1,
            "arms folded different generations: {distinct:#?}"
        );
        assert_eq!(
            runs_seen.len(),
            usize::try_from(rounds + 1).expect("small") * arms.len()
        );
    }
}

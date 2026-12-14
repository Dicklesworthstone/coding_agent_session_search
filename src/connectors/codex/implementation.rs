mod exclusions;
#[path = "implementation/message_order.rs"]
mod message_order;
mod source_budget;

pub(crate) use message_order::physical_line_ends_in_user_event;

#[cfg(test)]
pub(crate) use source_budget::over_budget_scan_error;
pub(crate) use source_budget::{
    SourceAdmissionFailures, SourceFailureReason, can_attempt_active_jsonl_source,
    for_each_source_failure, guarded_active_jsonl_source, over_budget_sources, source_read_budget,
};

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};

use anyhow::{Context, Result};
use franken_agent_detection::connectors::codex as codex_rollouts;
use franken_agent_detection::connectors::jsonl::recover_jsonl_suffix;
use serde_json::Value;
use tracing::warn;

use super::{
    Connector, DetectionResult, DiscoveredSourceFile, NormalizedConversation, NormalizedMessage,
    ScanContext, parse_timestamp, reindex_messages,
};

const MAX_INDEXED_TOOL_OUTPUT_CHARS: usize = 128 * 1024;

pub struct CodexConnector {
    inner: franken_agent_detection::CodexConnector,
}

impl Default for CodexConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexConnector {
    #[must_use]
    pub fn new() -> Self {
        Self {
            // Both parsers must agree: FAD reads the rollout before CASS can
            // enrich it, so recovering only in the second pass still withholds
            // every complete message behind an abandoned final record.
            inner: franken_agent_detection::CodexConnector::new()
                .with_incomplete_tail_recovery(crate::indexer::source_can_recover_incomplete_tail),
        }
    }
}

impl Connector for CodexConnector {
    fn supports_source_boundaries(&self) -> bool {
        self.inner.supports_source_boundaries()
    }

    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut franken_agent_detection::connectors::SourceScanHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        source_budget::scan(&self.inner, ctx, hooks, on_conversation, |conversation| {
            augment_modern_codex_messages(conversation, ctx.progress_tick.as_deref())
        })
    }

    fn detect(&self) -> DetectionResult {
        self.inner.detect()
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        self.scan_with_callback(ctx, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })?;
        // This legacy all-or-error API must not label a partial vector complete.
        // Streaming/batch collectors retain delivered conversations separately.
        Ok(conversations)
    }

    fn supports_streaming_scan(&self) -> bool {
        self.inner.supports_streaming_scan()
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        super::archives::discover(ctx)
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        self.scan_with_source_boundaries(
            ctx,
            &mut franken_agent_detection::connectors::SourceScanHooks::default(),
            on_conversation,
        )
    }
}

/// gh373/oeu5a: heartbeat stride for the rollout line loop below. One
/// owning [`ScanContext`] progress tick per this many lines keeps the stall
/// watchdog fed while this second pass re-parses a giant rollout (~40k lines,
/// minutes).
const AUGMENT_HEARTBEAT_LINE_STRIDE: usize = 1024;

/// Bound the enrichment pass independently of the upstream scan. In particular,
/// a growing source must not turn the second pass into an unbounded stream.
const MAX_AUGMENT_ROLLOUT_BYTES: u64 = 100 * 1024 * 1024;

// TODO(gh373/oeu5a follow-up): this function is a full second parse of every
// rollout — `franken_agent_detection`'s scan already read and parsed the same
// file to produce `conversation`. Merging this enrichment into FAD's primary
// parse (single-pass) would roughly halve producer CPU/IO on the codex
// corpus, but the parse lives in the pinned external FAD crate
// (Cargo.toml rev pin), so the merge must land there first with cass-side
// plumbing behind a feature/rev bump. Deferred deliberately; do not attempt
// by duplicating FAD parse internals here.
fn augment_modern_codex_messages(
    conversation: &mut NormalizedConversation,
    progress_tick: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<()> {
    let compressed = codex_rollouts::is_compressed_rollout(&conversation.source_path);
    if !compressed
        && conversation
            .source_path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("jsonl"))
    {
        return Ok(());
    }

    // The spanning snapshot check cannot protect this later pathname open.
    // Reuse its nonblocking descriptor check so a FIFO substituted between
    // parsing and enrichment cannot wait indefinitely for a writer.
    let (file, before) = source_budget::open_regular_source(&conversation.source_path)
        .with_context(|| {
            format!(
                "open Codex enrichment source {}",
                conversation.source_path.display()
            )
        })?;
    if compressed {
        // GH #513: FAD decoded this text under its rollout budget, which the
        // source policy sets, so the same budget holds here. The decoder ends
        // cleanly only after the whole opened prefix; a cut-short read fails.
        let mut reader = codex_rollouts::decompressed_rollout(
            (&file).take(before.len()),
            codex_rollouts::codex_rollout_byte_budget(),
        )
        .context("decode compressed Codex enrichment source")?;
        augment_modern_codex_reader(conversation, progress_tick, &mut reader)?;
    } else {
        if before.len() > MAX_AUGMENT_ROLLOUT_BYTES {
            return Err(source_budget::EnrichmentBudgetExceeded {
                observed_bytes: before.len(),
            }
            .into());
        }

        // The first pass belongs to FAD; this pass owns only the opened prefix.
        // Never follow appends indefinitely. Consumers receive the conversation
        // only after enrichment and these observable-snapshot checks succeed.
        let mut reader = BufReader::new((&file).take(before.len()));
        let bytes_read = augment_modern_codex_reader(conversation, progress_tick, &mut reader)?;
        if bytes_read != before.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Codex enrichment source was truncated while reading; retry this source",
            )
            .into());
        }
    }
    let after = file
        .metadata()
        .context("recheck opened Codex enrichment source")?;
    let named = std::fs::metadata(&conversation.source_path)
        .context("recheck Codex enrichment source path")?;
    if !same_rollout_snapshot(&before, &after)? || !same_rollout_snapshot(&before, &named)? {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Codex enrichment source changed while reading; retry this source",
        )
        .into());
    }
    #[cfg(unix)]
    if compressed && conversation.source_path.to_str().is_some() {
        let entry = std::fs::symlink_metadata(&conversation.source_path)?;
        // Explicit symlinks retain the strict parser, but cannot authorize
        // migration of a previously prefix-admitted plain source.
        if entry.is_file() {
            anyhow::ensure!(
                same_rollout_snapshot(&before, &entry)?,
                "compressed Codex rollout changed before delivery"
            );
            let proof = CompressedRollout::new(
                &conversation.source_path,
                &before,
                conversation.messages.len(),
            );
            let metadata = &mut conversation.metadata;
            if metadata.is_null() {
                *metadata = serde_json::json!({});
            }
            let cass = metadata
                .as_object_mut()
                .context("invalid compressed Codex metadata")?
                .entry("cass")
                .or_insert_with(|| serde_json::json!({}));
            cass.as_object_mut()
                .context("invalid compressed Codex CASS metadata")?
                .insert(
                    "codex_compressed_rollout".into(),
                    serde_json::to_value(proof)?,
                );
        }
    }
    Ok(())
}

/// GH #602: evidence of a complete strict parse, distinct from a plain
/// prefix receipt. The count spans every slice of the delivered projection.
#[cfg(unix)]
#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct CompressedRollout {
    schema_version: u32,
    source_path: std::path::PathBuf,
    device: u64,
    inode: u64,
    bytes: u64,
    mtime: i64,
    mtime_nsec: i64,
    message_count: usize,
}

#[cfg(unix)]
impl CompressedRollout {
    fn new(path: &std::path::Path, file: &std::fs::Metadata, message_count: usize) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            schema_version: 1,
            source_path: path.to_owned(),
            device: file.dev(),
            inode: file.ino(),
            bytes: file.len(),
            mtime: file.mtime(),
            mtime_nsec: file.mtime_nsec(),
            message_count,
        }
    }
}

/// Recheck the actual named object after queuing and before relying on the
/// complete projection boundary. This grants no active-source exemption.
pub(crate) fn compressed_rollout_message_count(
    metadata: &Value,
    path: &std::path::Path,
) -> Result<Option<usize>> {
    let Some(value) = metadata.pointer("/cass/codex_compressed_rollout") else {
        return Ok(None);
    };
    #[cfg(unix)]
    {
        anyhow::ensure!(
            value.is_object(),
            "invalid compressed Codex rollout evidence"
        );
        let proof: CompressedRollout = serde_json::from_value(value.clone())
            .context("invalid compressed Codex rollout evidence")?;
        anyhow::ensure!(
            codex_rollouts::is_compressed_rollout(path)
                && proof.source_path == path
                && proof.bytes > 0
                && proof.message_count > 0
                && i64::try_from(proof.message_count).is_ok(),
            "invalid compressed Codex rollout path or projection"
        );
        let entry = std::fs::symlink_metadata(path).context("recheck compressed Codex rollout")?;
        anyhow::ensure!(
            entry.is_file() && proof == CompressedRollout::new(path, &entry, proof.message_count),
            "compressed Codex rollout changed after parsing"
        );
        Ok(Some(proof.message_count))
    }
    #[cfg(not(unix))]
    {
        let _ = (value, path);
        anyhow::bail!("compressed Codex rollout identity unavailable on this platform")
    }
}

/// Detect observable rewrites/replacements, not malicious timestamp-preserving
/// edits. On Unix, inode/device checks also catch same-size path replacement.
fn same_rollout_snapshot(
    before: &std::fs::Metadata,
    after: &std::fs::Metadata,
) -> io::Result<bool> {
    let same =
        after.is_file() && before.len() == after.len() && before.modified()? == after.modified()?;
    #[cfg(unix)]
    let same = {
        use std::os::unix::fs::MetadataExt;
        same && before.dev() == after.dev() && before.ino() == after.ino()
    };
    Ok(same)
}

/// An error may leave this private in-memory conversation partially enriched.
/// Each public scan route propagates the error before publishing it; do not
/// clone whole rollouts just to implement an in-memory rollback.
fn augment_modern_codex_reader(
    conversation: &mut NormalizedConversation,
    progress_tick: Option<&(dyn Fn() + Send + Sync)>,
    reader: &mut impl BufRead,
) -> Result<u64> {
    // The primary parser keeps exact output text but compacts raw extras on
    // large rollouts. Match source occurrences against this initial inventory;
    // newly enriched rows must never replenish it.
    // Codex can compress the very same rollout after a prefix scan. Keep
    // event-only rows in physical order even when timestamps go backwards.
    let mut source_order = if super::stable_prefix::guarded_parser_view(&conversation.source_path)
        || codex_rollouts::is_compressed_rollout(&conversation.source_path)
    {
        Some(message_order::SourceOrder::new(&conversation.messages)?)
    } else {
        None
    };
    let mut record_ordinal = 0_usize;
    let mut signature_writer = BufWriter::new(blake3::Hasher::new());
    let mut message_indices_by_signature = HashMap::new();
    let mut message_indices_by_call_id = HashMap::new();
    let mut message_indices_by_raw_entry = HashMap::new();
    let mut remaining_idless_web_searches = HashMap::new();
    let mut remaining_tool_outputs_by_raw_entry: HashMap<[u8; 32], usize> = HashMap::new();
    let mut remaining_compacted_tool_outputs: HashMap<ModernCodexMessageSignature, usize> =
        HashMap::new();
    for (index, message) in conversation.messages.iter().enumerate() {
        let signature = modern_codex_message_signature(message);
        let raw_signature = modern_codex_raw_signature(&mut signature_writer, &message.extra)?;
        if native_web_search(message)
            && message
                .invocations
                .first()
                .is_some_and(|call| call.call_id.is_none())
        {
            *remaining_idless_web_searches
                .entry(raw_signature)
                .or_default() += 1;
        }
        if message.role == "tool" && message.author.is_none() && message.invocations.is_empty() {
            if primary_codex_tool_output(&message.extra).is_some() {
                *remaining_tool_outputs_by_raw_entry
                    .entry(raw_signature)
                    .or_default() += 1;
            } else if is_compacted_codex_message_extra(&message.extra) {
                *remaining_compacted_tool_outputs
                    .entry(signature.clone())
                    .or_default() += 1;
            }
        }
        message_indices_by_signature.insert(signature, index);
        message_indices_by_call_id
            .extend(modern_codex_message_call_ids(message).map(|call_id| (call_id, index)));
        message_indices_by_raw_entry.insert(raw_signature, index);
    }
    let mut added = false;
    let mut line = String::new();
    let mut bytes_read = 0_u64;
    let mut line_no = 0_usize;
    loop {
        tick_augment_progress(progress_tick, line_no);
        line.clear();
        // Do not turn I/O errors or invalid UTF-8 into successful EOF.
        let count = reader
            .read_line(&mut line)
            .with_context(|| format!("read Codex enrichment line {}", line_no + 1))?;
        if count == 0 {
            break;
        }
        bytes_read += count as u64;
        line_no += 1;
        let terminated = line.ends_with('\n');
        let text = if line_no == 1 || source_order.is_some() {
            line.trim_start_matches('\u{feff}').trim()
        } else {
            line.trim()
        };
        if text.is_empty() {
            continue;
        }
        let (parsed, recovered) = match serde_json::from_str::<Value>(text) {
            Ok(value) => (Some(value), Vec::new()),
            Err(parse_err) => {
                // GH #553: FAD recovers complete suffix records before its
                // unfinished-tail policy. Enrichment must use that same
                // bounded parser or event-only text and custom-tool input
                // disappear after a torn prefix. Preserve physical whitespace
                // and BOM bytes in its limits; strip only the line terminator.
                let physical_line = line.strip_suffix('\n').map_or(line.as_str(), |line| {
                    line.strip_suffix('\r').unwrap_or(line)
                });
                let recovery = recover_jsonl_suffix(physical_line);
                if !recovery.records.is_empty() {
                    warn!(
                        source_path = %conversation.source_path.display(),
                        line_no,
                        recovered_records = recovery.records.len(),
                        discarded_bytes = recovery.discarded_bytes,
                        "codex enrichment recovered complete records after a malformed prefix",
                    );
                    (None, recovery.records)
                } else {
                    if !terminated && parse_err.is_eof() {
                        // GH #560: a dead writer can leave a cut final record forever.
                        // Recover its complete history only after the same activity
                        // checks used by indexing. Actual reader errors, truncation,
                        // and observable rewrites still fail the enclosing snapshot.
                        if crate::indexer::source_can_recover_incomplete_tail(
                            &conversation.source_path,
                        ) {
                            warn!(
                                source_path = %conversation.source_path.display(),
                                line_no,
                                reason = "inactive_incomplete_tail",
                                "codex rollout has an inactive incomplete final record; skipping that record",
                            );
                            continue;
                        }
                        // A recent, held-open, or locked source remains retryable.
                        // Compressed frame/reader failures are never recovered here.
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!(
                                "incomplete Codex enrichment record at line {line_no}; retry this source"
                            ),
                        )
                        .into());
                    }
                    // Per gauntlet finding CONF-cass-003: surface malformed JSONL lines
                    // to tracing so operators can correlate `cass diag` reports against
                    // unreadable Codex rollout entries. The line is still dropped to
                    // preserve resilience; the warning is purely diagnostic.
                    warn!(
                        source_path = %conversation.source_path.display(),
                        line_no = line_no,
                        error = %parse_err,
                        recovery_limited = recovery.limited,
                        "codex rollout JSONL line failed to parse; skipping",
                    );
                    continue;
                }
            }
        };
        for raw in parsed.into_iter().chain(recovered) {
            let ordinal = record_ordinal;
            record_ordinal += 1;
            let observation = if let Some(order) = source_order.as_mut() {
                order.observe(&raw, ordinal, line_no)?
            } else {
                message_order::Observation::default()
            };
            let output = primary_codex_tool_output(&raw);
            let primary_signature = if output.is_some() {
                Some(modern_codex_raw_signature(&mut signature_writer, &raw)?)
            } else {
                None
            };
            let unmatched_primary_output = if let Some((output, raw_signature)) =
                output.zip(primary_signature)
            {
                // Each initial row covers only one source occurrence, even
                // when several results have identical text, time, or raw JSON.
                if consume_initial_occurrence(
                    remaining_tool_outputs_by_raw_entry.get_mut(&raw_signature),
                ) {
                    continue;
                }
                let signature = ModernCodexMessageSignature {
                    role: "tool".to_string(),
                    author: None,
                    created_at: raw.get("timestamp").and_then(parse_timestamp),
                    content_hash: *blake3::hash(output.as_bytes()).as_bytes(),
                };
                if consume_initial_occurrence(remaining_compacted_tool_outputs.get_mut(&signature))
                {
                    continue;
                }
                true
            } else {
                false
            };
            let Some(message) = modern_codex_message(&raw) else {
                continue;
            };
            // Ignored entries need no digest. Web activity retains only its
            // projected action; opaque results and encrypted fields never need
            // to be serialized into a signature buffer.
            let raw_signature = match primary_signature {
                Some(signature) => signature,
                None => modern_codex_raw_signature(&mut signature_writer, &message.extra)?,
            };
            let web = native_web_search(&message);
            let idless_web = web
                && message
                    .invocations
                    .first()
                    .is_some_and(|call| call.call_id.is_none());
            if idless_web
                && consume_initial_occurrence(remaining_idless_web_searches.get_mut(&raw_signature))
            {
                continue;
            }
            let message_signature = modern_codex_message_signature(&message);
            let existing_index = if unmatched_primary_output || idless_web {
                // Exhausting the initial inventory means this is another
                // occurrence. Learned raw/text aliases must not swallow it.
                None
            } else if web {
                // Similar query text cannot establish that two actions were
                // the same request, even at the same timestamp.
                modern_codex_message_call_ids(&message)
                    .find_map(|id| message_indices_by_call_id.get(&id).copied())
                    .filter(|index| native_web_search(&conversation.messages[*index]))
            } else if let Some(index) = observation.index {
                Some(index)
            } else if observation.primary {
                // A discarded or unmatched native occurrence must not borrow
                // a learned raw, call-ID, or text alias from a different row.
                None
            } else if source_order.is_some() && message_order::is_enrichment_event(&raw) {
                source_order
                    .as_mut()
                    .and_then(|order| order.match_event(&message))
            } else {
                message_indices_by_raw_entry
                    .get(&raw_signature)
                    .copied()
                    .or_else(|| {
                        modern_codex_message_call_ids(&message)
                            .find_map(|call_id| message_indices_by_call_id.get(&call_id).copied())
                    })
                    .or_else(|| {
                        message_indices_by_signature
                            .get(&message_signature)
                            .copied()
                            .filter(|index| {
                                compatible_tool_call_identity(
                                    &conversation.messages[*index],
                                    &message,
                                )
                            })
                    })
            };

            if let Some(existing_index) = existing_index {
                if let Some(order) = source_order.as_mut() {
                    order.note(existing_index, ordinal);
                }
                let existing = &mut conversation.messages[existing_index];
                if merge_modern_codex_tool_call(existing, &message) {
                    message_indices_by_signature
                        .insert(modern_codex_message_signature(existing), existing_index);
                    message_indices_by_call_id.extend(
                        modern_codex_message_call_ids(existing)
                            .map(|call_id| (call_id, existing_index)),
                    );
                }
                message_indices_by_raw_entry.insert(raw_signature, existing_index);
                continue;
            }

            let message_index = conversation.messages.len();
            if let Some(order) = source_order.as_mut() {
                order.push(ordinal);
            }
            conversation.messages.push(message);
            let stored = &conversation.messages[message_index];
            message_indices_by_signature.insert(message_signature, message_index);
            message_indices_by_call_id.extend(
                modern_codex_message_call_ids(stored).map(|call_id| (call_id, message_index)),
            );
            message_indices_by_raw_entry.insert(raw_signature, message_index);
            added = true;
        }
    }

    if let Some(order) = source_order {
        order.finish(&mut conversation.messages)?;
        // Physical order is append-stable even when timestamps are equal or
        // backdated. Retain chronological bounds, including primary metadata.
        for timestamp in conversation
            .messages
            .iter()
            .filter_map(|message| message.created_at)
        {
            conversation.started_at = Some(
                conversation
                    .started_at
                    .map_or(timestamp, |old| old.min(timestamp)),
            );
            conversation.ended_at = Some(
                conversation
                    .ended_at
                    .map_or(timestamp, |old| old.max(timestamp)),
            );
        }
    } else if added {
        conversation.messages.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.idx.cmp(&right.idx))
        });
        reindex_messages(&mut conversation.messages);
    }
    Ok(bytes_read)
}

fn tick_augment_progress(progress_tick: Option<&(dyn Fn() + Send + Sync)>, line_no_zero: usize) {
    if line_no_zero.is_multiple_of(AUGMENT_HEARTBEAT_LINE_STRIDE)
        && let Some(tick) = progress_tick
    {
        tick();
    }
}

pub(crate) fn modern_codex_message(raw: &Value) -> Option<NormalizedMessage> {
    let entry_type = raw.get("type").and_then(Value::as_str)?;
    let payload = raw.get("payload")?;
    let created_at = raw.get("timestamp").and_then(parse_timestamp);

    match entry_type {
        "response_item" => response_item_message(payload, created_at, raw),
        "event_msg" => event_message(payload, created_at, raw),
        _ => None,
    }
}

fn response_item_message(
    payload: &Value,
    created_at: Option<i64>,
    raw: &Value,
) -> Option<NormalizedMessage> {
    match payload.get("type").and_then(Value::as_str) {
        Some("message") | None => {
            let content = payload.get("content").and_then(flatten_modern_content)?;
            let role = payload
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("agent")
                .to_string();
            Some(normalized_message(
                role,
                None,
                created_at,
                content,
                raw.clone(),
                payload.get("content").map_or_else(
                    Vec::new,
                    franken_agent_detection::extract_invocations_from_content_blocks,
                ),
            ))
        }
        Some("function_call" | "custom_tool_call") => {
            let freeform = payload.get("type").and_then(Value::as_str) == Some("custom_tool_call");
            let tool_name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            // Custom tools (notably apply_patch) carry literal `input`, not
            // JSON-encoded `arguments`. Preserve even JSON-looking freeform
            // input as a string; the invocation and searchable body must not
            // silently change its type or whitespace.
            let arguments = if freeform {
                Some(Value::String(payload.get("input")?.as_str()?.to_string()))
            } else {
                payload.get("arguments").cloned()
            };
            let content = if freeform {
                let input = arguments.as_ref()?.as_str()?;
                if input.is_empty() {
                    format!("[Tool: {tool_name}]")
                } else {
                    format!("[Tool: {tool_name}]\n{input}")
                }
            } else {
                tool_call_content(tool_name, arguments.as_ref())
            };
            let call_id = payload
                .get("call_id")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(normalized_message(
                "assistant".to_string(),
                None,
                created_at,
                content,
                raw.clone(),
                vec![franken_agent_detection::NormalizedInvocation {
                    kind: "tool".to_string(),
                    name: tool_name.to_string(),
                    raw_name: None,
                    call_id,
                    arguments: if freeform {
                        arguments
                    } else {
                        arguments.and_then(normalize_invocation_arguments)
                    },
                }],
            ))
        }
        Some("web_search_call") => web_search_message(payload, created_at, "web_search_call"),
        Some("function_call_output") => {
            let output = payload.get("output").and_then(Value::as_str)?;
            let call_id = payload.get("call_id").and_then(Value::as_str);
            Some(normalized_message(
                "tool".to_string(),
                None,
                created_at,
                tool_output_content(call_id, output),
                raw.clone(),
                Vec::new(),
            ))
        }
        _ => None,
    }
}

fn event_message(
    payload: &Value,
    created_at: Option<i64>,
    raw: &Value,
) -> Option<NormalizedMessage> {
    match payload.get("type").and_then(Value::as_str) {
        Some("web_search_end") => web_search_message(payload, created_at, "web_search_end"),
        Some("agent_message") => {
            let content = payload
                .get("message")
                .or_else(|| payload.get("text"))
                .and_then(Value::as_str)?
                .trim()
                .to_string();
            non_empty_message("assistant".to_string(), None, created_at, content, raw)
        }
        Some("tool_result") => {
            let output = payload
                .get("output")
                .or_else(|| payload.get("result"))
                .and_then(Value::as_str)?;
            let call_id = payload
                .get("call_id")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str);
            Some(normalized_message(
                "tool".to_string(),
                None,
                created_at,
                tool_output_content(call_id, output),
                raw.clone(),
                Vec::new(),
            ))
        }
        _ => None,
    }
}

fn web_search_message(
    payload: &Value,
    created_at: Option<i64>,
    record_type: &str,
) -> Option<NormalizedMessage> {
    let action = payload.get("action");
    let event = record_type == "web_search_end";
    let kind = match action {
        Some(action) => action.get("type")?.as_str()?,
        None if event => "search",
        None => return None,
    };
    let keys: &[&str] = match kind {
        "search" => &["query"],
        "open_page" => &["url"],
        "find_in_page" => &["url", "pattern"],
        _ => return None,
    };
    let mut arguments = serde_json::Map::new();
    for &key in keys {
        let fallback = if event && key == "query" {
            payload.get("query").and_then(Value::as_str)
        } else {
            None
        };
        let value = action
            .and_then(|action| action.get(key))
            .and_then(Value::as_str)
            .or(fallback);
        if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
            arguments.insert(key.to_string(), Value::from(value));
        }
    }
    if kind == "search"
        && let Some(queries) = action
            .and_then(|action| action.get("queries"))
            .and_then(Value::as_array)
    {
        let queries: Vec<_> = queries
            .iter()
            .filter_map(Value::as_str)
            .filter(|query| !query.trim().is_empty())
            .map(Value::from)
            .collect();
        if !queries.is_empty() {
            arguments.insert("queries".to_string(), Value::Array(queries));
        }
    }
    if arguments.is_empty() {
        return None;
    }
    arguments.insert("type".to_string(), Value::from(kind));
    let arguments = Value::Object(arguments);
    let id_key = if event { "call_id" } else { "id" };
    let call_id = payload
        .get(id_key)
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    // Copy only fields from the public action. Web-search response items may
    // also carry encrypted_content and completion events may carry raw results.
    let extra = serde_json::json!({
        "type": record_type, "role": "assistant", "timestamp": created_at,
        "call_id": call_id, "action": &arguments
    });
    Some(normalized_message(
        "assistant".to_string(),
        None,
        created_at,
        tool_call_content("web_search", Some(&arguments)),
        extra,
        vec![franken_agent_detection::NormalizedInvocation {
            kind: "tool".to_string(),
            name: "web_search".to_string(),
            raw_name: None,
            call_id: call_id.map(str::to_string),
            arguments: Some(arguments),
        }],
    ))
}

fn native_web_search(message: &NormalizedMessage) -> bool {
    matches!(
        message.extra.get("type").and_then(Value::as_str),
        Some("web_search_call" | "web_search_end")
    )
}

fn normalized_message(
    role: String,
    author: Option<String>,
    created_at: Option<i64>,
    content: String,
    extra: Value,
    invocations: Vec<franken_agent_detection::NormalizedInvocation>,
) -> NormalizedMessage {
    NormalizedMessage {
        idx: 0,
        role,
        author,
        created_at,
        content,
        extra,
        invocations,
        snippets: Vec::new(),
    }
}

fn non_empty_message(
    role: String,
    author: Option<String>,
    created_at: Option<i64>,
    content: String,
    raw: &Value,
) -> Option<NormalizedMessage> {
    (!content.trim().is_empty())
        .then(|| normalized_message(role, author, created_at, content, raw.clone(), Vec::new()))
}

fn flatten_modern_content(content: &Value) -> Option<String> {
    if let Some(text) = content
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return Some(text.to_string());
    }

    let mut parts = Vec::new();
    for item in content.as_array()? {
        let text = modern_content_part_text(item);

        let text = text.trim();
        if !text.is_empty() {
            parts.push(text.to_string());
        }
    }

    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn modern_content_part_text(item: &Value) -> String {
    if let Some(text) = item.as_str() {
        return text.to_string();
    }

    let item_type = item.get("type").and_then(Value::as_str);
    if matches!(
        item_type,
        None | Some("text") | Some("input_text") | Some("output_text")
    ) {
        return item
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
    }

    if item_type == Some("tool_use") {
        let tool_name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let detail = item
            .get("input")
            .and_then(|input| {
                input
                    .get("description")
                    .or_else(|| input.get("file_path"))
                    .or_else(|| input.get("path"))
                    .or_else(|| input.get("command"))
            })
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        return if detail.is_empty() {
            format!("[Tool: {tool_name}]")
        } else {
            format!("[Tool: {tool_name} - {detail}]")
        };
    }

    String::new()
}

fn tool_call_content(tool_name: &str, arguments: Option<&Value>) -> String {
    let mut content = format!("[Tool: {tool_name}]");
    if let Some(arguments) = arguments.and_then(argument_text) {
        content.push('\n');
        content.push_str(&arguments);
    }
    content
}

fn tool_output_content(call_id: Option<&str>, output: &str) -> String {
    let label = call_id.map_or_else(
        || "[Tool output]".to_string(),
        |id| format!("[Tool output: {id}]"),
    );
    let output = truncate_tool_output(output.trim());
    if output.is_empty() {
        label
    } else {
        format!("{label}\n{output}")
    }
}

fn argument_text(arguments: &Value) -> Option<String> {
    let text = match arguments {
        Value::String(text) => text.trim().to_string(),
        other => serde_json::to_string(other).ok()?,
    };
    (!text.is_empty()).then_some(text)
}

fn normalize_invocation_arguments(arguments: Value) -> Option<Value> {
    match arguments {
        Value::String(text) => serde_json::from_str(&text)
            .ok()
            .or_else(|| (!text.trim().is_empty()).then_some(Value::String(text))),
        Value::Null => None,
        other => Some(other),
    }
}

fn truncate_tool_output(output: &str) -> String {
    let mut truncated = String::new();
    let mut chars = output.chars();
    for _ in 0..MAX_INDEXED_TOOL_OUTPUT_CHARS {
        let Some(ch) = chars.next() else {
            return output.to_string();
        };
        truncated.push(ch);
    }
    let omitted = chars.count();
    truncated.push_str(&format!(
        "\n[truncated {omitted} additional chars from tool output]"
    ));
    truncated
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ModernCodexMessageSignature {
    role: String,
    author: Option<String>,
    created_at: Option<i64>,
    content_hash: [u8; 32],
}

fn modern_codex_message_signature(message: &NormalizedMessage) -> ModernCodexMessageSignature {
    ModernCodexMessageSignature {
        role: message.role.clone(),
        author: message.author.clone(),
        created_at: message.created_at,
        content_hash: *blake3::hash(message.content.as_bytes()).as_bytes(),
    }
}

/// This response form is emitted by both parsers with different display text.
/// Match the primary parser's exact string, before labels or truncation. It
/// drops blank outputs; event-only results must remain eligible for enrichment.
fn primary_codex_tool_output(raw: &Value) -> Option<&str> {
    if raw.get("type").and_then(Value::as_str) != Some("response_item") {
        return None;
    }
    let payload = raw.get("payload")?;
    if payload.get("type").and_then(Value::as_str) != Some("function_call_output") {
        return None;
    }
    payload
        .get("output")
        .and_then(Value::as_str)
        .filter(|output| !output.trim().is_empty())
}

fn is_compacted_codex_message_extra(extra: &Value) -> bool {
    extra.as_object().is_some_and(|extra| {
        extra.is_empty() || (extra.len() == 1 && extra.get("cass").is_some_and(Value::is_object))
    })
}

fn consume_initial_occurrence(remaining: Option<&mut usize>) -> bool {
    match remaining {
        Some(remaining) if *remaining > 0 => {
            *remaining -= 1;
            true
        }
        _ => false,
    }
}

/// Feed the same compact JSON bytes to BLAKE3 without retaining a second
/// record-sized allocation. One writer is reused for the entire rollout.
fn modern_codex_raw_signature(
    writer: &mut BufWriter<blake3::Hasher>,
    raw: &Value,
) -> Result<[u8; 32]> {
    serde_json::to_writer(&mut *writer, raw).context("serialize Codex source identity")?;
    writer.flush().context("finish Codex source identity")?;
    let hasher = writer.get_mut();
    let digest = *hasher.finalize().as_bytes();
    hasher.reset();
    Ok(digest)
}

fn modern_codex_message_call_ids(message: &NormalizedMessage) -> impl Iterator<Item = String> + '_ {
    message
        .invocations
        .iter()
        .filter_map(|invocation| invocation.call_id.clone())
}

/// Identical tool text is not identical tool activity. Prefer native call IDs
/// over the text fallback, and never merge distinct native IDs just because
/// their timestamps, tool names, and arguments happen to match.
fn compatible_tool_call_identity(
    existing: &NormalizedMessage,
    candidate: &NormalizedMessage,
) -> bool {
    let existing_has_id = existing
        .invocations
        .iter()
        .any(|call| call.call_id.is_some());
    let candidate_has_id = candidate
        .invocations
        .iter()
        .any(|call| call.call_id.is_some());
    !existing_has_id
        || !candidate_has_id
        || candidate.invocations.iter().any(|candidate_call| {
            candidate_call.call_id.as_ref().is_some_and(|candidate_id| {
                existing
                    .invocations
                    .iter()
                    .any(|call| call.call_id.as_ref() == Some(candidate_id))
            })
        })
}

fn merge_modern_codex_tool_call(
    existing: &mut NormalizedMessage,
    candidate: &NormalizedMessage,
) -> bool {
    // A completion event may precede the canonical response item and carry
    // only a display query. Prefer the structured response for the same ID.
    if existing.extra["type"] == "web_search_end"
        && candidate.extra["type"] == "web_search_call"
        && let (Some(old), Some(new)) =
            (existing.invocations.first(), candidate.invocations.first())
        && old.call_id.is_some()
        && old.call_id == new.call_id
    {
        existing.content.clone_from(&candidate.content);
        existing.invocations.clone_from(&candidate.invocations);
        existing.extra.clone_from(&candidate.extra);
        return true;
    }
    let mut changed = false;
    let mut matched_invocation = false;
    let mut upgraded_unknown_call_id = None;

    for candidate_invocation in &candidate.invocations {
        let existing_invocation = existing.invocations.iter_mut().find(|invocation| {
            match (
                invocation.call_id.as_deref(),
                candidate_invocation.call_id.as_deref(),
            ) {
                (Some(existing_id), Some(candidate_id)) => existing_id == candidate_id,
                (None, None) => {
                    invocation.kind == candidate_invocation.kind
                        && invocation.name == candidate_invocation.name
                }
                _ => false,
            }
        });

        if let Some(existing_invocation) = existing_invocation {
            matched_invocation = true;
            let matched_call_id = existing_invocation.call_id.is_some()
                && existing_invocation.call_id == candidate_invocation.call_id;
            let literal_custom_input = matched_call_id
                && candidate
                    .extra
                    .pointer("/payload/type")
                    .and_then(Value::as_str)
                    == Some("custom_tool_call")
                && candidate_invocation
                    .arguments
                    .as_ref()
                    .is_some_and(Value::is_string);
            if (existing_invocation.arguments.is_none() || literal_custom_input)
                && candidate_invocation.arguments.is_some()
                && existing_invocation.arguments != candidate_invocation.arguments
            {
                existing_invocation
                    .arguments
                    .clone_from(&candidate_invocation.arguments);
                changed = true;
            }
            if existing_invocation.raw_name.is_none() && candidate_invocation.raw_name.is_some() {
                existing_invocation
                    .raw_name
                    .clone_from(&candidate_invocation.raw_name);
                changed = true;
            }
            if existing_invocation.name == "unknown" && candidate_invocation.name != "unknown" {
                if matched_call_id {
                    upgraded_unknown_call_id.clone_from(&existing_invocation.call_id);
                }
                existing_invocation
                    .name
                    .clone_from(&candidate_invocation.name);
                changed = true;
            }
        } else {
            existing.invocations.push(candidate_invocation.clone());
            matched_invocation = true;
            changed = true;
        }
    }

    let resolves_unknown_placeholder = upgraded_unknown_call_id.as_deref().is_some_and(|call_id| {
        existing.content == "[Tool: unknown]"
            && candidate.invocations.iter().any(|invocation| {
                invocation.call_id.as_deref() == Some(call_id)
                    && invocation.name != "unknown"
                    && tool_call_content_has_name(&candidate.content, &invocation.name)
            })
    });
    if matched_invocation
        && candidate.content.len() > existing.content.len()
        && (candidate.content.starts_with(&existing.content) || resolves_unknown_placeholder)
    {
        existing.content.clone_from(&candidate.content);
        changed = true;
    }

    changed
}

fn tool_call_content_has_name(content: &str, tool_name: &str) -> bool {
    let prefix = format!("[Tool: {tool_name}]");
    content == prefix
        || content
            .strip_prefix(&prefix)
            .is_some_and(|rest| rest.starts_with('\n'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn message(content: &str, call_id: Option<&str>) -> NormalizedMessage {
        NormalizedMessage {
            idx: 0,
            role: "assistant".to_string(),
            author: None,
            created_at: Some(1_700_000_000_000),
            content: content.to_string(),
            extra: Value::Null,
            invocations: call_id
                .map(|call_id| {
                    vec![franken_agent_detection::NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: "shell".to_string(),
                        raw_name: None,
                        call_id: Some(call_id.to_string()),
                        arguments: None,
                    }]
                })
                .unwrap_or_default(),
            snippets: Vec::new(),
        }
    }

    #[test]
    fn streaming_raw_signatures_match_the_complete_json_encoding() -> Result<()> {
        let large = serde_json::json!({
            "payload": {"output": "café\\n\n🦀\"".repeat(32_768)},
            "metadata": [1, null, {"nested": true}]
        });
        let small = serde_json::json!({"text": "next record"});
        // An unusually small buffer exercises splits within the encoding and
        // the direct-write path for individual values larger than the buffer.
        let mut writer = BufWriter::with_capacity(31, blake3::Hasher::new());
        let initial_capacity = writer.capacity();
        for raw in [&large, &small, &Value::Null, &small, &large] {
            let expected = blake3::hash(&serde_json::to_vec(raw)?);
            assert_eq!(
                modern_codex_raw_signature(&mut writer, raw)?,
                *expected.as_bytes()
            );
            assert!(writer.buffer().is_empty());
            assert_eq!(writer.capacity(), initial_capacity);
        }
        Ok(())
    }

    #[test]
    fn modern_codex_tool_call_merge_enriches_content_without_duplication() {
        let mut existing = message("[Tool: shell]", Some("call-1"));
        existing.idx = 7;
        existing.author = Some("codex".to_string());
        existing.invocations[0].arguments = Some(serde_json::json!({"cmd": "git status"}));
        existing.extra = serde_json::json!({"canonical": true});
        let mut candidate = message("[Tool: shell]\n{\"cmd\":\"git status\"}", Some("call-1"));
        candidate.invocations[0].arguments = Some(serde_json::json!({"cmd": "git status"}));
        let stable_identity = (
            existing.idx,
            existing.role.clone(),
            existing.author.clone(),
            existing.created_at,
            existing.extra.clone(),
        );

        assert!(merge_modern_codex_tool_call(&mut existing, &candidate));
        assert_eq!(existing.content, "[Tool: shell]\n{\"cmd\":\"git status\"}");
        assert_eq!(
            (
                existing.idx,
                existing.role.clone(),
                existing.author.clone(),
                existing.created_at,
                existing.extra.clone(),
            ),
            stable_identity,
            "enrichment must not replace the canonical message identity"
        );
        assert_eq!(existing.invocations.len(), 1);
        assert!(!merge_modern_codex_tool_call(&mut existing, &candidate));

        let mut missing_invocation = message("[Tool: shell]", None);
        assert!(merge_modern_codex_tool_call(
            &mut missing_invocation,
            &candidate
        ));
        assert_eq!(missing_invocation.invocations, candidate.invocations);
        assert_eq!(missing_invocation.content, candidate.content);
    }

    #[test]
    fn modern_codex_tool_call_merge_resolves_same_call_unknown_placeholder() {
        let mut existing = message("[Tool: unknown]", Some("call-1"));
        existing.invocations[0].name = "unknown".to_string();
        let mut candidate = message(
            "[Tool: exec_command]\n{\"cmd\":\"git status\"}",
            Some("call-1"),
        );
        candidate.invocations[0].name = "exec_command".to_string();
        candidate.invocations[0].arguments = Some(serde_json::json!({"cmd": "git status"}));

        assert!(merge_modern_codex_tool_call(&mut existing, &candidate));
        assert_eq!(existing.invocations.len(), 1);
        assert_eq!(existing.invocations[0].name, "exec_command");
        assert_eq!(
            existing.invocations[0].arguments,
            candidate.invocations[0].arguments
        );
        assert_eq!(existing.content, candidate.content);
        assert!(!merge_modern_codex_tool_call(&mut existing, &candidate));
    }

    #[test]
    fn modern_codex_tool_call_merge_rejects_unrelated_content_replacement() {
        let mut existing = message("canonical response", Some("call-1"));
        let candidate = message("unrelated replacement", Some("call-1"));

        assert!(!merge_modern_codex_tool_call(&mut existing, &candidate));
        assert_eq!(existing.content, "canonical response");
        assert_eq!(existing.invocations.len(), 1);
    }

    #[test]
    fn augment_progress_ticks_only_the_owning_scan_context_at_stride() {
        let owner_ticks = AtomicUsize::new(0);
        let unrelated_ticks = AtomicUsize::new(0);
        let owner = || {
            owner_ticks.fetch_add(1, Ordering::Relaxed);
        };
        let unrelated = || {
            unrelated_ticks.fetch_add(1, Ordering::Relaxed);
        };

        tick_augment_progress(Some(&owner), 0);
        tick_augment_progress(Some(&owner), AUGMENT_HEARTBEAT_LINE_STRIDE - 1);
        tick_augment_progress(Some(&owner), AUGMENT_HEARTBEAT_LINE_STRIDE);
        tick_augment_progress(None, AUGMENT_HEARTBEAT_LINE_STRIDE * 2);

        assert_eq!(owner_ticks.load(Ordering::Relaxed), 2);
        assert_eq!(unrelated_ticks.load(Ordering::Relaxed), 0);
        let _ = unrelated;
    }

    fn response(payload: Value) -> Value {
        serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-06-28T10:00:05.000Z",
            "payload": payload
        })
    }

    fn custom_call(call_id: &str, input: &str) -> Value {
        response(serde_json::json!({
            "type": "custom_tool_call", "name": "apply_patch",
            "call_id": call_id, "input": input
        }))
    }

    fn conversation_at(path: &std::path::Path) -> NormalizedConversation {
        NormalizedConversation {
            agent_slug: "codex".to_string(),
            external_id: Some("freeform-test".to_string()),
            title: Some("freeform patch history".to_string()),
            workspace: None,
            source_path: path.to_path_buf(),
            started_at: None,
            ended_at: None,
            metadata: Value::Null,
            messages: Vec::new(),
        }
    }

    #[test]
    fn custom_tool_input_is_searchable_without_reinterpreting_freeform_bytes() {
        for input in [
            "*** Begin Patch\n*** Add File: 日本語.rs\n+scope_marker\n*** End Patch\n",
            " {\"cmd\":\"not a function argument\"} \n",
            "123",
            "",
        ] {
            let raw = custom_call("patch-1", input);
            let parsed = modern_codex_message(&raw).expect("custom tool message");
            assert_eq!(parsed.role, "assistant");
            assert_eq!(parsed.extra, raw);
            assert_eq!(parsed.invocations.len(), 1);
            assert_eq!(parsed.invocations[0].call_id.as_deref(), Some("patch-1"));
            assert_eq!(parsed.invocations[0].name, "apply_patch");
            assert_eq!(
                parsed.invocations[0].arguments,
                Some(Value::String(input.to_string()))
            );
            let expected = if input.is_empty() {
                "[Tool: apply_patch]".to_string()
            } else {
                format!("[Tool: apply_patch]\n{input}")
            };
            assert_eq!(parsed.content, expected);
        }
    }

    #[test]
    fn malformed_custom_input_is_not_invented_or_read_from_arguments() {
        for input in [
            Value::Null,
            serde_json::json!(123),
            serde_json::json!({"cmd": "x"}),
        ] {
            let raw = response(serde_json::json!({
                "type": "custom_tool_call", "name": "apply_patch",
                "call_id": "patch-1", "input": input, "arguments": "wrong field"
            }));
            assert!(modern_codex_message(&raw).is_none());
        }
        let function = response(serde_json::json!({
            "type": "function_call", "name": "exec_command", "call_id": "shell-1",
            "arguments": "{\"cmd\":\"git status\"}"
        }));
        let parsed = modern_codex_message(&function).expect("function call");
        assert_eq!(
            parsed.invocations[0].arguments,
            Some(serde_json::json!({"cmd": "git status"}))
        );
        assert_eq!(
            parsed.content,
            "[Tool: exec_command]\n{\"cmd\":\"git status\"}"
        );
    }

    #[test]
    fn freeform_enrichment_keeps_distinct_native_calls_and_is_replay_stable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-freeform.jsonl");
        let input = "*** Begin Patch\n+same_input_distinct_calls\n*** End Patch\n";
        let first = custom_call("patch-1", input);
        let second = custom_call("patch-2", input);
        let output = response(serde_json::json!({
            "type": "function_call_output", "call_id": "patch-1", "output": "patch applied"
        }));
        std::fs::write(&path, format!("{first}\n{second}\n{output}\n"))?;
        let before = std::fs::read(&path)?;
        let mut conversation = conversation_at(&path);
        augment_modern_codex_messages(&mut conversation, None)?;
        assert_eq!(conversation.messages.len(), 3);
        for (index, expected) in ["patch-1", "patch-2"].into_iter().enumerate() {
            let call = &conversation.messages[index];
            assert_eq!(call.invocations.len(), 1);
            assert_eq!(call.invocations[0].call_id.as_deref(), Some(expected));
            assert!(call.content.contains("same_input_distinct_calls"));
        }
        assert_eq!(conversation.messages[2].role, "tool");
        let snapshot = serde_json::to_value(&conversation)?;
        augment_modern_codex_messages(&mut conversation, None)?;
        assert_eq!(serde_json::to_value(&conversation)?, snapshot);
        assert_eq!(std::fs::read(&path)?, before);
        Ok(())
    }

    #[test]
    fn compacted_tool_outputs_keep_exact_primary_rows_and_are_replay_stable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-compacted-outputs.jsonl");
        let repeated_output = " \tunchanged café 🦀\r\n ";
        let long_output = format!("  {}\n", "🦀".repeat(MAX_INDEXED_TOOL_OUTPUT_CHARS + 1));
        let records = [
            response(serde_json::json!({
                "type": "function_call_output", "call_id": "first", "output": repeated_output
            })),
            response(serde_json::json!({
                "type": "function_call_output", "call_id": "second", "output": repeated_output
            })),
            response(serde_json::json!({
                "type": "function_call_output", "call_id": "long", "output": long_output
            })),
        ];
        let body = records
            .iter()
            .map(|raw| format!("{raw}\n"))
            .collect::<String>();
        std::fs::write(&path, &body)?;
        let mut conversation = conversation_at(&path);
        for (index, raw) in records.iter().enumerate() {
            let mut canonical = modern_codex_message(raw).expect("tool output");
            canonical.idx = index as i64;
            // These are the primary parser's exact text and two compact forms.
            canonical.content = raw["payload"]["output"].as_str().unwrap().to_string();
            canonical.extra = if index == 1 {
                serde_json::json!({"cass": {"model": "fixture-model"}})
            } else {
                serde_json::json!({})
            };
            conversation.messages.push(canonical);
        }
        let snapshot = serde_json::to_value(&conversation)?;
        for _ in 0..2 {
            augment_modern_codex_messages(&mut conversation, None)?;
            assert_eq!(
                serde_json::to_value(&conversation)?,
                snapshot,
                "retain every primary row, including long text, metadata, and ordinals"
            );
        }
        assert_eq!(std::fs::read_to_string(&path)?, body);
        Ok(())
    }

    #[test]
    fn tool_output_matching_consumes_initial_occurrences_once_and_keeps_events() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-output-occurrences.jsonl");
        let output = "shared output";
        let first = response(serde_json::json!({
            "type": "function_call_output", "call_id": "first", "output": output
        }));
        let distinct = response(serde_json::json!({
            "type": "function_call_output", "call_id": "distinct", "output": output
        }));
        let event = |call_id| {
            serde_json::json!({
                "type": "event_msg",
                "timestamp": "2026-06-28T10:00:06.000Z",
                "payload": {"type": "tool_result", "call_id": call_id, "output": output}
            })
        };
        // Events arrive while compact inventory is still available. Three
        // identical native records and a distinct ID require four native rows.
        let body = format!(
            "{}\n{}\n{first}\n{first}\n{first}\n{distinct}\n",
            event("event-first"),
            event("event-second")
        );
        std::fs::write(&path, &body)?;
        let mut conversation = conversation_at(&path);
        for compacted in [true, false] {
            let mut canonical = modern_codex_message(&first).expect("tool output");
            canonical.idx = conversation.messages.len() as i64;
            canonical.content = output.to_string();
            if compacted {
                canonical.extra = serde_json::json!({});
            }
            conversation.messages.push(canonical);
        }

        augment_modern_codex_messages(&mut conversation, None)?;
        assert_eq!(conversation.messages.len(), 6);
        assert_eq!(
            conversation
                .messages
                .iter()
                .filter(|message| message.content == output)
                .count(),
            2,
            "both original primary occurrences remain"
        );
        for call_id in ["first", "distinct", "event-first", "event-second"] {
            let expected = format!("[Tool output: {call_id}]\n{output}");
            assert_eq!(
                conversation
                    .messages
                    .iter()
                    .filter(|message| message.content == expected)
                    .count(),
                1,
                "one additional occurrence for {call_id}"
            );
        }
        let snapshot = serde_json::to_value(&conversation)?;
        augment_modern_codex_messages(&mut conversation, None)?;
        assert_eq!(serde_json::to_value(&conversation)?, snapshot);
        assert_eq!(std::fs::read_to_string(&path)?, body);
        Ok(())
    }

    #[test]
    fn freeform_enrichment_updates_fad_placeholders_in_place() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-placeholders.jsonl");
        let first = custom_call("patch-1", "same patch bytes");
        let second = custom_call("patch-2", "same patch bytes");
        std::fs::write(&path, format!("{first}\n{second}\n"))?;
        let mut conversation = conversation_at(&path);
        for (idx, raw) in [&first, &second].into_iter().enumerate() {
            let mut canonical = modern_codex_message(raw).expect("canonical call");
            canonical.idx = idx as i64;
            canonical.content = "[Tool: apply_patch]".to_string();
            // FAD deliberately compacts extra on large rollouts, so raw-record
            // matching cannot be the only way to find this canonical message.
            canonical.extra = serde_json::json!({"compacted": true, "slot": idx});
            conversation.messages.push(canonical);
        }
        let identity = conversation
            .messages
            .iter()
            .map(|message| {
                (
                    message.idx,
                    message.created_at,
                    message.extra.clone(),
                    message.invocations.clone(),
                )
            })
            .collect::<Vec<_>>();
        augment_modern_codex_messages(&mut conversation, None)?;
        assert_eq!(conversation.messages.len(), 2);
        for (message, expected) in conversation.messages.iter().zip(identity) {
            assert_eq!(message.content, "[Tool: apply_patch]\nsame patch bytes");
            assert_eq!(
                (
                    message.idx,
                    message.created_at,
                    message.extra.clone(),
                    message.invocations.clone()
                ),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn freeform_enrichment_repairs_json_looking_input_without_replacing_identity() {
        let raw = custom_call("patch-1", " 123 \n");
        let candidate = modern_codex_message(&raw).expect("literal custom input");
        let mut canonical = candidate.clone();
        canonical.idx = 12;
        canonical.content = "[Tool: apply_patch]".to_string();
        canonical.extra = serde_json::json!({"compacted": true});
        canonical.invocations[0].arguments = Some(serde_json::json!(123));
        assert!(merge_modern_codex_tool_call(&mut canonical, &candidate));
        assert_eq!(
            canonical.invocations[0].arguments,
            Some(Value::String(" 123 \n".to_string()))
        );
        assert_eq!(canonical.idx, 12);
        assert_eq!(canonical.extra, serde_json::json!({"compacted": true}));
        assert_eq!(canonical.created_at, candidate.created_at);
        assert!(!merge_modern_codex_tool_call(&mut canonical, &candidate));
    }

    #[test]
    fn enrichment_missing_source_fails_instead_of_certifying_incomplete_history() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut conversation = conversation_at(&dir.path().join("rollout-missing.jsonl"));
        let error = augment_modern_codex_messages(&mut conversation, None).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::NotFound)
        );
        assert!(conversation.messages.is_empty());
        Ok(())
    }

    #[test]
    fn enrichment_invalid_utf8_is_not_successful_eof() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut conversation = conversation_at(&dir.path().join("rollout-utf8.jsonl"));
        let mut reader = io::Cursor::new(b"\xff\n");
        let error = augment_modern_codex_reader(&mut conversation, None, &mut reader).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::InvalidData)
        );
        Ok(())
    }

    #[test]
    fn enrichment_propagates_read_failure_after_valid_records() -> Result<()> {
        struct FailingRead(io::Cursor<Vec<u8>>);
        impl Read for FailingRead {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                if self.0.position() == self.0.get_ref().len() as u64 {
                    Err(io::Error::other("injected source read failure"))
                } else {
                    self.0.read(bytes)
                }
            }
        }
        let dir = tempfile::tempdir()?;
        let raw = custom_call("patch-1", "read_failure_prefix");
        let mut conversation = conversation_at(&dir.path().join("rollout-fault.jsonl"));
        let mut reader = BufReader::new(FailingRead(io::Cursor::new(
            format!("{raw}\n").into_bytes(),
        )));
        let error = augment_modern_codex_reader(&mut conversation, None, &mut reader).unwrap_err();
        assert!(
            error
                .chain()
                .any(|cause| cause.to_string().contains("injected source read failure"))
        );
        assert_eq!(
            conversation.messages.len(),
            1,
            "test actually consumed a prefix before the fault"
        );
        Ok(())
    }

    #[test]
    fn enrichment_accepts_bom_malformed_historical_lines_and_complete_eof_record() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-bom.jsonl");
        let first = custom_call("patch-1", "first_patch");
        let second = custom_call("patch-2", "last_patch_without_newline");
        let bytes = format!("\u{feff}{first}\nnot-json\n\n{second}");
        std::fs::write(&path, &bytes)?;
        let mut conversation = conversation_at(&path);
        augment_modern_codex_messages(&mut conversation, None)?;
        assert_eq!(conversation.messages.len(), 2);
        assert!(conversation.messages[0].content.contains("first_patch"));
        assert!(
            conversation.messages[1]
                .content
                .contains("last_patch_without_newline")
        );
        assert_eq!(std::fs::read_to_string(&path)?, bytes);
        Ok(())
    }

    #[test]
    fn incomplete_last_record_fails_then_retry_reads_the_completed_append() -> Result<()> {
        use std::io::Write;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-active.jsonl");
        let first = custom_call("patch-1", "complete_prefix");
        let second = custom_call("patch-2", "completed_tail").to_string();
        let split = second.len() - 1;
        std::fs::write(&path, format!("{first}\n{}", &second[..split]))?;
        let mut partial = conversation_at(&path);
        let error = augment_modern_codex_messages(&mut partial, None).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::UnexpectedEof)
        );
        let mut writer = std::fs::OpenOptions::new().append(true).open(&path)?;
        writer.write_all(&second.as_bytes()[split..])?;
        writer.flush()?;
        let before_retry = std::fs::read(&path)?;
        let mut retry = conversation_at(&path);
        augment_modern_codex_messages(&mut retry, None)?;
        assert_eq!(retry.messages.len(), 2);
        assert!(retry.messages[1].content.contains("completed_tail"));
        assert_eq!(std::fs::read(&path)?, before_retry);
        Ok(())
    }

    fn age_rollout(path: &std::path::Path) -> Result<()> {
        File::open(path)?
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7_200))?;
        Ok(())
    }

    #[test]
    fn inactive_cut_tail_preserves_complete_records_without_editing_the_source() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-abandoned.jsonl");
        let complete = custom_call("patch-1", "recoverable_complete_record");
        let tail = custom_call("patch-2", "incomplete_record_must_stay_absent").to_string();
        let bytes = format!("{complete}\n{}", &tail[..tail.len() - 1]);
        std::fs::write(&path, &bytes)?;
        age_rollout(&path)?;
        let before = std::fs::metadata(&path)?;
        let mut conversation = conversation_at(&path);
        for _ in 0..2 {
            augment_modern_codex_messages(&mut conversation, None)?;
            assert_eq!(conversation.messages.len(), 1);
            assert!(
                conversation.messages[0]
                    .content
                    .contains("recoverable_complete_record")
            );
            assert!(
                !conversation.messages[0]
                    .content
                    .contains("incomplete_record")
            );
        }
        assert_eq!(std::fs::read_to_string(&path)?, bytes);
        assert!(same_rollout_snapshot(&before, &std::fs::metadata(&path)?)?);
        Ok(())
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn old_cut_tail_with_a_writable_descriptor_is_still_retryable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-held-open.jsonl");
        std::fs::write(
            &path,
            format!("{}\n{{\"type\":", custom_call("patch-1", "complete")),
        )?;
        let writer = std::fs::OpenOptions::new().append(true).open(&path)?;
        age_rollout(&path)?;
        let mut conversation = conversation_at(&path);
        let error = augment_modern_codex_messages(&mut conversation, None).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::UnexpectedEof)
        );
        drop(writer);
        augment_modern_codex_messages(&mut conversation, None)?;
        assert_eq!(conversation.messages.len(), 1);
        Ok(())
    }

    #[test]
    fn old_cut_tail_with_an_advisory_lock_is_still_retryable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-locked.jsonl");
        std::fs::write(
            &path,
            format!("{}\n{{\"type\":", custom_call("patch-1", "complete")),
        )?;
        age_rollout(&path)?;
        // Read-only so this exercises the lock check independently of the
        // Linux writable-descriptor census.
        let locked = File::open(&path)?;
        locked.try_lock()?;
        let mut conversation = conversation_at(&path);
        let error = augment_modern_codex_messages(&mut conversation, None).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::UnexpectedEof)
        );
        locked.unlock()?;
        augment_modern_codex_messages(&mut conversation, None)?;
        assert_eq!(conversation.messages.len(), 1);
        Ok(())
    }

    #[test]
    fn inactive_tail_recovery_does_not_hide_invalid_utf8_or_mid_read_truncation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-inactive-invalid.jsonl");
        let complete = format!("{}\n", custom_call("patch-1", "valid_prefix"));
        let mut bytes = complete.as_bytes().to_vec();
        bytes.extend_from_slice(b"{\"type\":\xff");
        std::fs::write(&path, bytes)?;
        age_rollout(&path)?;
        let mut conversation = conversation_at(&path);
        let error = augment_modern_codex_messages(&mut conversation, None).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::InvalidData)
        );

        std::fs::write(&path, format!("{complete}{{\"type\":"))?;
        age_rollout(&path)?;
        let ticks = AtomicUsize::new(0);
        let truncate = || {
            if ticks.fetch_add(1, Ordering::Relaxed) == 0 {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_len(complete.len() as u64)
                    .unwrap();
            }
        };
        let mut conversation = conversation_at(&path);
        let error = augment_modern_codex_messages(&mut conversation, Some(&truncate)).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::UnexpectedEof)
        );
        assert!(error.to_string().contains("truncated while reading"));
        Ok(())
    }

    #[test]
    fn enrichment_detects_appends_without_chasing_the_growing_file() -> Result<()> {
        use std::io::Write;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-growing.jsonl");
        let raw = custom_call("patch-1", "opened_prefix");
        std::fs::write(&path, format!("{raw}\n"))?;
        let ticks = AtomicUsize::new(0);
        let append = || {
            if ticks.fetch_add(1, Ordering::Relaxed) == 0 {
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .unwrap();
                writeln!(file, "{}", custom_call("patch-2", "later_append")).unwrap();
            }
        };
        let mut conversation = conversation_at(&path);
        let error = augment_modern_codex_messages(&mut conversation, Some(&append)).unwrap_err();
        assert!(error.to_string().contains("changed while reading"));
        assert_eq!(
            conversation.messages.len(),
            1,
            "read only the opened prefix"
        );
        let mut retry = conversation_at(&path);
        augment_modern_codex_messages(&mut retry, None)?;
        assert_eq!(retry.messages.len(), 2);
        Ok(())
    }

    #[test]
    fn oversized_enrichment_source_fails_before_parsing_or_allocating_its_body() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-oversized.jsonl");
        let file = File::create(&path)?;
        file.set_len(MAX_AUGMENT_ROLLOUT_BYTES + 1)?;
        let ticks = AtomicUsize::new(0);
        let tick = || {
            ticks.fetch_add(1, Ordering::Relaxed);
        };
        let mut conversation = conversation_at(&path);
        let error = augment_modern_codex_messages(&mut conversation, Some(&tick)).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("admitted read budget"), "{message}");
        assert!(
            message.contains(&format!("({} bytes)", MAX_AUGMENT_ROLLOUT_BYTES + 1)),
            "{message}"
        );
        assert_eq!(ticks.load(Ordering::Relaxed), 0);
        assert!(conversation.messages.is_empty());
        assert_eq!(
            std::fs::metadata(&path)?.len(),
            MAX_AUGMENT_ROLLOUT_BYTES + 1
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn every_connector_route_admits_the_complete_prefix_then_retries_its_tail() -> Result<()> {
        use super::super::ScanRoot;
        use franken_agent_detection::connectors::{SourceCompletion, SourceScanHooks};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-incomplete.jsonl");
        let first = custom_call("patch-1", "canonical_prefix");
        let second = custom_call("patch-2", "retried_tail").to_string();
        std::fs::write(&path, format!("{first}\n{}", &second[..second.len() - 1]))?;
        let ctx = ScanContext::with_roots(
            dir.path().join("cass-data"),
            vec![ScanRoot::local(path.clone())],
            None,
        );
        let connector = CodexConnector::new();
        let unfinished = std::fs::read(&path)?;
        let mut previous_id = None;
        for route in 0..3 {
            let mut emitted = Vec::new();
            let mut completions = 0;
            let mut complete = |done: &SourceCompletion| {
                assert_eq!(done.source.source_path, path);
                assert_eq!(done.source.size_bytes, None);
                assert_eq!(done.source.modified_at_ms, None);
                let receipt = super::super::current_prefix_receipt(&path).unwrap();
                assert!(
                    receipt.partial,
                    "the unfinished EOF must remain discoverable"
                );
                assert_eq!(receipt.committed_bytes, first.to_string().len() as u64 + 1);
                assert_eq!(receipt.admitted_bytes, unfinished.len() as u64);
                completions += 1;
                Ok(())
            };
            match route {
                0 => emitted = connector.scan(&ctx)?,
                1 => connector.scan_with_callback(&ctx, &mut |conversation| {
                    emitted.push(conversation);
                    Ok(())
                })?,
                _ => connector.scan_with_source_boundaries(
                    &ctx,
                    &mut SourceScanHooks {
                        should_scan_source: None,
                        on_source_complete: Some(&mut complete),
                    },
                    &mut |conversation| {
                        emitted.push(conversation);
                        Ok(())
                    },
                )?,
            }
            assert_eq!(emitted.len(), 1);
            assert_eq!(emitted[0].messages.len(), 1);
            assert!(emitted[0].messages[0].content.contains("canonical_prefix"));
            assert!(!emitted[0].messages[0].content.contains("retried_tail"));
            assert_eq!(
                emitted[0].metadata["cass"]["codex_stable_prefix"]["partial"],
                true
            );
            assert_eq!(completions, usize::from(route == 2));
            if route == 0 {
                previous_id = emitted[0].external_id.clone();
            } else {
                assert_eq!(emitted[0].external_id, previous_id);
            }
            assert_eq!(std::fs::read(&path)?, unfinished);
        }
        std::fs::write(&path, format!("{first}\n{second}\n"))?;
        let before = std::fs::read(&path)?;
        let mut emitted = Vec::new();
        let mut completions = 0;
        {
            let mut complete = |_: &SourceCompletion| {
                completions += 1;
                Ok(())
            };
            let mut hooks = SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut complete),
            };
            connector.scan_with_source_boundaries(&ctx, &mut hooks, &mut |conversation| {
                emitted.push(conversation);
                Ok(())
            })?;
        }
        assert_eq!(emitted.len(), 1);
        assert_eq!(completions, 1);
        assert_eq!(emitted[0].messages.len(), 2);
        assert_eq!(emitted[0].external_id, previous_id);
        assert!(emitted[0].messages[0].content.contains("canonical_prefix"));
        assert!(emitted[0].messages[1].content.contains("retried_tail"));
        assert_eq!(std::fs::read(&path)?, before);
        Ok(())
    }

    #[test]
    #[cfg(not(unix))]
    fn every_connector_route_withholds_unfinished_input_without_file_identity() -> Result<()> {
        use super::super::ScanRoot;
        use franken_agent_detection::connectors::{SourceCompletion, SourceScanHooks};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-incomplete.jsonl");
        let first = custom_call("patch-1", "canonical_prefix");
        let second = custom_call("patch-2", "retried_tail").to_string();
        std::fs::write(&path, format!("{first}\n{}", &second[..second.len() - 1]))?;
        let ctx = ScanContext::with_roots(
            dir.path().join("cass-data"),
            vec![ScanRoot::local(path.clone())],
            None,
        );
        let connector = CodexConnector::new();
        assert!(connector.scan(&ctx).is_err());
        for with_boundaries in [false, true] {
            let mut emitted = 0;
            let mut completed = 0;
            let mut deliver = |_: NormalizedConversation| {
                emitted += 1;
                Ok(())
            };
            let mut complete = |_: &SourceCompletion| {
                completed += 1;
                Ok(())
            };
            let result = if with_boundaries {
                connector.scan_with_source_boundaries(
                    &ctx,
                    &mut SourceScanHooks {
                        should_scan_source: None,
                        on_source_complete: Some(&mut complete),
                    },
                    &mut deliver,
                )
            } else {
                connector.scan_with_callback(&ctx, &mut deliver)
            };
            assert!(result.is_err());
            assert_eq!((emitted, completed), (0, 0));
        }
        std::fs::write(&path, format!("{first}\n{second}\n"))?;
        let retry = connector.scan(&ctx)?;
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].messages.len(), 2);
        Ok(())
    }
}

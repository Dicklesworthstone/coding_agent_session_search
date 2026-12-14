//! Caller-owned JSONL decoding without discovery, storage or background work.
//!
//! Labels are opaque and never opened. The caller supplies bytes and ownership;
//! embedded source fields cannot override that authority. Records retain physical
//! order and repeated IDs. Damage and unsupported projections have explicit gaps.
//! This is an evidence boundary, not a sharing export: raw and normalized output
//! can contain credentials. Apply sharing policy before publishing it.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{NormalizedConversation, NormalizedMessage, flatten_content, parse_timestamp};
use crate::model::conversation_packet::{
    ConversationPacket, ConversationPacketProvenance, normalize_role,
};

#[path = "transcript/native.rs"]
mod native;

pub const TRANSCRIPT_SCHEMA_VERSION: u32 = 1;
const MAX_IDENTITY_BYTES: usize = 4096;

/// Explicit wire format. No provider/format is guessed from a source label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TranscriptFormat {
    /// JSONL message objects: role and content, optional id, parent_id, author,
    /// timestamp and schema_version: 1. An absent schema_version means the v1
    /// format the caller explicitly selected.
    MessagesV1,
    /// Claude Code message envelopes, including ordered tool-result blocks.
    ClaudeCode,
    /// Codex response_item/event_msg envelopes and direct message records.
    Codex,
    /// Pi-family records in physical order, with numeric session versions 1–3.
    /// Parent links are retained; active-branch/context reconstruction is not
    /// performed by this byte boundary.
    PiAgent,
    /// The Pi-family wire format with an independently supplied OMP identity.
    Omp,
}

/// Identity supplied by the caller, preserved exactly rather than canonicalized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptSource {
    pub provider: String,
    /// Opaque path or URI. It need not exist or name a local filesystem.
    pub source_path: String,
    pub session_id: Option<String>,
    /// Caller-defined owner/account label, independent of record metadata.
    pub owner: Option<String>,
    pub provenance: ConversationPacketProvenance,
}

/// Nonzero input/physical-line byte limits, checked before JSON allocation.
///
/// At most max_records decoded records and max_records ordinary gaps are kept,
/// plus one terminal limit gap. The same ceiling bounds malformed-line floods.
/// These bound parser input and evidence count, not process RSS or consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptLimits {
    pub max_input_bytes: usize,
    pub max_record_bytes: usize,
    pub max_records: usize,
}

impl Default for TranscriptLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: 16 * 1024 * 1024,
            max_record_bytes: 1024 * 1024,
            max_records: 100_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TailPolicy {
    /// Accept a valid final record without a newline.
    CompleteSnapshot,
    /// Hold back a final physical line without a newline.
    StablePrefix,
}

/// Half-open byte range in the original caller-supplied input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptSpan {
    pub start_byte: usize,
    pub end_byte: usize,
    /// One-based physical starting line. A suffix gap can span unread lines.
    pub line: usize,
}

/// Stable diagnostics contain no source text or parser error excerpts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TranscriptGapKind {
    InvalidUtf8,
    MalformedJson,
    TruncatedJson,
    IncompleteTail,
    InputLimit,
    RecordSizeLimit,
    RecordCountLimit,
    GapCountLimit,
    MessageCountLimit,
    UnsupportedVersion,
    UnsupportedRecord,
    UnsupportedContent,
    InvalidMessage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptGap {
    pub kind: TranscriptGapKind,
    pub span: TranscriptSpan,
    /// Conservative torn-line recovery reached its own work ceiling.
    pub recovery_limited: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptRecord {
    /// Zero-based physical record order, including non-message records.
    pub ordinal: usize,
    /// Exact JSON range excluding surrounding whitespace, BOM and CR/LF.
    pub span: TranscriptSpan,
    pub native_id: Option<String>,
    pub parent_id: Option<String>,
    /// First identical parsed record in this caller-owned source, only when a
    /// native ID exists. Conflicting ID/content/author records are not marked.
    /// Duplicates are retained; this field never authorizes dropping evidence.
    pub duplicate_of: Option<usize>,
    /// Original decoded data, including unprojected metadata/content blocks.
    pub raw: Value,
    /// One provider envelope may contain multiple messages. Indices are
    /// consecutive across records; no timestamp sort or deduplication occurs.
    pub messages: Vec<NormalizedMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecodedTranscript {
    pub schema_version: u32,
    pub source: TranscriptSource,
    pub format: TranscriptFormat,
    pub input_bytes: usize,
    /// High-water position of inspected bytes, including framing/recovery.
    /// Never exceeds the admitted input byte cap.
    pub inspected_bytes: usize,
    pub records: Vec<TranscriptRecord>,
    pub gaps: Vec<TranscriptGap>,
}

#[derive(Debug, thiserror::Error)]
pub enum TranscriptError {
    #[error("transcript limits must be nonzero and max_records must fit signed message indices")]
    InvalidLimits,
    #[error("invalid transcript source identity field: {field}")]
    InvalidSource { field: &'static str },
}

impl DecodedTranscript {
    /// Every projected message in physical source order, including duplicates.
    pub fn messages(&self) -> impl Iterator<Item = &NormalizedMessage> {
        self.records.iter().flat_map(|record| &record.messages)
    }

    /// All supplied nonblank ranges were decoded and projected/recognized.
    /// This does not assert the caller supplied the whole native session.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.gaps.is_empty()
    }

    /// Reuse indexing's versioned normalize-once packet. Caller authority wins
    /// over embedded identity fields. Coordinates and gaps stay in metadata;
    /// no database IDs, titles or workspaces are inferred. Output is owned.
    #[must_use]
    pub fn conversation_packet(&self) -> ConversationPacket {
        let messages = self.messages().cloned().collect::<Vec<_>>();
        let started_at = messages
            .iter()
            .filter_map(|message| message.created_at)
            .min();
        let ended_at = messages
            .iter()
            .filter_map(|message| message.created_at)
            .max();
        let coordinates = self
            .records
            .iter()
            .flat_map(|record| {
                record
                    .messages
                    .iter()
                    .enumerate()
                    .map(move |(within_record, message)| {
                        json!({
                            "message_index": message.idx,
                            "record_ordinal": record.ordinal,
                            "message_in_record": within_record,
                            "span": record.span,
                            "native_id": record.native_id,
                            "parent_id": record.parent_id,
                            "duplicate_of": record.duplicate_of,
                        })
                    })
            })
            .collect::<Vec<_>>();
        let conversation = NormalizedConversation {
            agent_slug: self.source.provider.clone(),
            external_id: self.source.session_id.clone(),
            title: None,
            workspace: None,
            source_path: PathBuf::from(&self.source.source_path),
            started_at,
            ended_at,
            metadata: json!({
                "transcript": {
                    "schema_version": self.schema_version,
                    "format": self.format,
                    "source": self.source,
                    "input_bytes": self.input_bytes,
                    "inspected_bytes": self.inspected_bytes,
                    "complete": self.is_complete(),
                    "message_coordinates": coordinates,
                    "gaps": self.gaps,
                }
            }),
            messages,
        };
        ConversationPacket::from_normalized_conversation(
            &conversation,
            self.source.provenance.clone(),
        )
    }
}

/// Decode supplied bytes without side effects. Damage/limits return partial
/// evidence and typed ranges; invalid caller configuration returns an error.
/// An unfinished stable prefix is never recovered or projected.
pub fn decode_jsonl(
    source: TranscriptSource,
    format: TranscriptFormat,
    input: &[u8],
    limits: TranscriptLimits,
    tail_policy: TailPolicy,
) -> Result<DecodedTranscript, TranscriptError> {
    validate(&source, limits)?;
    let mut decoded = DecodedTranscript {
        schema_version: TRANSCRIPT_SCHEMA_VERSION,
        source,
        format,
        input_bytes: input.len(),
        inspected_bytes: 0,
        records: Vec::new(),
        gaps: Vec::new(),
    };
    let admitted = input.len().min(limits.max_input_bytes);
    let mut offset = 0;
    let mut line_number = 1;
    let mut message_count = 0;
    let mut duplicates = HashMap::new();
    let mut normalizer = native::Normalizer::default();

    while offset < admitted {
        let newline = input[offset..admitted]
            .iter()
            .position(|byte| *byte == b'\n');
        if newline.is_none() && admitted < input.len() {
            // A budget-cut prefix is never a complete final record, even if
            // those first bytes happen to form a valid JSON value.
            decoded.inspected_bytes = admitted;
            gap(
                &mut decoded,
                TranscriptGapKind::InputLimit,
                offset,
                input.len(),
                line_number,
                false,
            );
            return Ok(decoded);
        }
        let physical_end = newline.map_or(admitted, |index| offset + index + 1);
        decoded.inspected_bytes = physical_end;
        let mut end = newline.map_or(physical_end, |_| physical_end - 1);
        if newline.is_some() && end > offset && input[end - 1] == b'\r' {
            end -= 1;
        }
        // Blank lines consume the byte budget but no evidence slots. Check
        // them without JSON allocation even after the record budget is exact.
        if end - offset <= limits.max_record_bytes
            && std::str::from_utf8(&input[offset..end])
                .is_ok_and(|line| line.trim_start_matches('\u{feff}').trim().is_empty())
        {
            offset = physical_end;
            line_number += 1;
            continue;
        }
        if let Some(kind) = evidence_limit(&decoded, limits) {
            gap(&mut decoded, kind, offset, input.len(), line_number, false);
            return Ok(decoded);
        }
        if newline.is_none() && tail_policy == TailPolicy::StablePrefix {
            gap(
                &mut decoded,
                TranscriptGapKind::IncompleteTail,
                offset,
                physical_end,
                line_number,
                false,
            );
            return Ok(decoded);
        }
        if end - offset > limits.max_record_bytes {
            gap(
                &mut decoded,
                TranscriptGapKind::RecordSizeLimit,
                offset,
                end,
                line_number,
                false,
            );
        } else {
            let span = TranscriptSpan {
                start_byte: offset,
                end_byte: end,
                line: line_number,
            };
            if !decode_line(
                &mut decoded,
                input,
                span,
                limits,
                &mut duplicates,
                &mut message_count,
                &mut normalizer,
            ) {
                return Ok(decoded);
            }
        }
        offset = physical_end;
        line_number += 1;
    }
    if offset < input.len() {
        gap(
            &mut decoded,
            TranscriptGapKind::InputLimit,
            offset,
            input.len(),
            line_number,
            false,
        );
    }
    Ok(decoded)
}

fn validate(source: &TranscriptSource, limits: TranscriptLimits) -> Result<(), TranscriptError> {
    if limits.max_input_bytes == 0
        || limits.max_record_bytes == 0
        || limits.max_records == 0
        || i64::try_from(limits.max_records).is_err()
    {
        return Err(TranscriptError::InvalidLimits);
    }
    for (field, value) in [
        ("provider", source.provider.as_str()),
        ("source_path", source.source_path.as_str()),
        ("source_id", source.provenance.source_id.as_str()),
        ("origin_kind", source.provenance.origin_kind.as_str()),
    ] {
        if invalid_identity(value) {
            return Err(TranscriptError::InvalidSource { field });
        }
    }
    for (field, value) in [
        ("session_id", source.session_id.as_deref()),
        ("owner", source.owner.as_deref()),
        ("origin_host", source.provenance.origin_host.as_deref()),
    ] {
        if value.is_some_and(invalid_identity) {
            return Err(TranscriptError::InvalidSource { field });
        }
    }
    Ok(())
}

fn invalid_identity(value: &str) -> bool {
    value.trim().is_empty() || value.len() > MAX_IDENTITY_BYTES || value.contains('\0')
}

fn evidence_limit(
    decoded: &DecodedTranscript,
    limits: TranscriptLimits,
) -> Option<TranscriptGapKind> {
    if decoded.records.len() >= limits.max_records {
        Some(TranscriptGapKind::RecordCountLimit)
    } else if decoded.gaps.len() >= limits.max_records {
        Some(TranscriptGapKind::GapCountLimit)
    } else {
        None
    }
}

fn gap(
    decoded: &mut DecodedTranscript,
    kind: TranscriptGapKind,
    start_byte: usize,
    end_byte: usize,
    line: usize,
    recovery_limited: bool,
) {
    decoded.gaps.push(TranscriptGap {
        kind,
        span: TranscriptSpan {
            start_byte,
            end_byte,
            line,
        },
        recovery_limited,
    });
}

fn decode_line(
    decoded: &mut DecodedTranscript,
    input: &[u8],
    span: TranscriptSpan,
    limits: TranscriptLimits,
    duplicates: &mut HashMap<[u8; 32], usize>,
    message_count: &mut usize,
    normalizer: &mut native::Normalizer,
) -> bool {
    let line = match std::str::from_utf8(&input[span.start_byte..span.end_byte]) {
        Ok(line) => line,
        Err(_) => {
            gap(
                decoded,
                TranscriptGapKind::InvalidUtf8,
                span.start_byte,
                span.end_byte,
                span.line,
                false,
            );
            return true;
        }
    };
    let ordinary = line.trim_start_matches('\u{feff}');
    if ordinary.trim().is_empty() {
        return true;
    }
    let error = match serde_json::from_str::<Value>(ordinary) {
        Ok(record) => {
            let prefix = line.len() - ordinary.trim_start().len();
            let suffix = ordinary.len() - ordinary.trim_end().len();
            push_record(
                decoded,
                record,
                TranscriptSpan {
                    start_byte: span.start_byte + prefix,
                    end_byte: span.end_byte - suffix,
                    line: span.line,
                },
                duplicates,
                message_count,
                normalizer,
            );
            return true;
        }
        Err(error) => error,
    };
    let recovery = franken_agent_detection::connectors::jsonl::recover_jsonl_suffix(line);
    let kind = if error.is_eof() {
        TranscriptGapKind::TruncatedJson
    } else {
        TranscriptGapKind::MalformedJson
    };
    gap(
        decoded,
        kind,
        span.start_byte,
        span.start_byte + recovery.discarded_bytes,
        span.line,
        recovery.limited,
    );
    if recovery.records.is_empty() {
        return true;
    }
    let recovered_start = recovery.discarded_bytes;
    // FAD proves the complete suffix. Reparse its bounded immutable bytes to
    // retain exact ranges; release its values before retaining our own copies.
    drop(recovery);
    let suffix = &line[recovered_start..];
    let mut records = serde_json::Deserializer::from_str(suffix).into_iter::<Value>();
    let mut previous_end = 0;
    while let Some(parsed) = records.next() {
        let remainder = &suffix[previous_end..];
        let start = previous_end + remainder.len() - remainder.trim_start().len();
        if let Some(kind) = evidence_limit(decoded, limits) {
            gap(
                decoded,
                kind,
                span.start_byte + recovered_start + start,
                input.len(),
                span.line,
                false,
            );
            return false;
        }
        let Ok(record) = parsed else {
            // Keep evidence explicit if the shared decoder ever changes its
            // admission rules. No source text is copied into diagnostics.
            gap(
                decoded,
                TranscriptGapKind::MalformedJson,
                span.start_byte + recovered_start + start,
                span.end_byte,
                span.line,
                false,
            );
            return true;
        };
        let end = records.byte_offset();
        push_record(
            decoded,
            record,
            TranscriptSpan {
                start_byte: span.start_byte + recovered_start + start,
                end_byte: span.start_byte + recovered_start + end,
                line: span.line,
            },
            duplicates,
            message_count,
            normalizer,
        );
        previous_end = end;
    }
    true
}

fn push_record(
    decoded: &mut DecodedTranscript,
    raw: Value,
    span: TranscriptSpan,
    duplicates: &mut HashMap<[u8; 32], usize>,
    message_count: &mut usize,
    normalizer: &mut native::Normalizer,
) {
    let ordinal = decoded.records.len();
    let (native_id, parent_id) = native::identifiers(decoded.format, &raw);
    let duplicate_of = native_id.as_ref().and_then(|_| {
        let digest = {
            // Value equality ignores object insertion order. Transitive
            // preserve_order feature unification must not change duplicate
            // semantics; sort only this record-bounded temporary copy.
            let mut canonical = raw.clone();
            canonical.sort_all_objects();
            normalize_equal_json_zeroes(&mut canonical, &Value::from(0.0));
            *blake3::hash(canonical.to_string().as_bytes()).as_bytes()
        };
        let previous = duplicates.get(&digest).copied();
        // A digest is only a bounded lookup key, never proof of equality.
        let identical = previous.filter(|&index| decoded.records[index].raw == raw);
        duplicates.entry(digest).or_insert(ordinal);
        identical
    });
    let mut messages = match normalizer.project(decoded.format, &raw) {
        Ok(messages) => messages,
        Err(kind) => {
            gap(
                decoded,
                kind,
                span.start_byte,
                span.end_byte,
                span.line,
                false,
            );
            Vec::new()
        }
    };
    if message_count
        .checked_add(messages.len())
        .is_none_or(|count| i64::try_from(count).is_err())
    {
        gap(
            decoded,
            TranscriptGapKind::MessageCountLimit,
            span.start_byte,
            span.end_byte,
            span.line,
            false,
        );
        messages.clear();
    }
    for message in &mut messages {
        message.idx = *message_count as i64;
        *message_count += 1;
    }
    decoded.records.push(TranscriptRecord {
        ordinal,
        span,
        native_id,
        parent_id,
        duplicate_of,
        raw,
        messages,
    });
}

fn normalize_equal_json_zeroes(value: &mut Value, zero: &Value) {
    // Without arbitrary_precision, +0.0 and -0.0 are equal Values but have
    // different JSON spellings. Let Value equality decide this so feature
    // unification cannot collapse numbers that it instead considers distinct.
    if value == zero {
        *value = zero.clone();
        return;
    }
    match value {
        Value::Array(values) => {
            for value in values {
                normalize_equal_json_zeroes(value, zero);
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                normalize_equal_json_zeroes(value, zero);
            }
        }
        _ => {}
    }
}

fn nonempty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn normalize_message(raw: &Value) -> Result<NormalizedMessage, TranscriptGapKind> {
    if !raw.is_object() {
        return Err(TranscriptGapKind::UnsupportedRecord);
    }
    if raw
        .get("schema_version")
        .is_some_and(|version| version.as_u64() != Some(1))
    {
        return Err(TranscriptGapKind::UnsupportedVersion);
    }
    for key in ["id", "parent_id"] {
        if let Some(value) = raw.get(key)
            && !value.is_null()
            && !value.as_str().is_some_and(|id| !id.is_empty())
        {
            return Err(TranscriptGapKind::InvalidMessage);
        }
    }
    let role = raw
        .get("role")
        .and_then(Value::as_str)
        .filter(|role| !role.trim().is_empty())
        .ok_or(TranscriptGapKind::InvalidMessage)?;
    let content = raw
        .get("content")
        .ok_or(TranscriptGapKind::InvalidMessage)?;
    if !supported_content(content) {
        return Err(TranscriptGapKind::UnsupportedContent);
    }
    let author = match raw.get("author") {
        None | Some(Value::Null) => None,
        Some(Value::String(author)) => Some(author.clone()),
        Some(_) => return Err(TranscriptGapKind::InvalidMessage),
    };
    let created_at = match raw.get("timestamp") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_timestamp(value).ok_or(TranscriptGapKind::InvalidMessage)?),
    };
    Ok(NormalizedMessage {
        idx: 0,
        role: normalize_role(role),
        author,
        created_at,
        content: flatten_content(content),
        extra: raw.clone(),
        snippets: Vec::new(),
        invocations: franken_agent_detection::extract_invocations_from_content_blocks(content),
    })
}

/// Keep unknown content as raw evidence rather than report a complete text
/// projection after silently dropping a new block shape.
fn supported_content(content: &Value) -> bool {
    content.is_string()
        || content
            .as_array()
            .is_some_and(|blocks| blocks.iter().all(supported_content_block))
}

fn supported_content_block(block: &Value) -> bool {
    block.is_string()
        || match block.get("type").and_then(Value::as_str) {
            None | Some("text" | "input_text" | "output_text") => {
                block.get("text").is_some_and(Value::is_string)
            }
            Some("tool_use") => block.get("name").is_some_and(Value::is_string),
            _ => false,
        }
}

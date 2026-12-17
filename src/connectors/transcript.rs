//! Caller-owned JSONL decoding without discovery, storage or background work.
//!
//! Labels are opaque and never opened. The caller supplies bytes (either
//! one-shot via [`decode_jsonl`] / [`decode_jsonl_with_version`] /
//! [`decode_jsonl_segments`] or chunked via [`TranscriptDecoder`]) and
//! ownership; embedded source fields cannot override that authority. Records
//! retain deterministic stable IDs, exact original source byte spans, physical
//! order and repeated IDs. Damage, version drift and unsupported projections
//! emit explicit typed gaps. This is an evidence boundary, not a sharing
//! export: raw and normalized output can contain credentials. Apply sharing
//! policy before publishing it.

use std::collections::HashMap;
use std::ops::RangeInclusive;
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
const RECORD_ID_DOMAIN: &[u8] = b"cass.transcript.record.v1\0";
const DUPLICATE_KEY_DOMAIN: &[u8] = b"cass.transcript.dup.v1\0";

/// Explicit wire format. No provider/format is guessed from a source label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

impl TranscriptFormat {
    /// Stable canonical snake_case wire label for this format.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MessagesV1 => "messages_v1",
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
            Self::PiAgent => "pi_agent",
            Self::Omp => "omp",
        }
    }

    /// Parse an explicit wire format label (`snake_case` or `kebab-case`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "messages_v1" | "messages-v1" => Some(Self::MessagesV1),
            "claude_code" | "claude-code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "pi_agent" | "pi-agent" => Some(Self::PiAgent),
            "omp" => Some(Self::Omp),
            _ => None,
        }
    }

    /// Canonical default provider slug matching this format.
    #[must_use]
    pub const fn default_provider(self) -> &'static str {
        self.as_str()
    }

    /// Inclusive range of provider-native format versions supported by this wire
    /// adapter when an explicit `provider_version` is supplied.
    #[must_use]
    pub const fn supported_provider_versions(self) -> RangeInclusive<u32> {
        match self {
            Self::MessagesV1 | Self::ClaudeCode | Self::Codex => 1..=1,
            Self::PiAgent | Self::Omp => 1..=3,
        }
    }

    /// Return whether `version` is a supported provider-native format version.
    #[must_use]
    pub fn supports_provider_version(self, version: u32) -> bool {
        self.supported_provider_versions().contains(&version)
    }
}

/// Explicit caller-supplied boundary schema and optional provider format version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptFormatVersion {
    /// Boundary wire schema version (currently only `TRANSCRIPT_SCHEMA_VERSION == 1`).
    pub schema_version: u32,
    /// Optional provider-native format version (for example, Pi/OMP session
    /// versions `1..=3`). Unsupported versions are refused cleanly before
    /// consuming input bytes.
    pub provider_version: Option<u32>,
}

impl Default for TranscriptFormatVersion {
    fn default() -> Self {
        Self::v1()
    }
}

impl TranscriptFormatVersion {
    /// Default v1 boundary contract with format-default provider version handling.
    #[must_use]
    pub const fn v1() -> Self {
        Self {
            schema_version: TRANSCRIPT_SCHEMA_VERSION,
            provider_version: None,
        }
    }

    /// v1 boundary contract with an explicit provider-native format version.
    #[must_use]
    pub const fn with_provider_version(provider_version: u32) -> Self {
        Self {
            schema_version: TRANSCRIPT_SCHEMA_VERSION,
            provider_version: Some(provider_version),
        }
    }
}

/// Identity supplied by the caller, preserved exactly rather than canonicalized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptSource {
    pub provider: String,
    /// Opaque path or URI. It need not exist or name a local filesystem.
    pub source_path: String,
    pub session_id: Option<String>,
    /// Caller-defined owner/account/principal label, independent of record metadata.
    pub owner: Option<String>,
    pub provenance: ConversationPacketProvenance,
}

/// Nonzero input/physical-line byte limits, checked before JSON allocation.
///
/// At most `max_records` decoded records and `max_records` ordinary gaps are
/// kept, plus one terminal limit gap. The same ceiling bounds malformed-line
/// floods. In chunked streaming mode, the pending incomplete-line buffer is
/// strictly capped at [`TranscriptLimits::max_chunk_buffer_bytes`]. These bound
/// parser input and evidence count, not process RSS or downstream consumers.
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

impl TranscriptLimits {
    /// Maximum pending line bytes retained by [`TranscriptDecoder`] while
    /// framing an incomplete physical line across chunk boundaries (one extra
    /// byte allows a `\r` preceding `\n` on a line of exact `max_record_bytes`).
    #[must_use]
    pub const fn max_chunk_buffer_bytes(&self) -> usize {
        self.max_record_bytes.saturating_add(1)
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

/// How a provider/format transition entered the normalized stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptTransitionKind {
    /// Caller explicitly switched provider/format between supplied segments.
    CallerSegment,
    /// Explicit inline `{"type":"provider_transition",...}` control record.
    InlineRecord,
}

/// Auditable provider/format transition recorded with exact source position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptTransition {
    pub kind: TranscriptTransitionKind,
    /// Byte offset in the original stream where the transition takes effect.
    pub byte_offset: usize,
    /// One-based physical line number where the transition occurred.
    pub line: usize,
    /// Zero-based record ordinal for [`TranscriptTransitionKind::InlineRecord`],
    /// or `None` for out-of-band [`TranscriptTransitionKind::CallerSegment`].
    pub record_ordinal: Option<usize>,
    pub from_provider: String,
    pub from_format: TranscriptFormat,
    pub to_provider: String,
    pub to_format: TranscriptFormat,
    pub provider_version: Option<u32>,
}

/// A caller-supplied contiguous transcript segment for multi-provider one-shot
/// decoding via [`decode_jsonl_segments`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptSegment<'a> {
    pub provider: &'a str,
    pub format: TranscriptFormat,
    pub version: Option<TranscriptFormatVersion>,
    pub bytes: &'a [u8],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptRecord {
    /// Deterministic, caller-ownership-bound stable record identifier (`tr_<64-hex>`).
    /// Identical across one-shot and arbitrary chunked decoding of the same bytes.
    pub record_id: String,
    /// Zero-based physical record order, including non-message records.
    pub ordinal: usize,
    /// Exact JSON range excluding surrounding whitespace, BOM and CR/LF.
    pub span: TranscriptSpan,
    /// Active wire format used to decode and project this record.
    pub format: TranscriptFormat,
    /// Active provider label for the segment that produced this record.
    pub provider: String,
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
    pub format_version: TranscriptFormatVersion,
    pub source: TranscriptSource,
    pub format: TranscriptFormat,
    pub input_bytes: usize,
    /// High-water position of inspected bytes, including framing/recovery.
    /// Never exceeds the admitted input byte cap.
    pub inspected_bytes: usize,
    pub transitions: Vec<TranscriptTransition>,
    pub records: Vec<TranscriptRecord>,
    pub gaps: Vec<TranscriptGap>,
}

#[derive(Debug, thiserror::Error)]
pub enum TranscriptError {
    #[error("transcript limits must be nonzero and max_records must fit signed message indices")]
    InvalidLimits,
    #[error("invalid transcript source identity field: {field}")]
    InvalidSource { field: &'static str },
    #[error(
        "unsupported transcript version for format {format:?}: schema_version={schema_version}, provider_version={provider_version:?}"
    )]
    UnsupportedVersion {
        format: TranscriptFormat,
        schema_version: u32,
        provider_version: Option<u32>,
    },
    #[error("transcript segment list must not be empty")]
    EmptySegments,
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
                            "record_id": record.record_id,
                            "message_index": message.idx,
                            "record_ordinal": record.ordinal,
                            "message_in_record": within_record,
                            "format": record.format,
                            "provider": record.provider,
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
                    "format_version": self.format_version,
                    "format": self.format,
                    "source": self.source,
                    "input_bytes": self.input_bytes,
                    "inspected_bytes": self.inspected_bytes,
                    "complete": self.is_complete(),
                    "transitions": self.transitions,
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

/// Bounded streaming/chunked JSONL transcript decoder without discovery,
/// filesystem reads, archive access, indexing, or background threads.
///
/// Feeding a transcript in arbitrary chunk sizes — including 1-byte chunks that
/// split multi-byte UTF-8 sequences, `\r\n` pairs, JSON records, malformed
/// lines, or inline `provider_transition` frames — produces byte-for-byte
/// identical [`DecodedTranscript`] output (record IDs, exact original source
/// spans, ordering, ownership, transitions, and gaps) to one-shot decoding.
pub struct TranscriptDecoder {
    decoded: DecodedTranscript,
    limits: TranscriptLimits,
    tail_policy: TailPolicy,
    active_format: TranscriptFormat,
    active_provider: String,
    total_input_bytes: usize,
    admitted_bytes: usize,
    line_start_byte: usize,
    line_number: usize,
    line_buf: Vec<u8>,
    line_raw_len: usize,
    line_oversized: bool,
    line_last_byte: Option<u8>,
    message_count: usize,
    duplicates: HashMap<[u8; 32], usize>,
    normalizer: native::Normalizer,
    halted: bool,
    pending_terminal_gap: Option<(TranscriptGapKind, usize, usize)>,
}

impl TranscriptDecoder {
    /// Create a bounded streaming decoder using the default v1 boundary contract.
    pub fn new(
        source: TranscriptSource,
        format: TranscriptFormat,
        limits: TranscriptLimits,
        tail_policy: TailPolicy,
    ) -> Result<Self, TranscriptError> {
        Self::new_with_version(
            source,
            format,
            TranscriptFormatVersion::v1(),
            limits,
            tail_policy,
        )
    }

    /// Create a bounded streaming decoder with an explicit schema/provider version.
    pub fn new_with_version(
        source: TranscriptSource,
        format: TranscriptFormat,
        version: TranscriptFormatVersion,
        limits: TranscriptLimits,
        tail_policy: TailPolicy,
    ) -> Result<Self, TranscriptError> {
        validate(&source, limits)?;
        validate_version(format, version)?;
        let active_provider = source.provider.clone();
        Ok(Self {
            decoded: DecodedTranscript {
                schema_version: TRANSCRIPT_SCHEMA_VERSION,
                format_version: version,
                source,
                format,
                input_bytes: 0,
                inspected_bytes: 0,
                transitions: Vec::new(),
                records: Vec::new(),
                gaps: Vec::new(),
            },
            limits,
            tail_policy,
            active_format: format,
            active_provider,
            total_input_bytes: 0,
            admitted_bytes: 0,
            line_start_byte: 0,
            line_number: 1,
            line_buf: Vec::new(),
            line_raw_len: 0,
            line_oversized: false,
            line_last_byte: None,
            message_count: 0,
            duplicates: HashMap::new(),
            normalizer: native::Normalizer::default(),
            halted: false,
            pending_terminal_gap: None,
        })
    }

    /// Currently active wire format for subsequent records.
    #[must_use]
    pub fn active_format(&self) -> TranscriptFormat {
        self.active_format
    }

    /// Currently active provider label for subsequent records.
    #[must_use]
    pub fn active_provider(&self) -> &str {
        &self.active_provider
    }

    /// Total caller-supplied bytes observed across all [`Self::feed`] calls.
    #[must_use]
    pub fn total_input_bytes(&self) -> usize {
        self.total_input_bytes
    }

    /// High-water byte position inspected so far (never exceeds `max_input_bytes`).
    #[must_use]
    pub fn inspected_bytes(&self) -> usize {
        self.decoded.inspected_bytes
    }

    /// Current byte length of the bounded pending-line buffer.
    /// Always satisfies `pending_buffer_bytes() <= limits.max_chunk_buffer_bytes()`.
    #[must_use]
    pub fn pending_buffer_bytes(&self) -> usize {
        self.line_buf.len()
    }

    /// Whether the decoder has reached a terminal input/record/gap budget ceiling.
    #[must_use]
    pub fn is_halted(&self) -> bool {
        self.halted
    }

    /// Number of decoded records retained so far.
    #[must_use]
    pub fn record_count(&self) -> usize {
        self.decoded.records.len()
    }

    /// Number of concrete non-terminal gaps recorded so far.
    #[must_use]
    pub fn gap_count(&self) -> usize {
        self.decoded.gaps.len()
    }

    /// Feed an arbitrary chunk of transcript bytes into the decoder.
    ///
    /// Multi-byte UTF-8 sequences, `\r\n` endings, JSON records, malformed
    /// lines, and inline `provider_transition` control records may be split
    /// across any chunk boundary without affecting decoded records or source
    /// byte spans.
    pub fn feed(&mut self, chunk: &[u8]) {
        self.total_input_bytes = self.total_input_bytes.saturating_add(chunk.len());
        if chunk.is_empty() || self.halted {
            return;
        }
        let remaining_budget = self
            .limits
            .max_input_bytes
            .saturating_sub(self.admitted_bytes);
        let to_admit = chunk.len().min(remaining_budget);
        let exceeded_input_limit = chunk.len() > remaining_budget;

        let admitted_slice = &chunk[..to_admit];
        let mut pos = 0;
        while pos < admitted_slice.len() {
            if let Some(rel_nl) = admitted_slice[pos..].iter().position(|byte| *byte == b'\n') {
                let line_part = &admitted_slice[pos..pos + rel_nl];
                self.append_line_bytes(line_part);
                self.admitted_bytes += rel_nl + 1;
                pos += rel_nl + 1;
                self.process_complete_line(true);
                if self.halted {
                    return;
                }
            } else {
                let tail = &admitted_slice[pos..];
                self.append_line_bytes(tail);
                self.admitted_bytes += tail.len();
                break;
            }
        }

        if !self.halted && exceeded_input_limit {
            self.halted = true;
            if self.line_raw_len > 0 {
                // A budget-cut prefix is never a complete final record, even if
                // those first bytes happen to form a valid JSON value.
                self.decoded.inspected_bytes = self.admitted_bytes;
                self.line_buf.clear();
                self.line_raw_len = 0;
                self.line_oversized = false;
                self.line_last_byte = None;
            }
            self.pending_terminal_gap = Some((
                TranscriptGapKind::InputLimit,
                self.line_start_byte,
                self.line_number,
            ));
        }
    }

    /// Explicitly transition the active provider and wire format between
    /// caller-supplied stream segments.
    ///
    /// Any unterminated physical line buffered from the previous segment is
    /// flushed first under the previous provider/format so bytes never bleed
    /// across providers, while cumulative byte offsets and line numbers remain
    /// continuous across the combined stream.
    pub fn transition_provider(
        &mut self,
        provider: impl Into<String>,
        format: TranscriptFormat,
        version: Option<TranscriptFormatVersion>,
    ) -> Result<(), TranscriptError> {
        let provider = provider.into();
        if invalid_identity(&provider) {
            return Err(TranscriptError::InvalidSource { field: "provider" });
        }
        let resolved_version = version.unwrap_or_default();
        validate_version(format, resolved_version)?;

        if self.halted {
            return Ok(());
        }
        if self.line_raw_len > 0 {
            self.process_complete_line(false);
            if self.halted {
                return Ok(());
            }
        }
        let from_provider = std::mem::replace(&mut self.active_provider, provider);
        let from_format = std::mem::replace(&mut self.active_format, format);
        self.normalizer.reset_fences();
        self.decoded.transitions.push(TranscriptTransition {
            kind: TranscriptTransitionKind::CallerSegment,
            byte_offset: self.line_start_byte,
            line: self.line_number,
            record_ordinal: None,
            from_provider,
            from_format,
            to_provider: self.active_provider.clone(),
            to_format: self.active_format,
            provider_version: resolved_version.provider_version,
        });
        Ok(())
    }

    /// Finalize the stream, applying [`TailPolicy`] to any trailing unterminated
    /// bytes and materializing any deferred terminal budget gap with the exact
    /// total input byte length.
    #[must_use]
    pub fn finish(mut self) -> DecodedTranscript {
        if !self.halted && self.line_raw_len > 0 {
            self.process_complete_line(false);
        }
        if let Some((kind, start_byte, line)) = self.pending_terminal_gap.take() {
            gap(
                &mut self.decoded,
                kind,
                start_byte,
                self.total_input_bytes,
                line,
                false,
            );
        }
        self.decoded.input_bytes = self.total_input_bytes;
        self.decoded
    }

    fn append_line_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.line_last_byte = bytes.last().copied();
        self.line_raw_len = self.line_raw_len.saturating_add(bytes.len());
        if self.line_oversized {
            return;
        }
        if self.line_raw_len > self.limits.max_chunk_buffer_bytes() {
            self.line_oversized = true;
            self.line_buf.clear();
            self.line_buf.shrink_to_fit();
            return;
        }
        self.line_buf.extend_from_slice(bytes);
    }

    fn process_complete_line(&mut self, has_newline: bool) {
        let line_start = self.line_start_byte;
        let line_number = self.line_number;
        let raw_len = self.line_raw_len;
        let oversized = self.line_oversized;
        let last_byte = self.line_last_byte;
        let mut line_bytes = std::mem::take(&mut self.line_buf);

        let physical_end = line_start + raw_len + usize::from(has_newline);
        let mut end = line_start + raw_len;
        if has_newline && raw_len > 0 && last_byte == Some(b'\r') {
            end -= 1;
            if !oversized {
                line_bytes.pop();
            }
        }

        // Advance physical cursor before returning or halting so inspected_bytes
        // and line coordinates always reflect the framed physical line.
        self.decoded.inspected_bytes = physical_end;
        self.line_start_byte = physical_end;
        self.line_number = line_number + 1;
        self.line_raw_len = 0;
        self.line_oversized = false;
        self.line_last_byte = None;

        let effective_len = end - line_start;
        // Blank lines consume the byte budget but no evidence slots. Check
        // them without JSON allocation even after the record budget is exact.
        if !oversized
            && effective_len <= self.limits.max_record_bytes
            && std::str::from_utf8(&line_bytes)
                .is_ok_and(|line| line.trim_start_matches('\u{feff}').trim().is_empty())
        {
            return;
        }
        if let Some(kind) = evidence_limit(&self.decoded, self.limits) {
            self.halted = true;
            self.pending_terminal_gap = Some((kind, line_start, line_number));
            return;
        }
        if !has_newline && self.tail_policy == TailPolicy::StablePrefix {
            gap(
                &mut self.decoded,
                TranscriptGapKind::IncompleteTail,
                line_start,
                physical_end,
                line_number,
                false,
            );
            return;
        }
        if oversized || effective_len > self.limits.max_record_bytes {
            gap(
                &mut self.decoded,
                TranscriptGapKind::RecordSizeLimit,
                line_start,
                end,
                line_number,
                false,
            );
            return;
        }

        let span = TranscriptSpan {
            start_byte: line_start,
            end_byte: end,
            line: line_number,
        };
        if let Some((kind, gap_start)) = self.decode_line(&line_bytes, span) {
            self.halted = true;
            self.pending_terminal_gap = Some((kind, gap_start, line_number));
        }
    }

    fn decode_line(
        &mut self,
        line_bytes: &[u8],
        span: TranscriptSpan,
    ) -> Option<(TranscriptGapKind, usize)> {
        let line = match std::str::from_utf8(line_bytes) {
            Ok(line) => line,
            Err(_) => {
                gap(
                    &mut self.decoded,
                    TranscriptGapKind::InvalidUtf8,
                    span.start_byte,
                    span.end_byte,
                    span.line,
                    false,
                );
                return None;
            }
        };
        let ordinary = line.trim_start_matches('\u{feff}');
        if ordinary.trim().is_empty() {
            return None;
        }
        let error = match serde_json::from_str::<Value>(ordinary) {
            Ok(record) => {
                let prefix = line.len() - ordinary.trim_start().len();
                let suffix = ordinary.len() - ordinary.trim_end().len();
                self.push_record(
                    record,
                    TranscriptSpan {
                        start_byte: span.start_byte + prefix,
                        end_byte: span.end_byte - suffix,
                        line: span.line,
                    },
                );
                return None;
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
            &mut self.decoded,
            kind,
            span.start_byte,
            span.start_byte + recovery.discarded_bytes,
            span.line,
            recovery.limited,
        );
        if recovery.records.is_empty() {
            return None;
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
            if let Some(limit_kind) = evidence_limit(&self.decoded, self.limits) {
                return Some((limit_kind, span.start_byte + recovered_start + start));
            }
            let Ok(record) = parsed else {
                // Keep evidence explicit if the shared decoder ever changes its
                // admission rules. No source text is copied into diagnostics.
                gap(
                    &mut self.decoded,
                    TranscriptGapKind::MalformedJson,
                    span.start_byte + recovered_start + start,
                    span.end_byte,
                    span.line,
                    false,
                );
                return None;
            };
            let end = records.byte_offset();
            self.push_record(
                record,
                TranscriptSpan {
                    start_byte: span.start_byte + recovered_start + start,
                    end_byte: span.start_byte + recovered_start + end,
                    line: span.line,
                },
            );
            previous_end = end;
        }
        None
    }

    fn push_record(&mut self, raw: Value, span: TranscriptSpan) {
        let ordinal = self.decoded.records.len();
        let (record_format, record_provider, native_id, parent_id, mut messages) =
            match self.normalizer.inspect_transition(&raw) {
                native::TransitionDecision::NotTransition => {
                    let format = self.active_format;
                    let provider = self.active_provider.clone();
                    let (native_id, parent_id) = native::identifiers(format, &raw);
                    let messages = match self.normalizer.project(format, &raw) {
                        Ok(messages) => messages,
                        Err(kind) => {
                            gap(
                                &mut self.decoded,
                                kind,
                                span.start_byte,
                                span.end_byte,
                                span.line,
                                false,
                            );
                            Vec::new()
                        }
                    };
                    (format, provider, native_id, parent_id, messages)
                }
                native::TransitionDecision::Switch {
                    provider,
                    format,
                    provider_version,
                } => {
                    let from_provider = std::mem::replace(&mut self.active_provider, provider);
                    let from_format = std::mem::replace(&mut self.active_format, format);
                    let native_id = nonempty_string(raw.get("id"));
                    let parent_id = nonempty_string(raw.get("parent_id"));
                    self.decoded.transitions.push(TranscriptTransition {
                        kind: TranscriptTransitionKind::InlineRecord,
                        byte_offset: span.start_byte,
                        line: span.line,
                        record_ordinal: Some(ordinal),
                        from_provider,
                        from_format,
                        to_provider: self.active_provider.clone(),
                        to_format: self.active_format,
                        provider_version,
                    });
                    (
                        self.active_format,
                        self.active_provider.clone(),
                        native_id,
                        parent_id,
                        Vec::new(),
                    )
                }
                native::TransitionDecision::Refused(kind) => {
                    let format = self.active_format;
                    let provider = self.active_provider.clone();
                    let native_id = nonempty_string(raw.get("id"));
                    let parent_id = nonempty_string(raw.get("parent_id"));
                    gap(
                        &mut self.decoded,
                        kind,
                        span.start_byte,
                        span.end_byte,
                        span.line,
                        false,
                    );
                    (format, provider, native_id, parent_id, Vec::new())
                }
            };

        let canonical_json = canonicalize_json_bytes(&raw);
        let record_id = compute_stable_record_id(
            &self.decoded.source,
            record_format,
            &record_provider,
            ordinal,
            span,
            native_id.as_deref(),
            &canonical_json,
        );

        let duplicate_of = native_id.as_ref().and_then(|_| {
            let digest = compute_duplicate_key(record_format, &record_provider, &canonical_json);
            let previous = self.duplicates.get(&digest).copied();
            // A digest is only a bounded lookup key, never proof of equality.
            let identical = previous.filter(|&index| {
                let prev = &self.decoded.records[index];
                prev.format == record_format && prev.provider == record_provider && prev.raw == raw
            });
            self.duplicates.entry(digest).or_insert(ordinal);
            identical
        });

        if self
            .message_count
            .checked_add(messages.len())
            .is_none_or(|count| i64::try_from(count).is_err())
        {
            gap(
                &mut self.decoded,
                TranscriptGapKind::MessageCountLimit,
                span.start_byte,
                span.end_byte,
                span.line,
                false,
            );
            messages.clear();
        }
        for message in &mut messages {
            message.idx = self.message_count as i64;
            self.message_count += 1;
        }
        self.decoded.records.push(TranscriptRecord {
            record_id,
            ordinal,
            span,
            format: record_format,
            provider: record_provider,
            native_id,
            parent_id,
            duplicate_of,
            raw,
            messages,
        });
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
    let mut decoder = TranscriptDecoder::new(source, format, limits, tail_policy)?;
    decoder.feed(input);
    Ok(decoder.finish())
}

/// Decode supplied bytes with an explicit caller-selected schema/provider version.
pub fn decode_jsonl_with_version(
    source: TranscriptSource,
    format: TranscriptFormat,
    version: TranscriptFormatVersion,
    input: &[u8],
    limits: TranscriptLimits,
    tail_policy: TailPolicy,
) -> Result<DecodedTranscript, TranscriptError> {
    let mut decoder =
        TranscriptDecoder::new_with_version(source, format, version, limits, tail_policy)?;
    decoder.feed(input);
    Ok(decoder.finish())
}

/// Decode one or more caller-supplied segments that transition across providers
/// or wire formats while maintaining continuous source byte offsets and line
/// numbers across the combined input.
pub fn decode_jsonl_segments(
    source: TranscriptSource,
    segments: &[TranscriptSegment<'_>],
    limits: TranscriptLimits,
    tail_policy: TailPolicy,
) -> Result<DecodedTranscript, TranscriptError> {
    let Some((first, rest)) = segments.split_first() else {
        return Err(TranscriptError::EmptySegments);
    };
    if invalid_identity(first.provider) {
        return Err(TranscriptError::InvalidSource { field: "provider" });
    }
    let first_version = first.version.unwrap_or_default();
    let mut decoder = TranscriptDecoder::new_with_version(
        source,
        first.format,
        first_version,
        limits,
        tail_policy,
    )?;
    if first.provider != decoder.active_provider() {
        decoder.transition_provider(first.provider, first.format, Some(first_version))?;
    }
    decoder.feed(first.bytes);
    for segment in rest {
        decoder.transition_provider(segment.provider, segment.format, segment.version)?;
        decoder.feed(segment.bytes);
    }
    Ok(decoder.finish())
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

fn validate_version(
    format: TranscriptFormat,
    version: TranscriptFormatVersion,
) -> Result<(), TranscriptError> {
    if version.schema_version != TRANSCRIPT_SCHEMA_VERSION {
        return Err(TranscriptError::UnsupportedVersion {
            format,
            schema_version: version.schema_version,
            provider_version: version.provider_version,
        });
    }
    if let Some(provider_version) = version.provider_version
        && !format.supports_provider_version(provider_version)
    {
        return Err(TranscriptError::UnsupportedVersion {
            format,
            schema_version: version.schema_version,
            provider_version: Some(provider_version),
        });
    }
    Ok(())
}

pub(super) fn invalid_identity(value: &str) -> bool {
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

fn canonicalize_json_bytes(raw: &Value) -> Vec<u8> {
    // Value equality ignores object insertion order. Transitive preserve_order
    // feature unification must not change duplicate or record-ID semantics;
    // sort only this record-bounded temporary copy.
    let mut canonical = raw.clone();
    canonical.sort_all_objects();
    normalize_equal_json_zeroes(&mut canonical, &Value::from(0.0));
    canonical.to_string().into_bytes()
}

fn hash_len_prefixed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn hash_opt_str(hasher: &mut blake3::Hasher, value: Option<&str>) {
    match value {
        Some(text) => {
            hasher.update(&[1]);
            hash_len_prefixed(hasher, text.as_bytes());
        }
        None => {
            hasher.update(&[0]);
        }
    }
}

fn compute_stable_record_id(
    source: &TranscriptSource,
    format: TranscriptFormat,
    provider: &str,
    ordinal: usize,
    span: TranscriptSpan,
    native_id: Option<&str>,
    canonical_json: &[u8],
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(RECORD_ID_DOMAIN);
    hash_len_prefixed(&mut hasher, source.provenance.source_id.as_bytes());
    hash_len_prefixed(&mut hasher, source.provenance.origin_kind.as_bytes());
    hash_opt_str(&mut hasher, source.provenance.origin_host.as_deref());
    hash_opt_str(&mut hasher, source.owner.as_deref());
    hash_len_prefixed(&mut hasher, source.source_path.as_bytes());
    hash_opt_str(&mut hasher, source.session_id.as_deref());
    hash_len_prefixed(&mut hasher, format.as_str().as_bytes());
    hash_len_prefixed(&mut hasher, provider.as_bytes());
    hasher.update(&(ordinal as u64).to_le_bytes());
    hasher.update(&(span.start_byte as u64).to_le_bytes());
    hasher.update(&(span.end_byte as u64).to_le_bytes());
    hasher.update(&(span.line as u64).to_le_bytes());
    hash_opt_str(&mut hasher, native_id);
    hash_len_prefixed(&mut hasher, canonical_json);
    format!("tr_{}", hasher.finalize().to_hex())
}

fn compute_duplicate_key(
    format: TranscriptFormat,
    provider: &str,
    canonical_json: &[u8],
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(DUPLICATE_KEY_DOMAIN);
    hash_len_prefixed(&mut hasher, format.as_str().as_bytes());
    hash_len_prefixed(&mut hasher, provider.as_bytes());
    hash_len_prefixed(&mut hasher, canonical_json);
    *hasher.finalize().as_bytes()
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

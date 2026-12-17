# Normalize supplied transcripts

`coding_agent_search::transcript` (also re-exported at
`coding_agent_search::connectors::transcript`) exposes a versioned library
boundary for callers that already possess transcript bytes. One-shot decoding
(`decode_jsonl`, `decode_jsonl_with_version`, `decode_jsonl_segments`) and
chunked streaming decoding (`TranscriptDecoder::new` / `new_with_version`,
`feed`, `transition_provider`, `finish`) take an explicit format, source and
principal identity, version, resource limits and tail policy. They perform no
discovery, filesystem reads, database access, model loading, indexing, or
daemon startup. A filesystem-looking `source_path` is an opaque provenance
label; it does not need to exist.

This implements the supplied-input portion of the UCR-32 consumer contract
tracked by `coding_agent_session_search-fos-ucr-32-1my`. It does not assert that
the caller supplied an entire native session or reconstruct a provider's active
branch. Input order remains authoritative.

## Inputs and outputs

`TranscriptSource` carries the provider label, source path, optional session ID
and owner, and the existing `ConversationPacketProvenance`. Embedded transcript
fields cannot replace this caller-owned identity. Message authors remain
separate from the source owner, so multi-participant transcripts retain both.

`DecodedTranscript` contains the output schema version, caller-selected format
version, unchanged source identity, input and inspection lengths, recorded
provider/format transitions, positioned records and explicit gaps. Each parsed
record carries a deterministic ownership-bound stable `record_id`
(`tr_<64-hex BLAKE3>`), its active `format` and `provider`, raw JSON, native
and parent IDs, a zero-based record ordinal, and zero or more normalized
messages. Byte ranges are half-open offsets into the original UTF-8 input,
excluding the JSON record's surrounding whitespace and line terminator.
Physical lines are one-based. Message indices follow input order, including
when timestamps are out of order. Chunked decoding via `TranscriptDecoder`
produces byte-for-byte identical record IDs, source byte spans, transitions,
messages and gaps to one-shot decoding across arbitrary chunk boundaries
(including split multi-byte UTF-8 sequences, `\r\n` boundaries, malformed
lines, and provider transitions), while capping the pending incomplete-line
buffer to `TranscriptLimits::max_chunk_buffer_bytes()`.

Exact repeated parsed records with a native ID are annotated with
`duplicate_of`; every occurrence remains in the output. Changed content or
authors with a reused ID are separate records. Duplicate state is scoped to one
decode call, so one principal cannot suppress another principal's evidence.

Malformed bytes, unsupported records or schema versions, and exhausted budgets
produce typed gaps with their source ranges. Parser diagnostics do not echo
input text. Recoverable later records remain available. Parsed but unsupported
records retain their raw JSON even when they produce no normalized messages.
`is_complete()` means that supplied records were projected or recognized with
no gaps. It is not a claim that the original provider session is complete or
that every raw field has a message projection. `inspected_bytes` is the
high-water byte position reached by framing and recovery, not the length of a
fully normalized prefix.

The default limits admit at most 16 MiB of input, 1 MiB per physical record and
100,000 records. Limits also bound diagnostic growth. These are input and
evidence budgets, not a process memory limit; retained raw JSON, normalized
messages and packet conversion require additional memory. Invalid source
identity or zero limits return a configuration error before decoding.

## Formats and tail policy

`MessagesV1` is an explicit interchange format. Each line contains an object
with a nonempty `role` and supported `content`; `id`, `parent_id`, `author`,
`timestamp` and `schema_version` are optional. An omitted `schema_version`
means the explicitly selected version 1. An unsupported version is refused
at that record rather than interpreted as version 1.

Canonical content can be a string or an array of strings, text blocks with a
string `text` field (`text`, `input_text`, `output_text`, or an omitted type),
and `tool_use` blocks with a string tool name. Other content shapes retain raw
evidence and refuse the record's whole normalized projection with an
`unsupported_content` gap. This avoids presenting a silently partial message
as complete.

```json
{"schema_version":1,"id":"m1","role":"user","author":"alice","content":"Find the regression"}
{"schema_version":1,"id":"m2","parent_id":"m1","role":"assistant","author":"worker-2","content":"Checking the call path"}
```

Native format selection is explicit: `ClaudeCode`, `Codex`, `PiAgent` and
`Omp`. Their provider envelopes, metadata and branch/control records remain
visible in raw records. Unknown shapes produce gaps. A software release label
is not treated as a wire-schema version. An explicit `schema_version` must be the numeric value 1 in every format;
omission uses the explicitly selected format. Callers can also pass an explicit
`TranscriptFormatVersion` (`schema_version` + optional `provider_version`,
validated before consuming bytes). Pi-family session `version` values 1 through
3 are checked separately; unsupported headers fence subsequent records until a
supported header or valid provider transition is admitted. Mid-stream provider
transitions are supported both explicitly via
`TranscriptDecoder::transition_provider` / `decode_jsonl_segments` and inline
via `{"schema_version":1,"type":"provider_transition","format":"...","provider":"..."}`
control records (with unsupported transition formats/versions fenced explicitly
as gaps). Native format support does not add live-store discovery.

Claude thinking blocks retain their text and raw signatures. Claude text and
tool-result blocks retain their relative order. Codex tool output uses the
same projection code as live indexing with its indexing-only output cap
disabled: the caller's transcript byte budget governs this API instead.

Choose `TailPolicy::StablePrefix` while a producer may still be appending: the
final physical line without a newline remains an `incomplete_tail` gap, even
if its current bytes form valid JSON. `CompleteSnapshot` accepts a complete
final JSON record without a newline and reports an unfinished value as a
truncated gap. Neither policy admits a record cut by an input byte budget.

## Existing packet integration

Call `decoded.messages()` to consume normalized messages in source order, or
`decoded.conversation_packet()` to obtain the same versioned
`ConversationPacket` representation used by indexing. Packet metadata retains
the caller source, gap list, completion state and message-to-record byte
coordinates. Packet identity and provenance come from the caller; no archive
database IDs, workspace or title are inferred. The packet is a message
projection: recognized metadata/control records, including Pi/OMP system
prompt and tool-declaration records, stay raw-only in `DecodedTranscript` and
do not become packet messages. Keep the positioned record view when those
records are needed as evidence.

The output intentionally preserves private transcript content, including raw
fields. Normalization is not a redacted sharing export. Apply the existing
sharing/export policy before publishing any resulting transcript or packet.

## Stdin consumer

The example program reads only stdin and bounds the read before JSON parsing:

```sh
cargo run --locked --example normalize_transcript -- \
  --format messages-v1 --provider my_agent \
  --source-id host-a --source-path memory://tenant-a/session-7 \
  --session-id session-7 --owner tenant-a --stable-prefix < supplied.jsonl
```

Use `--format claude-code`, `codex`, `pi-agent` or `omp` for native JSONL.
Pass `--chunk-size <BYTES>` to stream stdin through `TranscriptDecoder` in
fixed-size chunks, `--provider-version <N>` to validate a caller-supplied
provider version, and `--packet` to emit the shared packet instead of the
positioned record view.
The reader rejects input beyond `--max-input-bytes` before printing output.
Other recoverable refusals appear in the structured gap list, including when
the process exits successfully. Consumers must check that list or packet
metadata before treating the projection as complete.

## Replayable consumer checks

`tests/transcript_boundary.rs`, `tests/transcript_native.rs`, and
`tests/transcript_ucr32_acceptance.rs` exercise the public Rust API with
synthetic multi-principal transcripts, duplicates, malformed input, version
changes, one-shot vs chunked decoding across split UTF-8 characters and
provider transitions, tail policies, bounded memory ceilings, and packet
conversion. The separate executable check invokes the real example, compares
independent expected projections, verifies an actual input-limit refusal,
checks one-shot vs chunked parity, and checks that a deliberately incorrect
ordering is rejected by its oracle:

```sh
cargo test --locked --test transcript_boundary --test transcript_native --test transcript_ucr32_acceptance
cargo build --locked --example normalize_transcript
python3 scripts/tests/transcript_consumer_e2e.py \
  --binary target/debug/examples/normalize_transcript \
  --target x86_64-unknown-linux-gnu --features default \
  --receipt /tmp/transcript-consumer-receipt.json
```

Use the actual binary path, compilation target and feature set for your build.
The JSON receipt records the repository revision, exact source and binary
digests, fixture digests, expected/observed projections, case counts, first
divergence and replay command. These focused checks supplement the repository
gate; they do not substitute for its application-wide checks.

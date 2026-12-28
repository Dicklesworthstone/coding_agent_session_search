//! End-to-end consumer acceptance tests for FrankenOS UCR-32 (`#604`):
//! standalone transcript decoding and normalization without filesystem
//! discovery, live archive access, indexing, or search-service startup.
//!
//! This test uses ONLY the public top-level `coding_agent_search::transcript`
//! interface and synthetic in-memory byte fixtures.

use anyhow::Result;
use coding_agent_search::model::conversation_packet::ConversationPacketProvenance;
use coding_agent_search::transcript::{
    DecodedTranscript, TRANSCRIPT_SCHEMA_VERSION, TailPolicy, TranscriptDecoder, TranscriptError,
    TranscriptFormat, TranscriptFormatVersion, TranscriptGapKind, TranscriptLimits,
    TranscriptSegment, TranscriptSource, TranscriptTransitionKind, decode_jsonl,
    decode_jsonl_segments, decode_jsonl_with_version,
};
use serde_json::json;

fn make_source(provider: &str, owner: &str, source_id: &str, session_id: &str) -> TranscriptSource {
    TranscriptSource {
        provider: provider.to_owned(),
        source_path: format!("memory://ucr32-isolated/{owner}/{session_id}.jsonl"),
        session_id: Some(session_id.to_owned()),
        owner: Some(owner.to_owned()),
        provenance: ConversationPacketProvenance {
            source_id: source_id.to_owned(),
            origin_kind: "synthetic".to_owned(),
            origin_host: Some("ucr32.example.invalid".to_owned()),
        },
    }
}

fn decode_chunked_uniform(
    source: TranscriptSource,
    format: TranscriptFormat,
    input: &[u8],
    limits: TranscriptLimits,
    tail_policy: TailPolicy,
    chunk_size: usize,
) -> Result<DecodedTranscript> {
    let mut decoder = TranscriptDecoder::new(source, format, limits, tail_policy)?;
    let max_buf = limits.max_chunk_buffer_bytes();
    for chunk in input.chunks(chunk_size) {
        decoder.feed(chunk);
        assert!(
            decoder.pending_buffer_bytes() <= max_buf,
            "streaming pending buffer {} exceeded bound {} (chunk_size={chunk_size})",
            decoder.pending_buffer_bytes(),
            max_buf
        );
    }
    Ok(decoder.finish())
}

fn decode_chunked_at_splits(
    source: TranscriptSource,
    format: TranscriptFormat,
    input: &[u8],
    limits: TranscriptLimits,
    tail_policy: TailPolicy,
    split_offsets: &[usize],
) -> Result<DecodedTranscript> {
    let mut decoder = TranscriptDecoder::new(source, format, limits, tail_policy)?;
    let max_buf = limits.max_chunk_buffer_bytes();
    let mut prev = 0;
    for &split in split_offsets {
        if split > prev && split <= input.len() {
            decoder.feed(&input[prev..split]);
            assert!(
                decoder.pending_buffer_bytes() <= max_buf,
                "streaming pending buffer {} exceeded bound {} at split {split}",
                decoder.pending_buffer_bytes(),
                max_buf
            );
            prev = split;
        }
    }
    if prev < input.len() {
        decoder.feed(&input[prev..]);
        assert!(decoder.pending_buffer_bytes() <= max_buf);
    }
    Ok(decoder.finish())
}

fn assert_decoded_equivalent(label: &str, left: &DecodedTranscript, right: &DecodedTranscript) {
    let left_val = serde_json::to_value(left).expect("serialize left transcript");
    let right_val = serde_json::to_value(right).expect("serialize right transcript");
    assert_eq!(
        left_val, right_val,
        "{label}: DecodedTranscript mismatch between one-shot and chunked"
    );

    let left_pkt = left.conversation_packet();
    let right_pkt = right.conversation_packet();
    assert_eq!(
        left_pkt.hashes(),
        right_pkt.hashes(),
        "{label}: ConversationPacket hashes diverged"
    );
    assert_eq!(
        serde_json::to_value(&left_pkt).expect("serialize left packet"),
        serde_json::to_value(&right_pkt).expect("serialize right packet"),
        "{label}: ConversationPacket JSON diverged"
    );
}

#[test]
fn ucr32_acceptance_1_multi_principal_duplicates_truncated_tail_and_version_drift() -> Result<()> {
    // 1. Multi-principal MessagesV1 fixture with:
    //    - caller ownership spoofing attempt in embedded fields
    //    - exact duplicate + key-reordered duplicate + signed-zero duplicate
    //    - conflicting content with reused native ID (must NOT be marked duplicate)
    //    - unsupported schema_version (2) refusal + subsequent v1 recovery
    //    - truncated final tail
    const R0: &str = r#"{"schema_version":1,"id":"m-1","role":"user","author":"human-a","content":"Inspect 雪🦀","owner":"spoofed-owner","source_id":"spoofed-store","session_id":"spoofed-sess","meta":{"a":1,"z":-0.0}}"#;
    const R1_DUP_REORDERED: &str = r#"{"meta":{"z":0.0,"a":1},"session_id":"spoofed-sess","source_id":"spoofed-store","owner":"spoofed-owner","content":"Inspect 雪🦀","author":"human-a","role":"user","id":"m-1","schema_version":1}"#;
    const R2_CONFLICT: &str = r#"{"schema_version":1,"id":"m-1","role":"user","author":"human-a","content":"Mutated payload with same id"}"#;
    const R3_FUTURE_V2: &str = r#"{"schema_version":2,"id":"m-2","parent_id":"m-1","role":"assistant","author":"agent-v2","content":"Future schema must be refused"}"#;
    const R4_RECOVERED: &str = r#"{"schema_version":1,"id":"m-3","parent_id":"m-1","role":"assistant","author":"agent-v1","content":"Recovered after version refusal"}"#;
    const R5_TRUNCATED_TAIL: &str =
        r#"{"schema_version":1,"id":"m-4","role":"user","content":"unfinished tail"#;

    let payload = format!(
        "{R0}\n{R1_DUP_REORDERED}\n{R2_CONFLICT}\n{R3_FUTURE_V2}\n{R4_RECOVERED}\n{R5_TRUNCATED_TAIL}"
    );
    let bytes = payload.as_bytes();

    // Compute exact expected byte offsets in the original input.
    let off0 = 0;
    let off1 = off0 + R0.len() + 1;
    let off2 = off1 + R1_DUP_REORDERED.len() + 1;
    let off3 = off2 + R2_CONFLICT.len() + 1;
    let off4 = off3 + R3_FUTURE_V2.len() + 1;
    let off5 = off4 + R4_RECOVERED.len() + 1;

    let alice_src = make_source(
        "messages_v1",
        "principal-alice",
        "store-alice",
        "sess-shared",
    );
    let bob_src = make_source("messages_v1", "principal-bob", "store-bob", "sess-shared");

    let alice_oneshot = decode_jsonl(
        alice_src.clone(),
        TranscriptFormat::MessagesV1,
        bytes,
        TranscriptLimits::default(),
        TailPolicy::CompleteSnapshot,
    )?;
    let alice_chunked = decode_chunked_uniform(
        alice_src.clone(),
        TranscriptFormat::MessagesV1,
        bytes,
        TranscriptLimits::default(),
        TailPolicy::CompleteSnapshot,
        5,
    )?;
    assert_decoded_equivalent("alice messages_v1", &alice_oneshot, &alice_chunked);

    let bob_oneshot = decode_jsonl(
        bob_src.clone(),
        TranscriptFormat::MessagesV1,
        bytes,
        TranscriptLimits::default(),
        TailPolicy::CompleteSnapshot,
    )?;
    let bob_chunked = decode_chunked_uniform(
        bob_src.clone(),
        TranscriptFormat::MessagesV1,
        bytes,
        TranscriptLimits::default(),
        TailPolicy::CompleteSnapshot,
        3,
    )?;
    assert_decoded_equivalent("bob messages_v1", &bob_oneshot, &bob_chunked);

    // Caller ownership cannot be overridden by embedded JSON fields.
    assert_eq!(alice_oneshot.source, alice_src);
    assert_eq!(bob_oneshot.source, bob_src);
    assert_eq!(alice_oneshot.schema_version, TRANSCRIPT_SCHEMA_VERSION);
    assert!(!alice_oneshot.is_complete());
    assert_eq!(alice_oneshot.input_bytes, bytes.len());
    assert_eq!(alice_oneshot.inspected_bytes, bytes.len());

    // Five parsed JSON records (R0..R4) + truncated tail refused as gap.
    assert_eq!(alice_oneshot.records.len(), 5);
    assert_eq!(bob_oneshot.records.len(), 5);

    // Exact source byte spans and physical line numbers.
    let expected_spans = [
        (off0, off0 + R0.len(), 1),
        (off1, off1 + R1_DUP_REORDERED.len(), 2),
        (off2, off2 + R2_CONFLICT.len(), 3),
        (off3, off3 + R3_FUTURE_V2.len(), 4),
        (off4, off4 + R4_RECOVERED.len(), 5),
    ];
    for (idx, &(start, end, line)) in expected_spans.iter().enumerate() {
        let rec = &alice_oneshot.records[idx];
        assert_eq!(rec.ordinal, idx);
        assert_eq!(rec.span.start_byte, start);
        assert_eq!(rec.span.end_byte, end);
        assert_eq!(rec.span.line, line);
        assert!(rec.record_id.starts_with("tr_") && rec.record_id.len() == 67);
        // Same-offset bytes slice back to the exact original JSON line.
        assert_eq!(
            std::str::from_utf8(&bytes[rec.span.start_byte..rec.span.end_byte])?,
            [
                R0,
                R1_DUP_REORDERED,
                R2_CONFLICT,
                R3_FUTURE_V2,
                R4_RECOVERED
            ][idx]
        );
        // Principal isolation: Alice and Bob MUST get distinct stable record IDs!
        assert_ne!(
            alice_oneshot.records[idx].record_id, bob_oneshot.records[idx].record_id,
            "distinct principals must receive distinct ownership-bound record IDs"
        );
    }

    // Duplicates: R1 is marked duplicate_of Some(0), has distinct record_id, and
    // is retained; R2 (conflicting content on same native_id) is NOT marked duplicate.
    assert_eq!(alice_oneshot.records[0].duplicate_of, None);
    assert_eq!(alice_oneshot.records[1].duplicate_of, Some(0));
    assert_ne!(
        alice_oneshot.records[0].record_id,
        alice_oneshot.records[1].record_id
    );
    assert_eq!(alice_oneshot.records[2].duplicate_of, None);
    assert_eq!(alice_oneshot.records[3].duplicate_of, None);
    assert_eq!(alice_oneshot.records[4].duplicate_of, None);

    // Normalized messages in deterministic physical order (R3 refused, R0/R1/R2/R4 projected).
    let contents: Vec<&str> = alice_oneshot
        .messages()
        .map(|m| m.content.as_str())
        .collect();
    assert_eq!(
        contents,
        [
            "Inspect 雪🦀",
            "Inspect 雪🦀",
            "Mutated payload with same id",
            "Recovered after version refusal",
        ]
    );
    assert_eq!(
        alice_oneshot.messages().map(|m| m.idx).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    assert!(alice_oneshot.records[3].messages.is_empty());

    // Refusal positions: R3 = UnsupportedVersion, R5 = TruncatedJson.
    assert_eq!(alice_oneshot.gaps.len(), 2);
    assert_eq!(
        alice_oneshot.gaps[0].kind,
        TranscriptGapKind::UnsupportedVersion
    );
    assert_eq!(alice_oneshot.gaps[0].span.start_byte, off3);
    assert_eq!(
        alice_oneshot.gaps[0].span.end_byte,
        off3 + R3_FUTURE_V2.len()
    );
    assert_eq!(alice_oneshot.gaps[0].span.line, 4);
    assert_eq!(alice_oneshot.gaps[1].kind, TranscriptGapKind::TruncatedJson);
    assert_eq!(alice_oneshot.gaps[1].span.start_byte, off5);
    assert_eq!(alice_oneshot.gaps[1].span.end_byte, bytes.len());
    assert_eq!(alice_oneshot.gaps[1].span.line, 6);
    // Gap diagnostics must never echo refused payload text.
    let gaps_json = serde_json::to_string(&alice_oneshot.gaps)?;
    assert!(!gaps_json.contains("Future schema"));
    assert!(!gaps_json.contains("unfinished tail"));

    // StablePrefix tail policy marks the same unterminated tail as IncompleteTail.
    let alice_stable = decode_jsonl(
        alice_src.clone(),
        TranscriptFormat::MessagesV1,
        bytes,
        TranscriptLimits::default(),
        TailPolicy::StablePrefix,
    )?;
    assert_eq!(alice_stable.gaps.len(), 2);
    assert_eq!(alice_stable.gaps[1].kind, TranscriptGapKind::IncompleteTail);
    assert_eq!(alice_stable.gaps[1].span.start_byte, off5);
    assert_eq!(alice_stable.gaps[1].span.end_byte, bytes.len());
    assert_eq!(alice_stable.gaps[1].span.line, 6);

    // 2. Native provider version change (PiAgent session v3 -> v99 fence -> v2 restore + duplicate + truncated tail).
    let pi_rows = [
        r#"{"type":"session","version":3,"id":"pi-s1"}"#,
        r#"{"type":"message","id":"p1","message":{"role":"user","content":"v3 ok"}}"#,
        r#"{"type":"message","id":"p1","message":{"role":"user","content":"v3 ok"}}"#,
        r#"{"type":"session","version":99,"id":"pi-future"}"#,
        r#"{"type":"message","id":"p2","message":{"role":"assistant","content":"must stay fenced under v99"}}"#,
        r#"{"type":"session","version":2,"id":"pi-s2"}"#,
        r#"{"type":"message","id":"p3","message":{"role":"assistant","content":"v2 restored"}}"#,
    ];
    let pi_tail = r#"{"type":"message","id":"p4","message":{"role":"user","content":"cut"#;
    let pi_input = format!("{}\n{pi_tail}", pi_rows.join("\n"));

    let pi_src = make_source("pi_agent", "principal-alice", "store-alice", "pi-sess-1");
    let pi_oneshot = decode_jsonl_with_version(
        pi_src.clone(),
        TranscriptFormat::PiAgent,
        TranscriptFormatVersion::with_provider_version(3),
        pi_input.as_bytes(),
        TranscriptLimits::default(),
        TailPolicy::CompleteSnapshot,
    )?;
    let mut pi_decoder = TranscriptDecoder::new_with_version(
        pi_src,
        TranscriptFormat::PiAgent,
        TranscriptFormatVersion::with_provider_version(3),
        TranscriptLimits::default(),
        TailPolicy::CompleteSnapshot,
    )?;
    for chunk in pi_input.as_bytes().chunks(7) {
        pi_decoder.feed(chunk);
    }
    let pi_chunked = pi_decoder.finish();
    assert_decoded_equivalent("pi version drift", &pi_oneshot, &pi_chunked);

    assert_eq!(pi_oneshot.records.len(), 7);
    assert_eq!(pi_oneshot.records[2].duplicate_of, Some(1));
    assert_eq!(
        pi_oneshot
            .messages()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        ["v3 ok", "v3 ok", "v2 restored"]
    );
    assert_eq!(pi_oneshot.gaps.len(), 3);
    assert_eq!(
        pi_oneshot.gaps[0].kind,
        TranscriptGapKind::UnsupportedVersion
    );
    assert_eq!(pi_oneshot.gaps[0].span.line, 4);
    assert_eq!(
        pi_oneshot.gaps[1].kind,
        TranscriptGapKind::UnsupportedVersion
    );
    assert_eq!(pi_oneshot.gaps[1].span.line, 5);
    assert_eq!(pi_oneshot.gaps[2].kind, TranscriptGapKind::TruncatedJson);
    assert_eq!(pi_oneshot.gaps[2].span.line, 8);
    Ok(())
}

#[test]
fn ucr32_acceptance_2_oneshot_vs_chunked_split_utf8_provider_transition_and_malformed() -> Result<()>
{
    // Part A: Single-stream inline provider transitions across ClaudeCode -> Codex ->
    // unsupported alien format fence -> PiAgent v3, with multi-byte UTF-8 (`雪` = 3 bytes,
    // `🦀` = 4 bytes), CRLF, malformed JSON, invalid UTF-8, torn-line suffix recovery,
    // and truncated tail.
    let line1_claude = "  {\"type\":\"user\",\"uuid\":\"u-1\",\"message\":{\"role\":\"user\",\"author\":\"alice\",\"content\":\"Split UTF-8 雪🦀 here\"}}  \r\n";
    let line2_to_codex = "{\"schema_version\":1,\"id\":\"tr-1\",\"type\":\"provider_transition\",\"provider\":\"codex\",\"format\":\"codex\"}\n";
    let line3_malformed = "{\"type\":\"response_item\",\"payload\":[broken}\n";
    let mut line4_bad_utf8 = b"{\"type\":\"response_item\",\"bad\":\"".to_vec();
    line4_bad_utf8.extend_from_slice(&[0xff, 0xfe, b'"', b'}', b'\n']);
    let line5_torn_and_codex = "{\"torn\":true{\"timestamp\":1750000000000,\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"id\":\"c-1\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Codex recovered 🦀雪\"}]}}\n";
    let line6_bad_transition = "{\"schema_version\":1,\"id\":\"tr-bad\",\"type\":\"provider_transition\",\"format\":\"future_alien_v9\"}\n";
    let line7_fenced = "{\"alien\":\"must remain fenced\"}\n";
    let line8_to_pi = "{\"schema_version\":1,\"id\":\"tr-2\",\"type\":\"provider_transition\",\"provider\":\"pi_agent\",\"format\":\"pi_agent\",\"provider_version\":3}\n";
    let line9_pi = "{\"type\":\"message\",\"id\":\"pi-1\",\"message\":{\"role\":\"assistant\",\"model\":\"pi-test\",\"content\":\"Pi resumed 雪🦀\"}}\n";
    let line10_truncated = "{\"type\":\"message\",\"id\":\"pi-cut\",\"message\":{\"role\":\"user\",\"content\":\"tail cut";

    let mut raw_stream = Vec::new();
    let off_line1 = raw_stream.len();
    raw_stream.extend_from_slice(line1_claude.as_bytes());
    let off_line2 = raw_stream.len();
    raw_stream.extend_from_slice(line2_to_codex.as_bytes());
    let off_line3 = raw_stream.len();
    raw_stream.extend_from_slice(line3_malformed.as_bytes());
    let off_line4 = raw_stream.len();
    raw_stream.extend_from_slice(&line4_bad_utf8);
    let off_line5 = raw_stream.len();
    raw_stream.extend_from_slice(line5_torn_and_codex.as_bytes());
    let off_line6 = raw_stream.len();
    raw_stream.extend_from_slice(line6_bad_transition.as_bytes());
    let off_line7 = raw_stream.len();
    raw_stream.extend_from_slice(line7_fenced.as_bytes());
    let off_line8 = raw_stream.len();
    raw_stream.extend_from_slice(line8_to_pi.as_bytes());
    let off_line9 = raw_stream.len();
    raw_stream.extend_from_slice(line9_pi.as_bytes());
    let off_line10 = raw_stream.len();
    raw_stream.extend_from_slice(line10_truncated.as_bytes());

    let src = make_source(
        "claude_code",
        "principal-alice",
        "store-alice",
        "multi-prov-1",
    );
    let limits = TranscriptLimits::default();

    let oneshot = decode_jsonl(
        src.clone(),
        TranscriptFormat::ClaudeCode,
        &raw_stream,
        limits,
        TailPolicy::CompleteSnapshot,
    )?;

    // Locate exact byte indices inside multi-byte UTF-8 characters, CRLF, transition,
    // malformed JSON, and invalid UTF-8 to force adversarial mid-token chunk splits!
    let snow_pos = line1_claude.find('雪').expect("snow char") + off_line1;
    let crab_pos = line1_claude.find('🦀').expect("crab char") + off_line1;
    let crlf_pos = line1_claude.find("\r\n").expect("crlf") + off_line1;
    let adversarial_splits = [
        snow_pos + 1,    // splits 3-byte '雪' (1 | 2)
        snow_pos + 2,    // splits 3-byte '雪' (2 | 1)
        crab_pos + 1,    // splits 4-byte '🦀' (1 | 3)
        crab_pos + 2,    // splits 4-byte '🦀' (2 | 2)
        crab_pos + 3,    // splits 4-byte '🦀' (3 | 1)
        crlf_pos + 1,    // splits '\r' | '\n'
        off_line2 + 19,  // splits inside provider_transition JSON
        off_line3 + 11,  // splits inside malformed JSON
        off_line4 + 32,  // splits between 0xff | 0xfe invalid UTF-8
        off_line5 + 14,  // splits right at torn-line recovery seam
        off_line6 + 25,  // splits unsupported transition
        off_line8 + 30,  // splits recovery transition to PiAgent
        off_line9 + 40,  // splits PiAgent message
        off_line10 + 17, // splits truncated tail
    ];

    let chunked_adversarial = decode_chunked_at_splits(
        src.clone(),
        TranscriptFormat::ClaudeCode,
        &raw_stream,
        limits,
        TailPolicy::CompleteSnapshot,
        &adversarial_splits,
    )?;
    assert_decoded_equivalent(
        "adversarial split boundaries",
        &oneshot,
        &chunked_adversarial,
    );

    for chunk_size in [1, 2, 3, 5, 7, 13, 64] {
        let chunked = decode_chunked_uniform(
            src.clone(),
            TranscriptFormat::ClaudeCode,
            &raw_stream,
            limits,
            TailPolicy::CompleteSnapshot,
            chunk_size,
        )?;
        assert_decoded_equivalent(
            &format!("uniform chunk_size={chunk_size}"),
            &oneshot,
            &chunked,
        );
    }

    // Verify exact normalized records, provider/format attribution, transitions, and gaps!
    assert_eq!(oneshot.transitions.len(), 2);
    assert_eq!(
        oneshot.transitions[0].kind,
        TranscriptTransitionKind::InlineRecord
    );
    assert_eq!(oneshot.transitions[0].byte_offset, off_line2);
    assert_eq!(oneshot.transitions[0].line, 2);
    assert_eq!(oneshot.transitions[0].record_ordinal, Some(1));
    assert_eq!(
        oneshot.transitions[0].from_format,
        TranscriptFormat::ClaudeCode
    );
    assert_eq!(oneshot.transitions[0].to_format, TranscriptFormat::Codex);
    assert_eq!(oneshot.transitions[0].to_provider, "codex");

    assert_eq!(
        oneshot.transitions[1].kind,
        TranscriptTransitionKind::InlineRecord
    );
    assert_eq!(oneshot.transitions[1].byte_offset, off_line8);
    assert_eq!(oneshot.transitions[1].line, 8);
    assert_eq!(oneshot.transitions[1].from_format, TranscriptFormat::Codex);
    assert_eq!(oneshot.transitions[1].to_format, TranscriptFormat::PiAgent);
    assert_eq!(oneshot.transitions[1].provider_version, Some(3));

    // Records: line1 (Claude), line2 (transition->Codex), line5 suffix (Codex),
    // line6 (refused alien transition), line7 (fenced alien record),
    // line8 (transition->PiAgent), line9 (PiAgent).
    assert_eq!(oneshot.records.len(), 7);
    assert_eq!(oneshot.records[0].format, TranscriptFormat::ClaudeCode);
    assert_eq!(oneshot.records[0].provider, "claude_code");
    assert_eq!(oneshot.records[0].span.start_byte, off_line1 + 2);
    assert_eq!(
        oneshot.records[0].span.end_byte,
        off_line1 + line1_claude.len() - 4
    );
    assert_eq!(oneshot.records[0].span.line, 1);

    assert_eq!(oneshot.records[2].format, TranscriptFormat::Codex);
    assert_eq!(oneshot.records[2].provider, "codex");
    assert_eq!(oneshot.records[2].span.line, 5);
    assert_eq!(
        std::str::from_utf8(
            &raw_stream[oneshot.records[2].span.start_byte..oneshot.records[2].span.end_byte]
        )?,
        &line5_torn_and_codex[12..line5_torn_and_codex.len() - 1]
    );

    assert_eq!(oneshot.records[6].format, TranscriptFormat::PiAgent);
    assert_eq!(oneshot.records[6].provider, "pi_agent");
    assert_eq!(oneshot.records[6].span.start_byte, off_line9);
    assert_eq!(
        oneshot.records[6].span.end_byte,
        off_line9 + line9_pi.len() - 1
    );
    assert_eq!(oneshot.records[6].span.line, 9);

    let msg_contents: Vec<&str> = oneshot.messages().map(|m| m.content.as_str()).collect();
    assert_eq!(
        msg_contents,
        [
            "Split UTF-8 雪🦀 here",
            "Codex recovered 🦀雪",
            "Pi resumed 雪🦀"
        ]
    );

    // Every single uninterpretable region has an explicit gap with exact original byte span!
    assert_eq!(oneshot.gaps.len(), 6);
    assert_eq!(oneshot.gaps[0].kind, TranscriptGapKind::MalformedJson);
    assert_eq!(oneshot.gaps[0].span.start_byte, off_line3);
    assert_eq!(
        oneshot.gaps[0].span.end_byte,
        off_line3 + line3_malformed.len() - 1
    );
    assert_eq!(oneshot.gaps[0].span.line, 3);

    assert_eq!(oneshot.gaps[1].kind, TranscriptGapKind::InvalidUtf8);
    assert_eq!(oneshot.gaps[1].span.start_byte, off_line4);
    assert_eq!(
        oneshot.gaps[1].span.end_byte,
        off_line4 + line4_bad_utf8.len() - 1
    );
    assert_eq!(oneshot.gaps[1].span.line, 4);

    assert_eq!(oneshot.gaps[2].kind, TranscriptGapKind::MalformedJson);
    assert_eq!(oneshot.gaps[2].span.start_byte, off_line5);
    assert_eq!(oneshot.gaps[2].span.end_byte, off_line5 + 12);
    assert_eq!(oneshot.gaps[2].span.line, 5);

    assert_eq!(oneshot.gaps[3].kind, TranscriptGapKind::UnsupportedRecord);
    assert_eq!(oneshot.gaps[3].span.start_byte, off_line6);
    assert_eq!(
        oneshot.gaps[3].span.end_byte,
        off_line6 + line6_bad_transition.len() - 1
    );
    assert_eq!(oneshot.gaps[3].span.line, 6);

    assert_eq!(oneshot.gaps[4].kind, TranscriptGapKind::UnsupportedRecord);
    assert_eq!(oneshot.gaps[4].span.start_byte, off_line7);
    assert_eq!(
        oneshot.gaps[4].span.end_byte,
        off_line7 + line7_fenced.len() - 1
    );
    assert_eq!(oneshot.gaps[4].span.line, 7);

    assert_eq!(oneshot.gaps[5].kind, TranscriptGapKind::TruncatedJson);
    assert_eq!(oneshot.gaps[5].span.start_byte, off_line10);
    assert_eq!(oneshot.gaps[5].span.end_byte, raw_stream.len());
    assert_eq!(oneshot.gaps[5].span.line, 10);

    // Part B: Caller-driven multi-segment provider transition (`decode_jsonl_segments` vs
    // chunked `TranscriptDecoder::transition_provider`), including an unterminated trailing
    // line on segment 1 so segment boundaries cannot bleed across providers.
    let seg1_bytes = b"{\"type\":\"user\",\"uuid\":\"s1-u1\",\"message\":{\"role\":\"user\",\"content\":\"Seg1 \xE9\x9B\xAA\xF0\x9F\xA6\x80\"}}";
    let seg2_bytes = b"{\"bad\":]\n{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"id\":\"s2-a1\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Seg2 \xF0\x9F\xA6\x80\"}]}}\n";
    let seg_src = make_source("claude_code", "principal-bob", "store-bob", "seg-handoff");

    let seg_oneshot = decode_jsonl_segments(
        seg_src.clone(),
        &[
            TranscriptSegment {
                provider: "claude_code",
                format: TranscriptFormat::ClaudeCode,
                version: Some(TranscriptFormatVersion::v1()),
                bytes: seg1_bytes,
            },
            TranscriptSegment {
                provider: "codex",
                format: TranscriptFormat::Codex,
                version: Some(TranscriptFormatVersion::with_provider_version(1)),
                bytes: seg2_bytes,
            },
        ],
        limits,
        TailPolicy::CompleteSnapshot,
    )?;

    let mut seg_decoder = TranscriptDecoder::new_with_version(
        seg_src,
        TranscriptFormat::ClaudeCode,
        TranscriptFormatVersion::v1(),
        limits,
        TailPolicy::CompleteSnapshot,
    )?;
    for chunk in seg1_bytes.chunks(2) {
        seg_decoder.feed(chunk);
    }
    seg_decoder.transition_provider(
        "codex",
        TranscriptFormat::Codex,
        Some(TranscriptFormatVersion::with_provider_version(1)),
    )?;
    for chunk in seg2_bytes.chunks(3) {
        seg_decoder.feed(chunk);
    }
    let seg_chunked = seg_decoder.finish();
    assert_decoded_equivalent(
        "caller-segment provider transition",
        &seg_oneshot,
        &seg_chunked,
    );

    assert_eq!(seg_oneshot.transitions.len(), 1);
    assert_eq!(
        seg_oneshot.transitions[0].kind,
        TranscriptTransitionKind::CallerSegment
    );
    assert_eq!(seg_oneshot.transitions[0].byte_offset, seg1_bytes.len());
    assert_eq!(seg_oneshot.transitions[0].line, 2);
    assert_eq!(seg_oneshot.transitions[0].record_ordinal, None);
    assert_eq!(seg_oneshot.records.len(), 2);
    assert_eq!(seg_oneshot.records[0].span.start_byte, 0);
    assert_eq!(seg_oneshot.records[0].span.end_byte, seg1_bytes.len());
    assert_eq!(seg_oneshot.records[1].span.start_byte, seg1_bytes.len() + 9);
    assert_eq!(seg_oneshot.records[1].span.line, 3);
    assert_eq!(seg_oneshot.gaps.len(), 1);
    assert_eq!(seg_oneshot.gaps[0].kind, TranscriptGapKind::MalformedJson);
    assert_eq!(seg_oneshot.gaps[0].span.start_byte, seg1_bytes.len());
    assert_eq!(seg_oneshot.gaps[0].span.end_byte, seg1_bytes.len() + 8);
    assert_eq!(seg_oneshot.gaps[0].span.line, 2);

    // Part C: Bounded refusals & bounded streaming buffer parity between one-shot and chunked.
    let small_ok = r#"{"schema_version":1,"id":"ok","role":"user","content":"kept"}"#;
    let oversized = format!(
        r#"{{"schema_version":1,"id":"big","role":"user","content":"{}"}}"#,
        "x".repeat(1024)
    );
    let oversized_stream = format!("{oversized}\r\n{small_ok}\r\n");
    let tight_record_limits = TranscriptLimits {
        max_input_bytes: 64 * 1024,
        max_record_bytes: small_ok.len(),
        max_records: 10,
    };
    let os_oversized = decode_jsonl(
        make_source("messages_v1", "alice", "store-a", "bounds-1"),
        TranscriptFormat::MessagesV1,
        oversized_stream.as_bytes(),
        tight_record_limits,
        TailPolicy::CompleteSnapshot,
    )?;
    let ch_oversized = decode_chunked_uniform(
        make_source("messages_v1", "alice", "store-a", "bounds-1"),
        TranscriptFormat::MessagesV1,
        oversized_stream.as_bytes(),
        tight_record_limits,
        TailPolicy::CompleteSnapshot,
        17,
    )?;
    assert_decoded_equivalent(
        "oversized record bound parity",
        &os_oversized,
        &ch_oversized,
    );
    assert_eq!(os_oversized.gaps.len(), 1);
    assert_eq!(
        os_oversized.gaps[0].kind,
        TranscriptGapKind::RecordSizeLimit
    );
    assert_eq!(os_oversized.gaps[0].span.start_byte, 0);
    assert_eq!(os_oversized.gaps[0].span.end_byte, oversized.len());
    assert_eq!(os_oversized.records.len(), 1);
    assert_eq!(os_oversized.records[0].messages[0].content, "kept");

    // InputLimit mid-line cut parity (one-shot vs 1-byte and 7-byte chunks).
    let two_lines = format!("{small_ok}\n{small_ok}\n");
    let cut_limits = TranscriptLimits {
        max_input_bytes: small_ok.len() + 10, // cuts mid-way through line 2
        max_record_bytes: 1024,
        max_records: 10,
    };
    let os_cut = decode_jsonl(
        make_source("messages_v1", "alice", "store-a", "bounds-2"),
        TranscriptFormat::MessagesV1,
        two_lines.as_bytes(),
        cut_limits,
        TailPolicy::CompleteSnapshot,
    )?;
    for chunk_size in [1, 7] {
        let ch_cut = decode_chunked_uniform(
            make_source("messages_v1", "alice", "store-a", "bounds-2"),
            TranscriptFormat::MessagesV1,
            two_lines.as_bytes(),
            cut_limits,
            TailPolicy::CompleteSnapshot,
            chunk_size,
        )?;
        assert_decoded_equivalent(&format!("input_limit chunk={chunk_size}"), &os_cut, &ch_cut);
    }
    assert_eq!(os_cut.records.len(), 1);
    assert_eq!(os_cut.gaps.len(), 1);
    assert_eq!(os_cut.gaps[0].kind, TranscriptGapKind::InputLimit);
    assert_eq!(os_cut.gaps[0].span.start_byte, small_ok.len() + 1);
    assert_eq!(os_cut.gaps[0].span.end_byte, two_lines.len());
    assert_eq!(os_cut.inspected_bytes, cut_limits.max_input_bytes);

    // RecordCountLimit and GapCountLimit parity (one-shot vs 3-byte chunks).
    let three_lines = format!("{small_ok}\n{small_ok}\n{small_ok}\n");
    let count_limits = TranscriptLimits {
        max_input_bytes: 4096,
        max_record_bytes: 1024,
        max_records: 2,
    };
    let os_rc = decode_jsonl(
        make_source("messages_v1", "alice", "store-a", "bounds-3"),
        TranscriptFormat::MessagesV1,
        three_lines.as_bytes(),
        count_limits,
        TailPolicy::CompleteSnapshot,
    )?;
    let ch_rc = decode_chunked_uniform(
        make_source("messages_v1", "alice", "store-a", "bounds-3"),
        TranscriptFormat::MessagesV1,
        three_lines.as_bytes(),
        count_limits,
        TailPolicy::CompleteSnapshot,
        3,
    )?;
    assert_decoded_equivalent("record_count_limit parity", &os_rc, &ch_rc);
    assert_eq!(os_rc.gaps.len(), 1);
    assert_eq!(os_rc.gaps[0].kind, TranscriptGapKind::RecordCountLimit);

    let bad_flood = "{]\n".repeat(16);
    let os_gc = decode_jsonl(
        make_source("messages_v1", "alice", "store-a", "bounds-4"),
        TranscriptFormat::MessagesV1,
        bad_flood.as_bytes(),
        count_limits,
        TailPolicy::CompleteSnapshot,
    )?;
    let ch_gc = decode_chunked_uniform(
        make_source("messages_v1", "alice", "store-a", "bounds-4"),
        TranscriptFormat::MessagesV1,
        bad_flood.as_bytes(),
        count_limits,
        TailPolicy::CompleteSnapshot,
        2,
    )?;
    assert_decoded_equivalent("gap_count_limit parity", &os_gc, &ch_gc);
    assert_eq!(os_gc.gaps.len(), 3);
    assert_eq!(os_gc.gaps[2].kind, TranscriptGapKind::GapCountLimit);

    Ok(())
}

#[test]
fn ucr32_acceptance_3_public_api_version_validation_and_packet_coordinates() -> Result<()> {
    let src = make_source("pi_agent", "tenant-z", "remote-z", "sess-z");
    let valid_pi = br#"{"type":"session","version":3,"id":"s"}
{"type":"message","id":"m1","message":{"role":"user","content":"pure public API"}}
"#;

    // Explicit supported versions are accepted.
    for v in 1..=3 {
        let decoded = decode_jsonl_with_version(
            src.clone(),
            TranscriptFormat::PiAgent,
            TranscriptFormatVersion::with_provider_version(v),
            valid_pi,
            TranscriptLimits::default(),
            TailPolicy::CompleteSnapshot,
        )?;
        assert!(decoded.is_complete());
        assert_eq!(
            decoded.format_version.schema_version,
            TRANSCRIPT_SCHEMA_VERSION
        );
        assert_eq!(decoded.format_version.provider_version, Some(v));
        let packet = decoded.conversation_packet();
        let meta = &packet.payload.metadata_json["transcript"];
        assert_eq!(meta["format_version"]["provider_version"], json!(v));
        assert_eq!(
            meta["message_coordinates"][0]["record_id"],
            json!(decoded.records[1].record_id)
        );
        assert_eq!(meta["message_coordinates"][0]["format"], json!("pi_agent"));
        assert_eq!(
            meta["message_coordinates"][0]["provider"],
            json!("pi_agent")
        );
    }

    // Unsupported boundary schema_version or provider_version fails closed before decoding.
    let err_schema = decode_jsonl_with_version(
        src.clone(),
        TranscriptFormat::MessagesV1,
        TranscriptFormatVersion {
            schema_version: 2,
            provider_version: None,
        },
        valid_pi,
        TranscriptLimits::default(),
        TailPolicy::CompleteSnapshot,
    )
    .expect_err("schema_version 2 must fail closed");
    assert!(matches!(
        err_schema,
        TranscriptError::UnsupportedVersion {
            schema_version: 2,
            ..
        }
    ));

    let err_pi_v4 = decode_jsonl_with_version(
        src.clone(),
        TranscriptFormat::PiAgent,
        TranscriptFormatVersion::with_provider_version(4),
        valid_pi,
        TranscriptLimits::default(),
        TailPolicy::CompleteSnapshot,
    )
    .expect_err("PiAgent provider_version 4 must fail closed");
    assert!(matches!(
        err_pi_v4,
        TranscriptError::UnsupportedVersion {
            format: TranscriptFormat::PiAgent,
            provider_version: Some(4),
            ..
        }
    ));

    let err_codex_v2 = decode_jsonl_with_version(
        src.clone(),
        TranscriptFormat::Codex,
        TranscriptFormatVersion::with_provider_version(2),
        valid_pi,
        TranscriptLimits::default(),
        TailPolicy::CompleteSnapshot,
    )
    .expect_err("Codex provider_version 2 must fail closed");
    assert!(matches!(
        err_codex_v2,
        TranscriptError::UnsupportedVersion {
            format: TranscriptFormat::Codex,
            provider_version: Some(2),
            ..
        }
    ));

    // Empty segments fail closed.
    let err_empty = decode_jsonl_segments(
        src,
        &[],
        TranscriptLimits::default(),
        TailPolicy::CompleteSnapshot,
    )
    .expect_err("empty segment list must fail closed");
    assert!(matches!(err_empty, TranscriptError::EmptySegments));

    // Format name parsing supports both snake_case and kebab-case.
    for (name, expected) in [
        ("messages_v1", TranscriptFormat::MessagesV1),
        ("messages-v1", TranscriptFormat::MessagesV1),
        ("claude_code", TranscriptFormat::ClaudeCode),
        ("claude-code", TranscriptFormat::ClaudeCode),
        ("codex", TranscriptFormat::Codex),
        ("pi_agent", TranscriptFormat::PiAgent),
        ("pi-agent", TranscriptFormat::PiAgent),
        ("omp", TranscriptFormat::Omp),
    ] {
        assert_eq!(TranscriptFormat::from_name(name), Some(expected));
    }
    assert_eq!(TranscriptFormat::from_name("unknown_v9"), None);
    Ok(())
}

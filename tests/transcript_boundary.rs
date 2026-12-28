//! Independent consumers of the UCR-32 transcript boundary.
//!
//! All input is synthetic caller-owned bytes. The source path is deliberately
//! unusable; no archive, index, discovery, daemon, or provider installation is
//! needed to normalize these records.

use anyhow::Result;
use coding_agent_search::connectors::transcript::{
    DecodedTranscript, TRANSCRIPT_SCHEMA_VERSION, TailPolicy, TranscriptFormat, TranscriptLimits,
    TranscriptSource, decode_jsonl,
};
use coding_agent_search::model::conversation_packet::ConversationPacketProvenance;
use serde_json::{Value, json};

fn source(owner: &str, source_id: &str) -> TranscriptSource {
    TranscriptSource {
        provider: "synthetic-agent".to_owned(),
        source_path: "/not-a-real-archive/雪/session.jsonl".to_owned(),
        session_id: Some("caller-session".to_owned()),
        owner: Some(owner.to_owned()),
        provenance: ConversationPacketProvenance {
            source_id: source_id.to_owned(),
            origin_kind: "ssh".to_owned(),
            origin_host: Some("synthetic.example.invalid".to_owned()),
        },
    }
}

fn decode(input: &[u8]) -> Result<DecodedTranscript> {
    Ok(decode_jsonl(
        source("alice", "alice-store"),
        TranscriptFormat::MessagesV1,
        input,
        TranscriptLimits::default(),
        TailPolicy::CompleteSnapshot,
    )?)
}

fn gap_kind(decoded: &DecodedTranscript, index: usize) -> Result<Value> {
    Ok(serde_json::to_value(decoded.gaps[index].kind)?)
}

#[test]
fn physical_order_unicode_offsets_and_authors_survive_normalization() -> Result<()> {
    const FIRST: &str = r#"{"schema_version":1,"id":"a","role":"user","author":"alice","content":"雪🦀","timestamp":20}"#;
    const SECOND: &str = r#"{"schema_version":1,"id":"b","parent_id":"a","role":"assistant","author":"worker-beta","content":"reply\nsecond line","timestamp":10}"#;
    let input = format!(" \t{FIRST}  \r\n\n{SECOND}\r\n");
    let before = input.as_bytes().to_vec();
    let decoded = decode(input.as_bytes())?;

    assert_eq!(decoded.schema_version, TRANSCRIPT_SCHEMA_VERSION);
    assert!(decoded.is_complete());
    assert!(decoded.gaps.is_empty());
    assert_eq!(decoded.records.len(), 2);
    assert_eq!(decoded.input_bytes, input.len());
    assert_eq!(decoded.inspected_bytes, input.len());
    assert_eq!(decoded.records[0].ordinal, 0);
    assert_eq!(decoded.records[0].span.start_byte, 2);
    assert_eq!(decoded.records[0].span.end_byte, 2 + FIRST.len());
    assert_eq!(decoded.records[0].span.line, 1);
    let second_start = 2 + FIRST.len() + 5;
    assert_eq!(decoded.records[1].ordinal, 1);
    assert_eq!(decoded.records[1].span.start_byte, second_start);
    assert_eq!(
        decoded.records[1].span.end_byte,
        second_start + SECOND.len()
    );
    assert_eq!(decoded.records[1].span.line, 3);
    assert_eq!(decoded.records[0].native_id.as_deref(), Some("a"));
    assert_eq!(decoded.records[1].parent_id.as_deref(), Some("a"));

    let messages: Vec<_> = decoded.messages().collect();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].content, "雪🦀");
    assert_eq!(messages[1].content, "reply\nsecond line");
    assert_eq!(messages[0].author.as_deref(), Some("alice"));
    assert_eq!(messages[1].author.as_deref(), Some("worker-beta"));
    assert_eq!(messages[0].idx, 0);
    assert_eq!(messages[1].idx, 1);
    assert_eq!(input.as_bytes(), before);
    Ok(())
}

#[test]
fn ownership_is_caller_authority_and_duplicate_state_is_source_local() -> Result<()> {
    let input = br#"{"schema_version":1,"id":"shared","role":"user","author":"participant","content":"same local ID","owner":"attacker","source_id":"foreign-store","source_path":"/foreign/archive","session_id":"foreign-session"}
"#;
    let alice_source = source("alice", "alice-store");
    let bob_source = source("bob", "bob-store");
    let alice = decode_jsonl(
        alice_source.clone(),
        TranscriptFormat::MessagesV1,
        input,
        TranscriptLimits::default(),
        TailPolicy::CompleteSnapshot,
    )?;
    let bob = decode_jsonl(
        bob_source.clone(),
        TranscriptFormat::MessagesV1,
        input,
        TranscriptLimits::default(),
        TailPolicy::CompleteSnapshot,
    )?;

    assert_eq!(alice.source, alice_source);
    assert_eq!(bob.source, bob_source);
    assert_eq!(alice.records.len(), 1);
    assert_eq!(bob.records.len(), 1);
    assert_eq!(alice.records[0].duplicate_of, None);
    assert_eq!(bob.records[0].duplicate_of, None);
    assert_eq!(alice.records[0].raw["owner"], "attacker");
    assert_eq!(bob.records[0].raw["source_id"], "foreign-store");
    assert_eq!(
        alice.records[0].messages[0].author.as_deref(),
        Some("participant")
    );
    assert_eq!(
        bob.records[0].messages[0].author.as_deref(),
        Some("participant")
    );
    let alice_packet = alice.conversation_packet();
    let bob_packet = bob.conversation_packet();
    assert_eq!(alice_packet.payload.provenance.source_id, "alice-store");
    assert_eq!(bob_packet.payload.provenance.source_id, "bob-store");
    let (alice_hashes, bob_hashes) = (alice_packet.hashes(), bob_packet.hashes());
    assert_eq!(alice_hashes.message_hash, bob_hashes.message_hash);
    assert_ne!(alice_hashes.semantic_hash, bob_hashes.semantic_hash);
    Ok(())
}

#[test]
fn repeated_records_are_auditable_without_collapsing_conflicting_native_ids() -> Result<()> {
    const FIRST: &str = r#"{"schema_version":1,"id":"same-id","role":"user","author":"alice","content":"original"}"#;
    const CHANGED: &str =
        r#"{"schema_version":1,"id":"same-id","role":"user","author":"alice","content":"changed"}"#;
    const OTHER_AUTHOR: &str =
        r#"{"schema_version":1,"id":"same-id","role":"user","author":"bob","content":"original"}"#;
    let input = format!("{FIRST}\n{FIRST}\n{CHANGED}\n{OTHER_AUTHOR}\n");
    let decoded = decode(input.as_bytes())?;

    assert!(decoded.is_complete());
    assert_eq!(decoded.records.len(), 4);
    assert_eq!(decoded.records[0].duplicate_of, None);
    assert_eq!(decoded.records[1].duplicate_of, Some(0));
    assert_eq!(decoded.records[2].duplicate_of, None);
    assert_eq!(decoded.records[3].duplicate_of, None);
    assert_eq!(decoded.records[1].raw, decoded.records[0].raw);
    assert_eq!(decoded.records[2].messages[0].content, "changed");
    assert_eq!(
        decoded.records[3].messages[0].author.as_deref(),
        Some("bob")
    );
    assert_eq!(decoded.records[1].span.start_byte, FIRST.len() + 1);
    assert_eq!(decoded.records[1].span.line, 2);
    Ok(())
}

#[test]
fn malformed_middle_record_and_truncated_tail_have_distinct_exact_gaps() -> Result<()> {
    const FIRST: &str = r#"{"schema_version":1,"id":"a","role":"user","content":"before"}"#;
    const BROKEN: &str = r#"{"content":]"#;
    const LAST: &str = r#"{"schema_version":1,"id":"b","role":"assistant","content":"after"}"#;
    const TAIL: &str = r#"{"schema_version":1,"id":"cut","content":"unfinished"#;
    let input = format!("{FIRST}\n{BROKEN}\n{LAST}\n{TAIL}");
    let decoded = decode(input.as_bytes())?;

    assert!(!decoded.is_complete());
    assert_eq!(decoded.records.len(), 2);
    let contents: Vec<_> = decoded
        .messages()
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(contents, ["before", "after"]);
    assert_eq!(decoded.gaps.len(), 2);
    assert_eq!(decoded.gaps[0].span.start_byte, FIRST.len() + 1);
    assert_eq!(
        decoded.gaps[0].span.end_byte,
        FIRST.len() + 1 + BROKEN.len()
    );
    assert_eq!(decoded.gaps[0].span.line, 2);
    let tail_start = FIRST.len() + BROKEN.len() + LAST.len() + 3;
    assert_eq!(decoded.gaps[1].span.start_byte, tail_start);
    assert_eq!(decoded.gaps[1].span.end_byte, input.len());
    assert_eq!(decoded.gaps[1].span.line, 4);
    assert_ne!(gap_kind(&decoded, 0)?, gap_kind(&decoded, 1)?);
    Ok(())
}

#[test]
fn schema_drift_is_refused_at_its_record_without_reinterpreting_future_fields() -> Result<()> {
    const BEFORE: &str = r#"{"schema_version":1,"id":"a","role":"user","content":"supported"}"#;
    const FUTURE: &str =
        r#"{"schema_version":2,"id":"b","role":"assistant","content":"must not become a message"}"#;
    const AFTER: &str =
        r#"{"schema_version":1,"id":"c","role":"user","content":"supported again"}"#;
    let input = format!("{BEFORE}\n{FUTURE}\n{AFTER}\n");
    let decoded = decode(input.as_bytes())?;

    assert!(!decoded.is_complete());
    assert_eq!(decoded.records.len(), 3);
    assert_eq!(decoded.gaps.len(), 1);
    assert_eq!(gap_kind(&decoded, 0)?, "unsupported_version");
    assert_eq!(decoded.gaps[0].span, decoded.records[1].span);
    assert_eq!(decoded.gaps[0].span.start_byte, BEFORE.len() + 1);
    assert_eq!(
        decoded.gaps[0].span.end_byte,
        BEFORE.len() + 1 + FUTURE.len()
    );
    assert_eq!(decoded.gaps[0].span.line, 2);
    assert!(decoded.records[1].messages.is_empty());
    assert_eq!(decoded.records[1].raw["schema_version"], 2);
    let contents: Vec<_> = decoded
        .messages()
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(contents, ["supported", "supported again"]);
    Ok(())
}

#[test]
fn textual_or_null_schema_versions_cannot_masquerade_as_version_one() -> Result<()> {
    for version in [
        json!("1"),
        Value::Null,
        json!(-1),
        json!(1.5),
        json!({"major":1}),
    ] {
        let body = format!(
            "{}\n",
            json!({"schema_version":version,"role":"user","content":"not admitted"})
        );
        let decoded = decode(body.as_bytes())?;
        assert_eq!(decoded.records.len(), 1);
        assert_eq!(decoded.gaps.len(), 1);
        assert_eq!(gap_kind(&decoded, 0)?, "unsupported_version");
        assert_eq!(decoded.messages().count(), 0);
    }
    Ok(())
}

#[test]
fn stable_prefix_defers_even_a_valid_unterminated_tail() -> Result<()> {
    const FIRST: &str = r#"{"schema_version":1,"role":"user","content":"committed"}"#;
    const TAIL: &str =
        r#"{"schema_version":1,"role":"assistant","content":"not newline-committed"}"#;
    let input = format!("{FIRST}\n{TAIL}");
    let stable = decode_jsonl(
        source("alice", "alice-store"),
        TranscriptFormat::MessagesV1,
        input.as_bytes(),
        TranscriptLimits::default(),
        TailPolicy::StablePrefix,
    )?;
    let snapshot = decode(input.as_bytes())?;

    assert_eq!(stable.messages().count(), 1);
    assert!(!stable.is_complete());
    assert_eq!(stable.gaps.len(), 1);
    assert_eq!(stable.gaps[0].span.start_byte, FIRST.len() + 1);
    assert_eq!(stable.gaps[0].span.end_byte, input.len());
    assert!(snapshot.is_complete());
    assert_eq!(snapshot.messages().count(), 2);
    Ok(())
}

#[test]
fn malformed_utf8_is_local_to_its_line_and_does_not_hide_later_history() -> Result<()> {
    const LAST: &[u8] =
        b"{\"schema_version\":1,\"role\":\"tool\",\"content\":\"after invalid bytes\"}\n";
    let mut input = b"{\"role\":\"user\",\"content\":\"".to_vec();
    input.extend_from_slice(&[0xff, b'"', b'}', b'\n']);
    let bad_end = input.len() - 1;
    input.extend_from_slice(LAST);
    let decoded = decode(&input)?;

    assert!(!decoded.is_complete());
    assert_eq!(decoded.gaps.len(), 1);
    assert_eq!(decoded.gaps[0].span.start_byte, 0);
    assert_eq!(decoded.gaps[0].span.end_byte, bad_end);
    assert_eq!(decoded.records.len(), 1);
    assert_eq!(decoded.records[0].span.start_byte, bad_end + 1);
    assert_eq!(decoded.records[0].span.line, 2);
    assert_eq!(
        decoded.records[0].messages[0].content,
        "after invalid bytes"
    );
    Ok(())
}

#[test]
fn oversized_record_is_not_materialized_but_following_record_is_recoverable() -> Result<()> {
    const SHORT: &str = r#"{"schema_version":1,"role":"user","content":"kept"}"#;
    let long = format!(
        r#"{{"schema_version":1,"role":"user","content":"{}"}}"#,
        "x".repeat(256)
    );
    let input = format!("{long}\n{SHORT}\n");
    let decoded = decode_jsonl(
        source("alice", "alice-store"),
        TranscriptFormat::MessagesV1,
        input.as_bytes(),
        TranscriptLimits {
            max_record_bytes: SHORT.len(),
            ..TranscriptLimits::default()
        },
        TailPolicy::CompleteSnapshot,
    )?;

    assert_eq!(decoded.gaps.len(), 1);
    assert_eq!(decoded.gaps[0].span.start_byte, 0);
    assert_eq!(decoded.gaps[0].span.end_byte, long.len());
    assert_eq!(decoded.records.len(), 1);
    assert_eq!(decoded.records[0].messages[0].content, "kept");
    assert_eq!(decoded.records[0].span.line, 2);
    Ok(())
}

#[test]
fn gap_diagnostics_do_not_echo_rejected_payloads() -> Result<()> {
    // Synthetic rejected content, not a credential or a live transcript.
    const REJECTED_PAYLOAD_MARKER: &str = "SYNTHETIC_REFUSED_PAYLOAD_MUST_STAY_OUT_OF_DIAGNOSTICS";
    let body = format!("{{\"content\":\"{REJECTED_PAYLOAD_MARKER}\"\n");
    let decoded = decode(body.as_bytes())?;
    assert_eq!(decoded.gaps.len(), 1);
    assert!(decoded.records.is_empty());
    assert!(!serde_json::to_string(&decoded.gaps)?.contains(REJECTED_PAYLOAD_MARKER));
    assert!(!format!("{:?}", decoded.gaps).contains(REJECTED_PAYLOAD_MARKER));
    Ok(())
}

#[test]
fn invalid_zero_limits_fail_before_consuming_any_transcript() {
    let input = br#"{"schema_version":1,"role":"user","content":"synthetic"}"#;
    for limits in [
        TranscriptLimits {
            max_input_bytes: 0,
            ..TranscriptLimits::default()
        },
        TranscriptLimits {
            max_record_bytes: 0,
            ..TranscriptLimits::default()
        },
        TranscriptLimits {
            max_records: 0,
            ..TranscriptLimits::default()
        },
    ] {
        let result = decode_jsonl(
            source("alice", "alice-store"),
            TranscriptFormat::MessagesV1,
            input,
            limits,
            TailPolicy::CompleteSnapshot,
        );
        assert!(result.is_err());
    }
}

#[test]
fn packet_conversion_retains_source_authority_coordinates_and_refusals() -> Result<()> {
    const FIRST: &str = r#"{"schema_version":1,"id":"a","role":"user","content":"accepted","owner":"spoofed","session_id":"spoofed"}"#;
    const FUTURE: &str = r#"{"schema_version":42,"id":"b","role":"assistant","content":"future"}"#;
    let input = format!("{FIRST}\n{FUTURE}\n");
    let decoded = decode(input.as_bytes())?;
    let packet = decoded.conversation_packet();

    assert_eq!(packet.payload.identity.agent_slug, "synthetic-agent");
    assert_eq!(
        packet.payload.identity.external_id.as_deref(),
        Some("caller-session")
    );
    assert_eq!(
        packet.payload.identity.source_path,
        decoded.source.source_path
    );
    assert_eq!(packet.payload.provenance, decoded.source.provenance);
    assert_eq!(packet.payload.messages.len(), 1);
    assert_eq!(packet.payload.messages[0].content, "accepted");
    let metadata = &packet.payload.metadata_json["transcript"];
    assert_eq!(metadata["source"]["owner"], "alice");
    assert_eq!(metadata["source"]["session_id"], "caller-session");
    assert_eq!(metadata["complete"], false);
    assert_eq!(metadata["message_coordinates"][0]["record_ordinal"], 0);
    assert_eq!(metadata["message_coordinates"][0]["span"]["start_byte"], 0);
    assert_eq!(
        metadata["message_coordinates"][0]["span"]["end_byte"],
        FIRST.len()
    );
    assert_eq!(metadata["gaps"][0]["kind"], "unsupported_version");
    assert_eq!(metadata["gaps"][0]["span"]["start_byte"], FIRST.len() + 1);
    Ok(())
}

#[test]
fn all_malformed_input_cannot_grow_an_unbounded_gap_list() -> Result<()> {
    let input = "{]\n".repeat(32);
    let decoded = decode_jsonl(
        source("alice", "alice-store"),
        TranscriptFormat::MessagesV1,
        input.as_bytes(),
        TranscriptLimits {
            max_records: 2,
            ..TranscriptLimits::default()
        },
        TailPolicy::CompleteSnapshot,
    )?;

    assert!(decoded.records.is_empty());
    assert_eq!(decoded.messages().count(), 0);
    assert!(!decoded.is_complete());
    // Two concrete refusals and one explicit range for the unexamined suffix.
    assert_eq!(decoded.gaps.len(), 3);
    assert_eq!(decoded.gaps[0].span.start_byte, 0);
    assert_eq!(decoded.gaps[1].span.start_byte, 3);
    assert_eq!(gap_kind(&decoded, 2)?, "gap_count_limit");
    assert_eq!(decoded.gaps[2].span.start_byte, 6);
    assert_eq!(decoded.gaps[2].span.end_byte, input.len());
    // The next line is framed to distinguish a blank line from new evidence;
    // framing is inspection, but its JSON is not admitted or materialized.
    assert_eq!(decoded.inspected_bytes, 9);
    Ok(())
}

#[test]
fn input_budget_cannot_turn_a_cut_line_into_a_finished_record() -> Result<()> {
    const FIRST: &str = r#"{"schema_version":1,"role":"user","content":"prefix"}"#;
    let input = format!("{FIRST}\n{{\"role\":\"user\",\"content\":\"suffix\"}}\n");
    let decoded = decode_jsonl(
        source("alice", "alice-store"),
        TranscriptFormat::MessagesV1,
        input.as_bytes(),
        TranscriptLimits {
            max_input_bytes: FIRST.len(),
            ..TranscriptLimits::default()
        },
        TailPolicy::CompleteSnapshot,
    )?;

    assert!(decoded.records.is_empty());
    assert!(!decoded.is_complete());
    assert_eq!(decoded.gaps.len(), 1);
    assert_eq!(gap_kind(&decoded, 0)?, "input_limit");
    assert_eq!(decoded.gaps[0].span.start_byte, 0);
    assert_eq!(decoded.gaps[0].span.end_byte, input.len());
    assert_eq!(decoded.gaps[0].span.line, 1);
    Ok(())
}

#[test]
fn exhausted_record_budget_does_not_turn_trailing_whitespace_into_missing_history() -> Result<()> {
    let input = b"{\"schema_version\":1,\"role\":\"user\",\"content\":\"only record\"}\n\n \t\r\n";
    let decoded = decode_jsonl(
        source("alice", "alice-store"),
        TranscriptFormat::MessagesV1,
        input,
        TranscriptLimits {
            max_records: 1,
            ..TranscriptLimits::default()
        },
        TailPolicy::CompleteSnapshot,
    )?;

    assert!(decoded.is_complete());
    assert!(decoded.gaps.is_empty());
    assert_eq!(decoded.records.len(), 1);
    assert_eq!(decoded.messages().count(), 1);
    assert_eq!(decoded.inspected_bytes, input.len());
    Ok(())
}

#[test]
fn unknown_content_blocks_leave_explicit_refusal_and_original_evidence() -> Result<()> {
    let row = json!({
        "schema_version": 1,
        "id": "mixed-blocks",
        "role": "assistant",
        "content": [
            {"type": "text", "text": "known prefix"},
            {"type": "future-v9-block", "bytes": "synthetic future payload"},
            {"type": "text", "text": "known suffix"}
        ]
    });
    let input = format!("{row}\n");
    let decoded = decode(input.as_bytes())?;

    assert!(!decoded.is_complete());
    assert_eq!(decoded.records.len(), 1);
    assert_eq!(decoded.records[0].raw, row);
    assert_eq!(decoded.messages().count(), 0);
    assert_eq!(decoded.gaps.len(), 1);
    assert_eq!(gap_kind(&decoded, 0)?, "unsupported_content");
    assert_eq!(decoded.gaps[0].span, decoded.records[0].span);
    Ok(())
}

#[test]
fn invalid_optional_identifiers_cannot_silently_become_anonymous_messages() -> Result<()> {
    for field in ["id", "parent_id"] {
        for value in [json!(""), json!(7), json!(false), json!([]), json!({})] {
            let mut row = json!({
                "schema_version": 1,
                "role": "user",
                "content": "synthetic identity evidence"
            });
            row[field] = value;
            let input = format!("{row}\n");
            let decoded = decode(input.as_bytes())?;

            assert!(!decoded.is_complete(), "accepted invalid {field}: {row}");
            assert_eq!(decoded.records.len(), 1);
            assert_eq!(decoded.records[0].raw, row);
            assert_eq!(decoded.messages().count(), 0);
            assert_eq!(decoded.gaps.len(), 1);
            assert_eq!(gap_kind(&decoded, 0)?, "invalid_message");
            assert_eq!(decoded.gaps[0].span, decoded.records[0].span);
        }
    }

    // Explicit null and omission both mean that the caller supplied no ID.
    for row in [
        json!({"role": "user", "content": "anonymous"}),
        json!({"id": null, "parent_id": null, "role": "user", "content": "anonymous"}),
    ] {
        let decoded = decode(format!("{row}\n").as_bytes())?;
        assert!(decoded.is_complete());
        assert_eq!(decoded.messages().count(), 1);
        assert_eq!(decoded.records[0].native_id, None);
        assert_eq!(decoded.records[0].parent_id, None);
    }
    Ok(())
}

#[test]
fn codex_boundary_does_not_inherit_the_indexers_tool_output_truncation() -> Result<()> {
    let output = format!(
        "{}\nSYNTHETIC UNTRUNCATED TAIL",
        "雪".repeat(128 * 1024 + 7)
    );
    let rows = [
        json!({
            "type": "response_item",
            "payload": {
                "type": "function_call_output",
                "call_id": "synthetic-tool-call",
                "output": output
            }
        }),
        json!({
            "type": "event_msg",
            "payload": {
                "type": "tool_result",
                "call_id": "synthetic-tool-call",
                "output": output
            }
        }),
    ];
    for row in rows {
        let input = format!("{row}\n");
        let decoded = decode_jsonl(
            source("alice", "alice-store"),
            TranscriptFormat::Codex,
            input.as_bytes(),
            TranscriptLimits::default(),
            TailPolicy::CompleteSnapshot,
        )?;

        assert!(decoded.is_complete());
        assert_eq!(decoded.records.len(), 1);
        assert_eq!(decoded.records[0].raw, row);
        let messages: Vec<_> = decoded.messages().collect();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "tool");
        assert!(messages[0].content.ends_with(&output));
        assert_eq!(messages[0].content.matches('雪').count(), 128 * 1024 + 7);
        assert!(!messages[0].content.contains("[truncated"));
        assert_eq!(
            messages[0].extra["payload"]["call_id"],
            "synthetic-tool-call"
        );

        // Packet consumers do not receive record.raw, so preservation must
        // hold in the projected message as well as in the decoding envelope.
        let packet = decoded.conversation_packet();
        assert_eq!(packet.payload.messages.len(), 1);
        assert!(packet.payload.messages[0].content.ends_with(&output));
        assert_eq!(packet.payload.metadata_json["transcript"]["complete"], true);
    }
    Ok(())
}

#[test]
fn explicit_boundary_schema_drift_is_refused_in_every_native_envelope() -> Result<()> {
    let cases = [
        (
            TranscriptFormat::ClaudeCode,
            json!({
                "type": "assistant",
                "uuid": "synthetic-claude-record",
                "message": {"role": "assistant", "content": "native text"}
            }),
        ),
        (
            TranscriptFormat::Codex,
            json!({
                "type": "response_item",
                "payload": {"type": "message", "role": "assistant", "content": "native text"}
            }),
        ),
        (
            TranscriptFormat::PiAgent,
            json!({
                "type": "message",
                "id": "synthetic-pi-record",
                "message": {"role": "assistant", "content": "native text"}
            }),
        ),
        (
            TranscriptFormat::Omp,
            json!({
                "type": "message",
                "id": "synthetic-omp-record",
                "message": {"role": "assistant", "content": "native text"}
            }),
        ),
    ];

    for (format, row) in cases {
        for version in [json!(2), json!("1"), json!(null), json!(1.5)] {
            let mut future = row.clone();
            future["schema_version"] = version;
            let input = format!("{future}\n");
            let decoded = decode_jsonl(
                source("alice", "alice-store"),
                format,
                input.as_bytes(),
                TranscriptLimits::default(),
                TailPolicy::CompleteSnapshot,
            )?;

            assert!(!decoded.is_complete(), "accepted {format:?}: {future}");
            assert_eq!(decoded.records.len(), 1);
            assert_eq!(decoded.records[0].raw, future);
            assert_eq!(decoded.messages().count(), 0);
            assert_eq!(decoded.gaps.len(), 1);
            assert_eq!(gap_kind(&decoded, 0)?, "unsupported_version");
            assert_eq!(decoded.gaps[0].span, decoded.records[0].span);
        }

        // Explicit v1 and the caller-selected unversioned envelope both work.
        let mut versioned = row.clone();
        versioned["schema_version"] = json!(1);
        for accepted in [row, versioned] {
            let input = format!("{accepted}\n");
            let decoded = decode_jsonl(
                source("alice", "alice-store"),
                format,
                input.as_bytes(),
                TranscriptLimits::default(),
                TailPolicy::CompleteSnapshot,
            )?;
            assert!(decoded.is_complete());
            assert_eq!(decoded.messages().count(), 1);
            assert_eq!(decoded.messages().next().unwrap().content, "native text");
        }
    }
    Ok(())
}

#[test]
fn malformed_session_identity_cannot_bypass_or_clear_a_provider_version_fence() -> Result<()> {
    let rows = [
        json!({"type": "session", "version": 99, "id": 7}),
        json!({"type": "message", "id": "future-1", "message": {"role": "user", "content": "future schema"}}),
        json!({"type": "session", "version": 3, "id": false}),
        json!({"type": "message", "id": "future-2", "message": {"role": "user", "content": "still fenced"}}),
        json!({"type": "session", "version": 3, "id": "known-session"}),
        json!({"type": "message", "id": "known", "message": {"role": "user", "content": "admitted after valid header"}}),
    ];
    let input = rows
        .iter()
        .map(|row| format!("{row}\n"))
        .collect::<String>();
    for format in [TranscriptFormat::PiAgent, TranscriptFormat::Omp] {
        let decoded = decode_jsonl(
            source("alice", "alice-store"),
            format,
            input.as_bytes(),
            TranscriptLimits::default(),
            TailPolicy::CompleteSnapshot,
        )?;

        assert!(!decoded.is_complete());
        assert_eq!(decoded.records.len(), rows.len());
        assert_eq!(decoded.gaps.len(), 4);
        assert_eq!(gap_kind(&decoded, 0)?, "unsupported_version");
        assert_eq!(gap_kind(&decoded, 1)?, "unsupported_version");
        assert_eq!(gap_kind(&decoded, 2)?, "invalid_message");
        assert_eq!(gap_kind(&decoded, 3)?, "unsupported_version");
        for (index, gap) in decoded.gaps.iter().enumerate() {
            assert_eq!(gap.span, decoded.records[index].span);
            assert_eq!(decoded.records[index].raw, rows[index]);
        }
        let messages: Vec<_> = decoded.messages().collect();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "admitted after valid header");
        assert_eq!(messages[0].idx, 0);
    }
    Ok(())
}

#[test]
fn equal_records_with_reordered_nested_object_keys_are_marked_as_duplicates() -> Result<()> {
    const FIRST: &str = r#"{"id":"same-record","role":"user","content":"same content","metadata":{"alpha":1,"beta":{"left":true,"right":"value"}}}"#;
    const SECOND: &str = r#"{"metadata":{"beta":{"right":"value","left":true},"alpha":1},"content":"same content","role":"user","id":"same-record"}"#;
    let first: Value = serde_json::from_str(FIRST)?;
    let second: Value = serde_json::from_str(SECOND)?;
    assert_eq!(first, second);
    let input = format!("{FIRST}\n{SECOND}\n");
    let decoded = decode(input.as_bytes())?;

    assert!(decoded.is_complete());
    assert_eq!(decoded.records.len(), 2);
    assert_eq!(decoded.messages().count(), 2);
    assert_eq!(decoded.records[0].duplicate_of, None);
    assert_eq!(decoded.records[1].duplicate_of, Some(0));
    assert_eq!(decoded.records[0].raw, first);
    assert_eq!(decoded.records[1].raw, second);
    assert_eq!(
        serde_json::to_string(&decoded.records[0].raw)?,
        serde_json::to_string(&first)?
    );
    assert_eq!(
        serde_json::to_string(&decoded.records[1].raw)?,
        serde_json::to_string(&second)?
    );
    Ok(())
}

#[test]
fn equal_signed_zero_records_are_duplicates_without_rewriting_raw_numbers() -> Result<()> {
    const FIRST: &str = r#"{"id":"signed-zero","role":"user","content":"same content","metadata":{"nested":[{"number":-0.0}]}}"#;
    const SECOND: &str = r#"{"id":"signed-zero","role":"user","content":"same content","metadata":{"nested":[{"number":0.0}]}}"#;
    let first: Value = serde_json::from_str(FIRST)?;
    let second: Value = serde_json::from_str(SECOND)?;
    assert_eq!(first["metadata"]["nested"][0]["number"], Value::from(0.0));
    assert_eq!(first, second);
    let input = format!("{FIRST}\n{SECOND}\n");
    let decoded = decode(input.as_bytes())?;

    assert!(decoded.is_complete());
    assert_eq!(decoded.records.len(), 2);
    assert_eq!(decoded.messages().count(), 2);
    assert_eq!(decoded.records[0].duplicate_of, None);
    assert_eq!(decoded.records[1].duplicate_of, Some(0));
    assert_eq!(decoded.records[0].raw, first);
    assert_eq!(decoded.records[1].raw, second);
    assert!(
        decoded.records[0].raw["metadata"]["nested"][0]["number"]
            .as_f64()
            .unwrap()
            .is_sign_negative()
    );
    assert!(
        !decoded.records[1].raw["metadata"]["nested"][0]["number"]
            .as_f64()
            .unwrap()
            .is_sign_negative()
    );
    Ok(())
}

//! Consumer coverage for the explicit native transcript adapters. Inputs are
//! supplied bytes; source labels intentionally do not name readable files.

use coding_agent_search::connectors::transcript::{
    DecodedTranscript, TailPolicy, TranscriptFormat, TranscriptGapKind, TranscriptLimits,
    TranscriptSource, decode_jsonl,
};
use coding_agent_search::model::conversation_packet::ConversationPacketProvenance;
use serde_json::{Value, json};

fn decode(format: TranscriptFormat, records: &[Value]) -> DecodedTranscript {
    let mut bytes = Vec::new();
    for record in records {
        serde_json::to_writer(&mut bytes, record).expect("serialize fixture");
        bytes.push(b'\n');
    }
    decode_jsonl(
        TranscriptSource {
            provider: match format {
                TranscriptFormat::ClaudeCode => "claude_code",
                TranscriptFormat::Codex => "codex",
                TranscriptFormat::PiAgent => "pi_agent",
                TranscriptFormat::Omp => "omp",
                _ => "messages_v1",
            }
            .to_owned(),
            source_path: "memory://transcript-adapter-test/unreadable".to_owned(),
            session_id: Some("caller-session".to_owned()),
            owner: Some("caller-owner".to_owned()),
            provenance: ConversationPacketProvenance {
                source_id: "caller-source".to_owned(),
                origin_kind: "remote".to_owned(),
                origin_host: Some("caller-host".to_owned()),
            },
        },
        format,
        &bytes,
        TranscriptLimits::default(),
        TailPolicy::CompleteSnapshot,
    )
    .expect("valid caller configuration")
}

#[test]
fn claude_mixed_tool_results_keep_block_order_ids_and_error_provenance() {
    let decoded = decode(
        TranscriptFormat::ClaudeCode,
        &[
            json!({
                "type": "user", "uuid": "u2", "parentUuid": "a1",
                "owner": "record-owner", "sessionId": "record-session",
                "version": "99.4.1",
                "message": {"role": "user", "author": "human", "content": [
                    {"type": "text", "text": "before result"},
                    {"type": "tool_result", "tool_use_id": "call-1", "is_error": true,
                        "content": [{"type": "text", "text": "command failed"}]},
                    {"type": "text", "text": "after result"}
                ]}
            }),
            json!({
                "type": "assistant", "uuid": "a3", "parentUuid": "u2",
                "message": {"role": "assistant", "model": "claude-test", "content": [
                    {"type": "tool_use", "id": "call-2", "name": "Read",
                        "input": {"file_path": "src/main.rs"}}
                ]}
            }),
        ],
    );
    assert!(decoded.is_complete());
    assert_eq!(decoded.records[0].native_id.as_deref(), Some("u2"));
    assert_eq!(decoded.records[0].parent_id.as_deref(), Some("a1"));
    let messages = decoded.messages().collect::<Vec<_>>();
    assert_eq!(
        messages.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
        ["user", "tool", "user", "assistant"]
    );
    assert_eq!(messages[0].content, "before result");
    assert_eq!(messages[1].content, "command failed");
    assert_eq!(messages[2].content, "after result");
    assert_eq!(messages[1].extra["tool_use_id"], "call-1");
    assert_eq!(messages[1].extra["is_error"], true);
    assert_eq!(messages[3].author.as_deref(), Some("claude-test"));
    assert_eq!(
        messages[3].invocations[0].call_id.as_deref(),
        Some("call-2")
    );
    assert_eq!(
        messages[3].invocations[0].arguments.as_ref().unwrap()["file_path"],
        "src/main.rs"
    );
    assert_eq!(
        messages.iter().map(|m| m.idx).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    assert_eq!(decoded.source.owner.as_deref(), Some("caller-owner"));
    assert_eq!(decoded.source.session_id.as_deref(), Some("caller-session"));
}

#[test]
fn claude_extended_thinking_reuses_shared_text_projection_and_keeps_signature() {
    let decoded = decode(
        TranscriptFormat::ClaudeCode,
        &[json!({"type":"assistant", "uuid":"thinking-1", "message":{
            "role":"assistant", "model":"claude-test", "content":[
                {"type":"text", "text":"before"},
                {"type":"thinking", "thinking":"inspect the boundary", "signature":"opaque-signature"},
                {"type":"text", "text":"after"}
            ]
        }})],
    );
    assert!(decoded.is_complete());
    let messages = decoded.messages().collect::<Vec<_>>();
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0].content,
        "before\n[Thinking] inspect the boundary\nafter"
    );
    assert_eq!(
        messages[0].extra["message"]["content"][1]["signature"],
        "opaque-signature"
    );
    assert_eq!(
        decoded.records[0].raw["message"]["content"][1]["signature"],
        "opaque-signature"
    );
}

#[test]
fn codex_custom_input_stays_literal_and_cli_version_is_opaque() {
    let literal = "  {\"looks\":\"json\"}\n";
    let decoded = decode(
        TranscriptFormat::Codex,
        &[
            json!({"type":"session_meta", "payload":{
                "id":"record-session", "cli_version":"999.42.1", "owner":"record-owner"
            }}),
            json!({"type":"event_msg", "payload":{"type":"user_message", "message":"fix the parser"}}),
            json!({"type":"response_item", "payload":{
                "type":"custom_tool_call", "id":"item-1", "call_id":"call-1",
                "name":"apply_patch", "input":literal
            }}),
            json!({"type":"response_item", "payload":{
                "type":"function_call_output", "call_id":"call-1", "output":"patch accepted"
            }}),
            json!({"type":"response_item", "payload":{
                "type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"done"}]
            }}),
        ],
    );
    assert!(decoded.is_complete());
    assert!(decoded.records[0].messages.is_empty());
    let messages = decoded.messages().collect::<Vec<_>>();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0].role, "user");
    assert_eq!(
        messages[1].invocations[0].arguments,
        Some(Value::String(literal.into()))
    );
    assert!(messages[1].content.ends_with(literal));
    assert_eq!(decoded.records[2].native_id.as_deref(), Some("item-1"));
    assert_eq!(messages[2].role, "tool");
    assert!(messages[2].content.contains("patch accepted"));
    assert_eq!(messages[3].content, "done");
    assert_eq!(decoded.source.session_id.as_deref(), Some("caller-session"));
}

#[test]
fn codex_custom_tool_results_keep_call_identity_order_and_physical_coordinates() {
    let records = [
        json!({
            "type": "response_item",
            "payload": {
                "type": "custom_tool_call", "id": "custom-input", "call_id": "patch-call",
                "name": "apply_patch", "input": "*** Begin Patch\n*** End Patch"
            }
        }),
        json!({
            "type": "response_item",
            "payload": {
                "type": "custom_tool_call_output", "id": "custom-output",
                "call_id": "patch-call", "output": "  patch accepted 🦀\n"
            }
        }),
    ];
    let decoded = decode(TranscriptFormat::Codex, &records);
    assert!(decoded.is_complete());
    assert_eq!(decoded.records.len(), 2);
    let messages = decoded.messages().collect::<Vec<_>>();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, "assistant");
    assert_eq!(messages[1].role, "tool");
    assert_eq!(
        messages[0].invocations[0].call_id.as_deref(),
        Some("patch-call")
    );
    assert_eq!(messages[1].extra["payload"]["call_id"], "patch-call");
    assert_eq!(messages[1].idx, 1);
    assert_eq!(
        messages[1].content,
        "[Tool output: patch-call]\n  patch accepted 🦀\n"
    );
    assert_eq!(
        decoded.records[1].native_id.as_deref(),
        Some("custom-output")
    );
    assert_eq!(decoded.records[1].raw, records[1]);
    let start = serde_json::to_vec(&records[0]).unwrap().len() + 1;
    assert_eq!(decoded.records[1].span.start_byte, start);
    assert_eq!(
        decoded.records[1].span.end_byte,
        start + serde_json::to_vec(&records[1]).unwrap().len()
    );
    assert_eq!(decoded.records[1].span.line, 2);
    assert_eq!(decoded.source.owner.as_deref(), Some("caller-owner"));
    assert_eq!(decoded.source.session_id.as_deref(), Some("caller-session"));
    let packet = decoded.conversation_packet();
    assert_eq!(packet.payload.messages[1].role, "tool");
    assert_eq!(
        packet.payload.metadata_json["transcript"]["message_coordinates"][1]["span"],
        serde_json::to_value(decoded.records[1].span).unwrap()
    );
}

#[test]
fn codex_structured_tool_outputs_preserve_text_item_order_and_empty_items() {
    for payload_type in ["function_call_output", "custom_tool_call_output"] {
        let record = json!({
            "type": "response_item",
            "payload": {
                "type": payload_type, "id": "structured-output", "call_id": "structured-call",
                "output": [
                    {"type": "input_text", "text": "  first\n"},
                    {"type": "input_text", "text": ""},
                    {"type": "input_text", "text": "🦀 last  "}
                ]
            }
        });
        let decoded = decode(TranscriptFormat::Codex, std::slice::from_ref(&record));
        assert!(decoded.is_complete());
        let messages = decoded.messages().collect::<Vec<_>>();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "tool");
        assert_eq!(
            messages[0].content,
            "[Tool output: structured-call]\n  first\n\n\n🦀 last  "
        );
        assert_eq!(
            decoded.records[0].native_id.as_deref(),
            Some("structured-output")
        );
        assert_eq!(messages[0].extra, record);
        assert_eq!(decoded.records[0].raw, record);
    }
}

#[test]
fn codex_mixed_tool_output_keeps_unprojected_evidence_and_an_exact_gap() {
    for payload_type in ["function_call_output", "custom_tool_call_output"] {
        let record = json!({
            "type": "response_item",
            "payload": {
                "type": payload_type, "id": "multimodal-output", "call_id": "mixed-call",
                "output": [
                    {"type": "input_text", "text": "text before unprojected image"},
                    {"type": "input_image", "image_url": "data:image/png;base64,synthetic"}
                ]
            }
        });
        let decoded = decode(TranscriptFormat::Codex, std::slice::from_ref(&record));
        assert!(!decoded.is_complete());
        assert_eq!(decoded.records.len(), 1);
        assert_eq!(decoded.records[0].raw, record);
        assert_eq!(decoded.messages().count(), 0);
        assert_eq!(decoded.gaps.len(), 1);
        assert_eq!(decoded.gaps[0].kind, TranscriptGapKind::UnsupportedRecord);
        assert_eq!(decoded.gaps[0].span, decoded.records[0].span);
        assert!(
            !serde_json::to_string(&decoded.gaps)
                .unwrap()
                .contains("synthetic")
        );
        let packet = decoded.conversation_packet();
        assert!(packet.payload.messages.is_empty());
        assert_eq!(
            packet.payload.metadata_json["transcript"]["complete"],
            false
        );
    }
}

#[test]
fn pi_and_omp_keep_all_branches_in_file_order_and_independent_provider_identity() {
    for format in [TranscriptFormat::PiAgent, TranscriptFormat::Omp] {
        let decoded = decode(
            format,
            &[
                json!({"type":"session", "version":3, "id":"native-session", "provider":"other-provider"}),
                json!({"type":"model_change", "id":"model-1", "parentId":null, "modelId":"test-model"}),
                json!({"type":"message", "id":"u1", "parentId":"model-1", "message":{"role":"user", "content":"inspect"}}),
                json!({"type":"message", "id":"a1", "parentId":"u1", "message":{
                    "role":"assistant", "model":"explicit-model", "content":[
                        {"type":"thinking", "thinking":"check input"},
                        {"type":"toolCall", "id":"call-1", "name":"bash", "arguments":{"command":"pwd"}}
                    ]
                }}),
                json!({"type":"compaction", "id":"c1", "parentId":"a1", "summary":"compact context"}),
                json!({"type":"branch_summary", "id":"b1", "parentId":"u1", "summary":"other branch"}),
                json!({"type":"message", "id":"t1", "parentId":"a1", "message":{
                    "role":"toolResult", "toolCallId":"call-1", "content":[{"type":"text", "text":"/repo"}]
                }}),
            ],
        );
        assert!(decoded.is_complete());
        assert_eq!(decoded.records.len(), 7);
        assert_eq!(decoded.records[5].parent_id.as_deref(), Some("u1"));
        let messages = decoded.messages().collect::<Vec<_>>();
        assert_eq!(
            messages.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
            ["user", "assistant", "system", "system", "tool"]
        );
        assert_eq!(messages[1].author.as_deref(), Some("explicit-model"));
        assert_eq!(
            messages[1].invocations[0].call_id.as_deref(),
            Some("call-1")
        );
        assert!(messages[1].content.contains("[Thinking] check input"));
        assert_eq!(messages[3].content, "[branch summary] other branch");
        assert_eq!(messages[4].content, "/repo");
        assert_eq!(
            decoded.source.provider,
            if format == TranscriptFormat::Omp {
                "omp"
            } else {
                "pi_agent"
            }
        );
    }
}

#[test]
fn unsupported_pi_version_fences_dependent_records_until_a_known_header() {
    let decoded = decode(
        TranscriptFormat::PiAgent,
        &[
            json!({"type":"session", "version":99, "id":"future-session"}),
            json!({"type":"message", "id":"future", "message":{"role":"user", "content":"untrusted shape"}}),
            json!({"type":"session", "version":1, "id":"known-session"}),
            json!({"type":"message", "id":"known", "message":{"role":"user", "content":"known shape"}}),
        ],
    );
    assert!(!decoded.is_complete());
    assert_eq!(decoded.records.len(), 4);
    assert_eq!(decoded.gaps.len(), 2);
    assert!(
        decoded
            .gaps
            .iter()
            .all(|gap| gap.kind == TranscriptGapKind::UnsupportedVersion)
    );
    assert_eq!(decoded.gaps[0].span, decoded.records[0].span);
    assert_eq!(decoded.gaps[1].span, decoded.records[1].span);
    assert_eq!(
        decoded
            .messages()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>(),
        ["known shape"]
    );
    assert_eq!(decoded.records[0].raw["version"], 99);
}

#[test]
fn unknown_native_content_is_positioned_evidence_and_does_not_silently_project() {
    for (format, record) in [
        (
            TranscriptFormat::ClaudeCode,
            json!({"type":"assistant", "message":{
                "role":"assistant", "content":[{"type":"text", "text":"known"}, {"type":"future_block", "secret":"sentinel"}]
            }}),
        ),
        (
            TranscriptFormat::Codex,
            json!({"type":"response_item", "payload":{
                "type":"message", "role":"assistant", "content":[{"type":"future_block", "secret":"sentinel"}]
            }}),
        ),
        (
            TranscriptFormat::Omp,
            json!({"type":"message", "message":{
                "role":"assistant", "content":[{"type":"future_block", "secret":"sentinel"}]
            }}),
        ),
    ] {
        let decoded = decode(format, std::slice::from_ref(&record));
        assert_eq!(decoded.records[0].raw, record);
        assert_eq!(decoded.messages().count(), 0);
        assert_eq!(decoded.gaps[0].kind, TranscriptGapKind::UnsupportedContent);
        assert_eq!(decoded.gaps[0].span, decoded.records[0].span);
        assert!(
            !serde_json::to_string(&decoded.gaps)
                .unwrap()
                .contains("sentinel")
        );
    }
}

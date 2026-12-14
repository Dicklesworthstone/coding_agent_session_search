//! Pure Codex record projection shared by rollout enrichment and caller-owned
//! transcript decoding. This module performs no discovery or filesystem reads.

use std::borrow::Cow;

use serde_json::Value;

use super::{NormalizedMessage, parse_timestamp};

pub(super) const MAX_INDEXED_TOOL_OUTPUT_CHARS: usize = 128 * 1024;

#[derive(Clone, Copy)]
enum ToolOutputPolicy {
    IndexBudget,
    Preserve,
}

pub(crate) fn modern_codex_message(raw: &Value) -> Option<NormalizedMessage> {
    project_modern_codex_message(raw, ToolOutputPolicy::IndexBudget)
}

/// Project caller-admitted bytes without the indexer's display-text ceiling.
/// The transcript boundary applies input and record byte limits before calling
/// this function; complete tool output, including whitespace, remains evidence.
pub(crate) fn modern_codex_message_unbounded(raw: &Value) -> Option<NormalizedMessage> {
    project_modern_codex_message(raw, ToolOutputPolicy::Preserve)
}

fn project_modern_codex_message(
    raw: &Value,
    output_policy: ToolOutputPolicy,
) -> Option<NormalizedMessage> {
    let entry_type = raw.get("type").and_then(Value::as_str)?;
    let payload = raw.get("payload")?;
    let created_at = raw.get("timestamp").and_then(parse_timestamp);

    match entry_type {
        "response_item" => response_item_message(payload, created_at, raw, output_policy),
        "event_msg" => event_message(payload, created_at, raw, output_policy),
        _ => None,
    }
}

fn response_item_message(
    payload: &Value,
    created_at: Option<i64>,
    raw: &Value,
    output_policy: ToolOutputPolicy,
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
        Some("function_call_output" | "custom_tool_call_output") => {
            let output = tool_output_text(payload.get("output")?)?;
            let call_id = payload.get("call_id").and_then(Value::as_str);
            Some(normalized_message(
                "tool".to_string(),
                None,
                created_at,
                tool_output_content(call_id, output.as_ref(), output_policy),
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
    output_policy: ToolOutputPolicy,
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
                tool_output_content(call_id, output, output_policy),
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

/// Function and custom tools share the native output wire format: a string or
/// an ordered array of content items. Preserve text boundaries and whitespace;
/// the caller's existing output policy decides whether to apply an index cap.
/// An unsupported item refuses the whole text projection rather than silently
/// dropping an image, audio item or future content kind from a mixed result.
fn tool_output_text(output: &Value) -> Option<Cow<'_, str>> {
    if let Some(text) = output.as_str() {
        return Some(Cow::Borrowed(text));
    }
    let parts = output
        .as_array()?
        .iter()
        .map(|item| {
            if item.get("type").and_then(Value::as_str) != Some("input_text") {
                return None;
            }
            item.get("text").and_then(Value::as_str)
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Cow::Owned(parts.join("\n")))
}

fn tool_output_content(
    call_id: Option<&str>,
    output: &str,
    output_policy: ToolOutputPolicy,
) -> String {
    let label = call_id.map_or_else(
        || "[Tool output]".to_string(),
        |id| format!("[Tool output: {id}]"),
    );
    let output = match output_policy {
        ToolOutputPolicy::IndexBudget => truncate_tool_output(output.trim()),
        ToolOutputPolicy::Preserve => output.to_owned(),
    };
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn indexing_keeps_its_budget_while_transcript_projection_preserves_tool_output() {
        let output = format!("  {}\n", "🦀".repeat(MAX_INDEXED_TOOL_OUTPUT_CHARS + 1));
        for (entry_type, payload_type, output_key) in [
            ("response_item", "function_call_output", "output"),
            ("response_item", "custom_tool_call_output", "output"),
            ("event_msg", "tool_result", "result"),
        ] {
            let raw = json!({
                "type": entry_type,
                "payload": {"type": payload_type, "call_id": "call-1", output_key: &output}
            });
            let indexed = modern_codex_message(&raw).expect("indexed tool output");
            let transcript = modern_codex_message_unbounded(&raw).expect("complete tool output");
            assert_eq!(
                indexed.content,
                format!(
                    "[Tool output: call-1]\n{}\n[truncated 1 additional chars from tool output]",
                    "🦀".repeat(MAX_INDEXED_TOOL_OUTPUT_CHARS)
                )
            );
            assert_eq!(
                transcript.content,
                format!("[Tool output: call-1]\n{output}")
            );
            assert_eq!(indexed.extra, raw);
            assert_eq!(transcript.extra, raw);
        }
    }

    #[test]
    fn structured_tool_output_uses_the_index_budget_and_preserves_transcript_text() {
        let first = "🦀".repeat(MAX_INDEXED_TOOL_OUTPUT_CHARS);
        for payload_type in ["function_call_output", "custom_tool_call_output"] {
            let raw = json!({
                "type": "response_item",
                "payload": {
                    "type": payload_type,
                    "call_id": "structured-call",
                    "output": [
                        {"type": "input_text", "text": format!("  {first}")},
                        {"type": "input_text", "text": "trailing\n"}
                    ]
                }
            });
            let indexed = modern_codex_message(&raw).expect("indexed structured output");
            let transcript =
                modern_codex_message_unbounded(&raw).expect("complete structured output");
            assert_eq!(
                indexed.content,
                format!(
                    "[Tool output: structured-call]\n{first}\n[truncated 9 additional chars from tool output]"
                )
            );
            assert_eq!(
                transcript.content,
                format!("[Tool output: structured-call]\n  {first}\ntrailing\n")
            );
            assert_eq!(indexed.role, "tool");
            assert_eq!(transcript.role, "tool");
            assert_eq!(indexed.extra, raw);
            assert_eq!(transcript.extra, raw);
        }
    }

    #[test]
    fn unsupported_structured_tool_output_is_not_partially_projected() {
        let outputs = [
            json!([
                {"type": "input_text", "text": "before image"},
                {"type": "input_image", "image_url": "data:image/png;base64,synthetic"}
            ]),
            json!([
                {"type": "input_text", "text": "before audio"},
                {"type": "input_audio", "audio_url": "synthetic-audio"}
            ]),
            json!([{ "type": "future_output", "text": "unknown semantics" }]),
            json!([{ "type": "input_text", "text": 7 }]),
            json!(["not a native content item"]),
            json!({"text": "not a native output body"}),
            Value::Null,
        ];
        for payload_type in ["function_call_output", "custom_tool_call_output"] {
            for output in &outputs {
                let raw = json!({
                    "type": "response_item",
                    "payload": {"type": payload_type, "output": output}
                });
                assert!(modern_codex_message(&raw).is_none());
                assert!(modern_codex_message_unbounded(&raw).is_none());
            }
        }
    }

    #[test]
    fn empty_structured_tool_output_is_a_complete_tool_result() {
        for payload_type in ["function_call_output", "custom_tool_call_output"] {
            let raw = json!({
                "type": "response_item",
                "payload": {"type": payload_type, "call_id": "empty-call", "output": []}
            });
            let output = modern_codex_message_unbounded(&raw).expect("empty content-item output");
            assert_eq!(output.role, "tool");
            assert_eq!(output.content, "[Tool output: empty-call]");
            assert_eq!(output.extra, raw);
        }
    }

    #[test]
    fn whitespace_only_tool_output_remains_evidence_in_transcript_projection() {
        let raw = json!({
            "type": "response_item",
            "payload": {"type": "function_call_output", "output": " \t\n"}
        });
        assert_eq!(
            modern_codex_message(&raw).expect("indexed output").content,
            "[Tool output]"
        );
        assert_eq!(
            modern_codex_message_unbounded(&raw)
                .expect("complete output")
                .content,
            "[Tool output]\n \t\n"
        );
    }
}

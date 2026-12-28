//! Connector for Antigravity (agy) session logs.
//!
//! Parsing lives in `franken_agent_detection::connectors::antigravity`.
//! The pinned reader discovers conversation directories, so an explicitly
//! selected primary transcript needs the same single-conversation scope.

use std::borrow::Cow;
use std::path::Path;

use anyhow::Result;
use franken_agent_detection::connectors::SourceScanHooks;
use regex::Regex;
use serde_json::{Value, json};

use super::{
    Connector, DetectionResult, DiscoveredSourceFile, NormalizedConversation, ScanContext,
};

#[derive(Default)]
pub struct AntigravityConnector {
    inner: franken_agent_detection::AntigravityConnector,
}

impl AntigravityConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            inner: franken_agent_detection::AntigravityConnector::new(),
        }
    }
}

/// Select the directory owning this exact primary transcript. Never widen a
/// database, fuller transcript, arbitrary JSONL file, or missing path to its
/// parent: doing so could import a different source than the caller selected.
fn transcript_conversation_dir(path: &Path) -> Option<&Path> {
    if path.file_name()? != "transcript.jsonl" || !path.is_file() {
        return None;
    }
    let logs = path
        .parent()
        .filter(|dir| dir.file_name().is_some_and(|name| name == "logs"))?;
    let generated = logs.parent().filter(|dir| {
        dir.file_name()
            .is_some_and(|name| name == ".system_generated")
    })?;
    generated.parent()
}

fn selected_context(ctx: &ScanContext) -> Cow<'_, ScanContext> {
    if !ctx
        .scan_roots
        .iter()
        .any(|root| transcript_conversation_dir(&root.path).is_some())
    {
        return Cow::Borrowed(ctx);
    }
    let mut selected = ctx.clone();
    for root in &mut selected.scan_roots {
        if let Some(conversation_dir) = transcript_conversation_dir(&root.path) {
            root.path = conversation_dir.to_path_buf();
        }
    }
    Cow::Owned(selected)
}

/// Turn raw transcript steps, in place, into the `role` and `content` records
/// that every export except a verbatim copy reads.
///
/// A step names its author through `type` and `source`. Exports look for a
/// role, so they dropped every step and wrote only a title (GH #624). Roles,
/// order and text follow the connector, so a transcript exported from disk
/// reads like the same session exported from the archive. A step with nothing
/// to show, and a record that is not a step, stays as it was.
pub(crate) fn steps_to_export_records(records: &mut [Value]) {
    if !records.iter().any(is_step) {
        return;
    }
    records.sort_by_key(|record| {
        record
            .get("step_index")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX)
    });
    for record in records.iter_mut().filter(|record| is_step(record)) {
        if let Some(exported) = step_to_export_record(record) {
            *record = exported;
        }
    }
}

pub(crate) fn is_step(record: &Value) -> bool {
    record.get("step_index").is_some_and(Value::is_number)
        && record.get("source").is_some_and(Value::is_string)
        && record.get("type").is_some_and(Value::is_string)
        && ["role", "message", "payload"]
            .iter()
            .all(|field| record.get(field).is_none())
}

/// Whether a converted step, or the metadata the connector archives with one,
/// is text the harness injected rather than part of the conversation.
pub(crate) fn is_injected_notice(record: &Value) -> bool {
    matches!(
        record.get("agy_type").and_then(Value::as_str),
        Some("EPHEMERAL_MESSAGE" | "SYSTEM_MESSAGE")
    )
}

fn step_to_export_record(step: &Value) -> Option<Value> {
    let field = |name: &str| step.get(name).and_then(Value::as_str).unwrap_or_default();
    let step_type = field("type");
    let role = match step_type {
        "CONVERSATION_HISTORY" => return None,
        "USER_INPUT" => "user",
        "PLANNER_RESPONSE" => "assistant",
        "EPHEMERAL_MESSAGE" | "SYSTEM_MESSAGE" => "system",
        _ if field("source") == "MODEL" => "tool",
        _ => "system",
    };
    let text = match role {
        "user" => user_request(field("content")),
        _ => field("content").to_string(),
    };
    let calls = step
        .get("tool_calls")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    if text.trim().is_empty() && calls.is_empty() {
        return None;
    }
    let content = if calls.is_empty() {
        Value::from(text)
    } else {
        let mut blocks = Vec::with_capacity(calls.len() + 1);
        if !text.trim().is_empty() {
            blocks.push(json!({"type": "text", "text": text}));
        }
        blocks.extend(calls.iter().map(|call| tool_use_block(call, step_type)));
        Value::from(blocks)
    };
    let mut record = json!({"role": role, "content": content, "agy_type": step_type});
    if let Some(created_at) = step.get("created_at") {
        record["timestamp"] = created_at.clone();
    }
    Some(record)
}

/// The prompt without the metadata and settings blocks agy appends to it.
fn user_request(content: &str) -> String {
    static REQUEST: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?s)<USER_REQUEST>(.*?)</USER_REQUEST>").expect("valid user request regex")
    });
    let requests: Vec<_> = REQUEST
        .captures_iter(content)
        .filter_map(|request| Some(request.get(1)?.as_str().trim()))
        .collect();
    if requests.is_empty() {
        content.trim().to_string()
    } else {
        requests.join("\n\n")
    }
}

fn tool_use_block(call: &Value, step_type: &str) -> Value {
    let first = |paths: &[&str]| paths.iter().find_map(|path| call.pointer(path)).cloned();
    let name = first(&["/name", "/tool_name", "/function/name"])
        .filter(|name| name.as_str().is_some_and(|name| !name.trim().is_empty()))
        .unwrap_or_else(|| Value::from(step_type.to_ascii_lowercase()));
    let mut block = json!({"type": "tool_use", "name": name});
    if let Some(id) = first(&["/id", "/call_id", "/tool_call_id"]) {
        block["id"] = id;
    }
    if let Some(input) = first(&["/arguments", "/args", "/input", "/function/arguments"]) {
        // agy sometimes stores the arguments as a JSON string.
        block["input"] = input
            .as_str()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or(input);
    }
    block
}

impl Connector for AntigravityConnector {
    fn detect(&self) -> DetectionResult {
        self.inner.detect()
    }

    fn supports_streaming_scan(&self) -> bool {
        self.inner.supports_streaming_scan()
    }

    fn supports_source_boundaries(&self) -> bool {
        self.inner.supports_source_boundaries()
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        self.inner.discover_source_files(&selected_context(ctx))
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        self.inner.scan(&selected_context(ctx))
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        self.inner
            .scan_with_callback(&selected_context(ctx), on_conversation)
    }

    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceScanHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        self.inner
            .scan_with_source_boundaries(&selected_context(ctx), hooks, on_conversation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::{ScanRoot, parse_timestamp};

    #[test]
    fn exported_steps_match_the_messages_the_connector_archives() {
        let transcript = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/antigravity/brain/aaaa1111-bbbb-2222-cccc-333344445555")
            .join(".system_generated/logs/transcript.jsonl");
        let mut records: Vec<Value> = std::fs::read_to_string(&transcript)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        // Steps are read in step order, wherever the file has them.
        records.reverse();
        steps_to_export_records(&mut records);
        let exported: Vec<_> = records
            .iter()
            .filter(|record| !is_step(record))
            .map(|record| {
                let content = &record["content"];
                let text = content.as_str().or_else(|| content[0]["text"].as_str());
                (
                    record["role"].as_str().unwrap().to_string(),
                    text.unwrap().to_string(),
                    parse_timestamp(&record["timestamp"]),
                )
            })
            .collect();

        let context = ScanContext {
            data_dir: transcript.clone(),
            scan_roots: vec![ScanRoot::local(transcript)],
            since_ts: None,
            progress_tick: None,
        };
        let archived: Vec<_> = AntigravityConnector::new().scan(&context).unwrap()[0]
            .messages
            .iter()
            .map(|message| {
                (
                    message.role.clone(),
                    message.content.clone(),
                    message.created_at,
                )
            })
            .collect();
        assert_eq!(exported, archived);
    }

    #[test]
    fn only_steps_are_converted_and_a_call_keeps_its_arguments() {
        let other =
            json!({"type": "user", "step_index": 0, "source": "x", "message": {"role": "user"}});
        let empty = json!({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "thinking": "why"});
        let call = json!({"step_index": 2, "source": "MODEL", "type": "PLANNER_RESPONSE", "content": "",
            "tool_calls": [{"function": {"name": "view_file", "arguments": "{\"path\":\"a.rs\"}"}}, {"id": "c2"}]});
        let mut records = [other.clone(), empty.clone(), call];
        steps_to_export_records(&mut records);
        assert_eq!(records[..2], [other, empty]);
        assert_eq!(records[2]["role"], "assistant");
        assert_eq!(
            records[2]["content"],
            json!([
                {"type": "tool_use", "name": "view_file", "input": {"path": "a.rs"}},
                {"type": "tool_use", "name": "planner_response", "id": "c2"},
            ])
        );
    }
}

//! Source-only projections for physical answer-pack citations.
//!
//! These projections never create archive messages. Codex reuses its ingestion
//! projector; Claude follows the pinned FAD JSONL emission rules and reuses its
//! content, timestamp and torn-record helpers. The connector differential test
//! in the parent module keeps this proof path aligned with actual ingestion.

use std::borrow::Cow;
use std::ops::ControlFlow;

use serde_json::Value;

use crate::connectors::{flatten_content, parse_timestamp};

use super::PackEvidenceRole;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum SourceFormat {
    Codex,
    ClaudeCode,
}

pub(super) struct SourceMessage<'a> {
    pub role: &'a str,
    pub created_at: Option<i64>,
    pub content: &'a str,
}

impl SourceFormat {
    pub(super) fn for_agent(agent: &str) -> Option<Self> {
        match agent {
            "codex" => Some(Self::Codex),
            "claude_code" => Some(Self::ClaudeCode),
            _ => None,
        }
    }

    pub(super) fn archived_content(self, content: &str) -> &str {
        match self {
            // The modern Codex projector trims message boundaries. Claude's
            // flatten_content preserves them, including tool-output whitespace.
            Self::Codex => content.trim(),
            Self::ClaudeCode => content,
        }
    }

    pub(super) fn visit_line(
        self,
        line: &[u8],
        mut visit: impl FnMut(SourceMessage<'_>) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        match self {
            Self::Codex => {
                let Ok(raw) = serde_json::from_slice(line) else {
                    return ControlFlow::Continue(());
                };
                if let Some(message) = crate::connectors::codex::modern_codex_message(&raw) {
                    visit(SourceMessage {
                        role: &message.role,
                        created_at: message.created_at,
                        content: &message.content,
                    })?;
                }
            }
            Self::ClaudeCode => {
                let Ok(line) = std::str::from_utf8(line) else {
                    return ControlFlow::Continue(());
                };
                // Enumerate original byte lines in the caller: FAD's line
                // reader skips invalid UTF-8 and cannot supply physical offsets.
                // Multiple recovered records still belong to this one line.
                for raw in franken_agent_detection::connectors::jsonl::parse_jsonl_line(line) {
                    visit_claude_record(&raw, &mut visit)?;
                }
            }
        }
        ControlFlow::Continue(())
    }
}

pub(super) fn role_matches(expected: PackEvidenceRole, actual: &str) -> bool {
    match expected {
        PackEvidenceRole::AssistantConclusion => actual == "assistant",
        PackEvidenceRole::ToolResult => actual == "tool",
        PackEvidenceRole::UserRequirement => actual == "user",
        PackEvidenceRole::ToolCallArgument => actual == "assistant",
        // Search hits without canonical role metadata make no role claim.
        PackEvidenceRole::Unknown => true,
    }
}

fn visit_claude_record(
    raw: &Value,
    visit: &mut impl FnMut(SourceMessage<'_>) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let entry_type = raw.get("type").and_then(Value::as_str);
    if entry_type == Some("attachment") {
        return visit_queued_prompt(raw, visit);
    }
    let role_hint = raw
        .get("message")
        .and_then(|message| message.get("role"))
        .and_then(Value::as_str)
        .or_else(|| raw.get("role").and_then(Value::as_str));
    if !matches!(entry_type, Some("user" | "assistant"))
        && !(entry_type == Some("message") && matches!(role_hint, Some("user" | "assistant")))
    {
        return ControlFlow::Continue(());
    }

    let role = role_hint.or(entry_type).unwrap_or("agent");
    let created_at = raw.get("timestamp").and_then(parse_timestamp);
    let content = raw
        .get("message")
        .and_then(|message| message.get("content"))
        .or_else(|| raw.get("content"));
    // FAD emits tool results separately, before the flattened main message.
    // A record can yield several messages; count each for ambiguity detection.
    if let Some(parts) = content.and_then(Value::as_array) {
        for part in parts {
            if part.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let tool_content = match part.get("content") {
                Some(Value::String(text)) => Cow::Borrowed(text.as_str()),
                Some(Value::Array(parts)) => Cow::Owned(
                    parts
                        .iter()
                        .filter_map(|part| part.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => continue,
            };
            if !tool_content.trim().is_empty() {
                visit(SourceMessage {
                    role: "tool",
                    created_at,
                    content: &tool_content,
                })?;
            }
        }
    }
    let content = content.map(flatten_content).unwrap_or_default();
    if !content.trim().is_empty() {
        visit(SourceMessage {
            role,
            created_at,
            content: &content,
        })?;
    }
    ControlFlow::Continue(())
}

fn visit_queued_prompt(
    raw: &Value,
    visit: &mut impl FnMut(SourceMessage<'_>) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let Some(attachment) = raw.get("attachment") else {
        return ControlFlow::Continue(());
    };
    if attachment.get("type").and_then(Value::as_str) != Some("queued_command")
        || attachment.get("commandMode").and_then(Value::as_str) != Some("prompt")
        || raw.get("isMeta").and_then(Value::as_bool) == Some(true)
        || attachment.get("isMeta").and_then(Value::as_bool) == Some(true)
    {
        return ControlFlow::Continue(());
    }
    match attachment.get("origin") {
        None | Some(Value::Null) => {}
        Some(origin) if origin.get("kind").and_then(Value::as_str) == Some("human") => {}
        Some(_) => return ControlFlow::Continue(()),
    }
    let content = attachment
        .get("prompt")
        .map(flatten_content)
        .unwrap_or_default();
    if !content.trim().is_empty() {
        visit(SourceMessage {
            role: "user",
            created_at: raw
                .get("timestamp")
                .and_then(parse_timestamp)
                .or_else(|| attachment.get("timestamp").and_then(parse_timestamp)),
            content: &content,
        })?;
    }
    ControlFlow::Continue(())
}

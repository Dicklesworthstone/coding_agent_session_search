//! Small explicit wire adapters. Discovery, file readers and branch selection
//! remain with the existing connectors; these adapters only project supplied
//! records using their shared content and invocation normalization.

use franken_agent_detection::NormalizedInvocation;
use serde_json::{Value, json};

use super::{
    NormalizedMessage, TranscriptFormat, TranscriptGapKind, flatten_content, invalid_identity,
    nonempty_string, normalize_message, normalize_role, parse_timestamp, supported_content,
    supported_content_block,
};

type Projection = Result<Vec<NormalizedMessage>, TranscriptGapKind>;

pub(super) enum TransitionDecision {
    NotTransition,
    Switch {
        provider: String,
        format: TranscriptFormat,
        provider_version: Option<u32>,
    },
    Refused(TranscriptGapKind),
}

#[derive(Default)]
pub(super) struct Normalizer {
    unsupported_pi_version: bool,
    transition_fence: Option<TranscriptGapKind>,
}

impl Normalizer {
    pub(super) fn reset_fences(&mut self) {
        self.unsupported_pi_version = false;
        self.transition_fence = None;
    }

    pub(super) fn inspect_transition(&mut self, raw: &Value) -> TransitionDecision {
        if raw.get("type").and_then(Value::as_str) != Some("provider_transition") {
            return TransitionDecision::NotTransition;
        }
        if raw
            .get("schema_version")
            .is_some_and(|version| version.as_u64() != Some(1))
        {
            self.transition_fence = Some(TranscriptGapKind::UnsupportedVersion);
            return TransitionDecision::Refused(TranscriptGapKind::UnsupportedVersion);
        }
        for key in ["id", "parent_id"] {
            if let Some(value) = raw.get(key)
                && !value.is_null()
                && !value.as_str().is_some_and(|id| !id.is_empty())
            {
                return TransitionDecision::Refused(TranscriptGapKind::InvalidMessage);
            }
        }
        let Some(format_name) = raw.get("format").and_then(Value::as_str) else {
            return TransitionDecision::Refused(TranscriptGapKind::InvalidMessage);
        };
        let Some(target_format) = TranscriptFormat::from_name(format_name) else {
            self.transition_fence = Some(TranscriptGapKind::UnsupportedRecord);
            return TransitionDecision::Refused(TranscriptGapKind::UnsupportedRecord);
        };
        let provider = match raw.get("provider") {
            None | Some(Value::Null) => target_format.default_provider().to_owned(),
            Some(Value::String(name)) if !invalid_identity(name) => name.clone(),
            Some(_) => return TransitionDecision::Refused(TranscriptGapKind::InvalidMessage),
        };
        let provider_version = match raw.get("provider_version") {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_u64().and_then(|v| u32::try_from(v).ok()) {
                Some(version) if target_format.supports_provider_version(version) => Some(version),
                _ => {
                    self.transition_fence = Some(TranscriptGapKind::UnsupportedVersion);
                    return TransitionDecision::Refused(TranscriptGapKind::UnsupportedVersion);
                }
            },
        };
        self.reset_fences();
        TransitionDecision::Switch {
            provider,
            format: target_format,
            provider_version,
        }
    }

    pub(super) fn project(&mut self, format: TranscriptFormat, raw: &Value) -> Projection {
        if !raw.is_object() {
            return Err(TranscriptGapKind::UnsupportedRecord);
        }
        if let Some(fence) = self.transition_fence {
            // A version fence on Pi/OMP can be lifted by a valid Pi session header,
            // whereas an unknown-format fence requires a valid provider_transition.
            let can_lift_with_pi_header = fence == TranscriptGapKind::UnsupportedVersion
                && matches!(format, TranscriptFormat::PiAgent | TranscriptFormat::Omp)
                && raw.get("type").and_then(Value::as_str) == Some("session")
                && raw
                    .get("schema_version")
                    .is_none_or(|version| version.as_u64() == Some(1))
                && raw
                    .get("version")
                    .is_none_or(|version| matches!(version.as_u64(), Some(1..=3)));
            if !can_lift_with_pi_header {
                return Err(fence);
            }
        }
        if raw
            .get("schema_version")
            .is_some_and(|version| version.as_u64() != Some(1))
        {
            if matches!(format, TranscriptFormat::PiAgent | TranscriptFormat::Omp)
                && raw.get("type").and_then(Value::as_str) == Some("session")
            {
                self.unsupported_pi_version = true;
            }
            return Err(TranscriptGapKind::UnsupportedVersion);
        }
        if matches!(format, TranscriptFormat::PiAgent | TranscriptFormat::Omp) {
            if raw.get("type").and_then(Value::as_str) == Some("session") {
                if raw
                    .get("version")
                    .is_some_and(|version| !matches!(version.as_u64(), Some(1..=3)))
                {
                    // Version refusal must fence subsequent records even if
                    // this header also has malformed identity fields.
                    self.unsupported_pi_version = true;
                    return Err(TranscriptGapKind::UnsupportedVersion);
                }
                validate_identifiers(format, raw)?;
                // Only a valid, supported header may clear an earlier fence.
                self.unsupported_pi_version = false;
                self.transition_fence = None;
                return Ok(Vec::new());
            }
            if self.unsupported_pi_version {
                return Err(TranscriptGapKind::UnsupportedVersion);
            }
        }
        validate_identifiers(format, raw)?;
        match format {
            TranscriptFormat::MessagesV1 => normalize_message(raw).map(|message| vec![message]),
            TranscriptFormat::ClaudeCode => claude(raw),
            TranscriptFormat::Codex => codex(raw),
            TranscriptFormat::PiAgent | TranscriptFormat::Omp => pi(raw),
        }
    }
}

fn validate_identifiers(format: TranscriptFormat, raw: &Value) -> Result<(), TranscriptGapKind> {
    let paths: &[&str] = match format {
        TranscriptFormat::MessagesV1 => &["/id", "/parent_id"],
        TranscriptFormat::ClaudeCode => {
            &["/uuid", "/id", "/parentUuid", "/parent_id", "/message/id"]
        }
        TranscriptFormat::Codex => &["/id", "/parent_id", "/payload/id"],
        TranscriptFormat::PiAgent | TranscriptFormat::Omp => &["/id", "/parentId"],
    };
    if paths.iter().any(|path| {
        raw.pointer(path).is_some_and(|value| {
            !value.is_null() && !value.as_str().is_some_and(|id| !id.is_empty())
        })
    }) {
        Err(TranscriptGapKind::InvalidMessage)
    } else {
        Ok(())
    }
}

pub(super) fn identifiers(
    format: TranscriptFormat,
    raw: &Value,
) -> (Option<String>, Option<String>) {
    match format {
        TranscriptFormat::MessagesV1 => (
            nonempty_string(raw.get("id")),
            nonempty_string(raw.get("parent_id")),
        ),
        TranscriptFormat::ClaudeCode => (
            nonempty_string(raw.get("uuid"))
                .or_else(|| nonempty_string(raw.get("id")))
                .or_else(|| nonempty_string(raw.pointer("/message/id"))),
            nonempty_string(raw.get("parentUuid"))
                .or_else(|| nonempty_string(raw.get("parent_id"))),
        ),
        TranscriptFormat::Codex => (
            nonempty_string(raw.get("id")).or_else(|| nonempty_string(raw.pointer("/payload/id"))),
            nonempty_string(raw.get("parent_id")),
        ),
        TranscriptFormat::PiAgent | TranscriptFormat::Omp => (
            nonempty_string(raw.get("id")),
            nonempty_string(raw.get("parentId")),
        ),
    }
}

fn timestamp(raw: &Value, message: &Value) -> Result<Option<i64>, TranscriptGapKind> {
    match raw.get("timestamp").or_else(|| message.get("timestamp")) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => parse_timestamp(value)
            .map(Some)
            .ok_or(TranscriptGapKind::InvalidMessage),
    }
}

fn author(raw: &Value, message: &Value) -> Result<Option<String>, TranscriptGapKind> {
    match message.get("author").or_else(|| raw.get("author")) {
        None | Some(Value::Null) => Ok(nonempty_string(message.get("model"))),
        Some(Value::String(author)) => Ok(Some(author.clone())),
        Some(_) => Err(TranscriptGapKind::InvalidMessage),
    }
}

fn text_message(
    role: &str,
    content: &Value,
    author: Option<String>,
    created_at: Option<i64>,
    extra: Value,
) -> NormalizedMessage {
    NormalizedMessage {
        idx: 0,
        role: normalize_role(role),
        author,
        created_at,
        content: flatten_content(content),
        extra,
        snippets: Vec::new(),
        invocations: franken_agent_detection::extract_invocations_from_content_blocks(content),
    }
}

fn claude(raw: &Value) -> Projection {
    let kind = raw.get("type").and_then(Value::as_str);
    if matches!(
        kind,
        Some("ai-title" | "summary" | "file-history-snapshot" | "queue-operation")
    ) {
        return Ok(Vec::new());
    }
    if !matches!(kind, Some("user" | "assistant" | "message")) {
        return Err(TranscriptGapKind::UnsupportedRecord);
    }
    let message = raw.get("message").unwrap_or(raw);
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .or_else(|| raw.get("role").and_then(Value::as_str))
        .or_else(|| kind.filter(|kind| matches!(*kind, "user" | "assistant")))
        .filter(|role| !role.trim().is_empty())
        .ok_or(TranscriptGapKind::InvalidMessage)?;
    let content = message
        .get("content")
        .ok_or(TranscriptGapKind::InvalidMessage)?;
    let author = author(raw, message)?;
    let created_at = timestamp(raw, message)?;
    if content.is_string() {
        return Ok(vec![text_message(
            role,
            content,
            author,
            created_at,
            raw.clone(),
        )]);
    }
    let blocks = content
        .as_array()
        .ok_or(TranscriptGapKind::UnsupportedContent)?;
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("tool_result") {
            if !block.get("content").is_some_and(supported_content) {
                return Err(TranscriptGapKind::UnsupportedContent);
            }
        } else if !supported_content_block(block) && !claude_thinking(block) {
            return Err(TranscriptGapKind::UnsupportedContent);
        }
    }
    let mut messages = Vec::new();
    let mut run = Vec::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("tool_result") {
            flush_claude_run(&mut messages, &mut run, role, &author, created_at);
            // Full envelopes are retained once in record.raw. Per-message
            // extras stay proportional to this block, not the whole envelope.
            messages.push(text_message(
                "tool",
                &block["content"],
                None,
                created_at,
                block.clone(),
            ));
        } else {
            run.push(block.clone());
        }
    }
    flush_claude_run(&mut messages, &mut run, role, &author, created_at);
    if blocks.is_empty() {
        messages.push(text_message(role, content, author, created_at, raw.clone()));
    }
    Ok(messages)
}

fn flush_claude_run(
    messages: &mut Vec<NormalizedMessage>,
    run: &mut Vec<Value>,
    role: &str,
    author: &Option<String>,
    created_at: Option<i64>,
) {
    if run.is_empty() {
        return;
    }
    let content = Value::Array(std::mem::take(run));
    let extra = json!({
        "message": {"role": role, "model": author, "content": content},
        "timestamp": created_at,
    });
    let mut message = text_message(role, &content, author.clone(), created_at, extra);
    if let Some(blocks) = content.as_array()
        && blocks.iter().any(claude_thinking)
    {
        // Generic API content flattening intentionally skips thinking. Reuse
        // the existing Pi wire representation for this shared block shape,
        // while retaining Claude's original signature-bearing blocks in extra.
        let rendered = Value::Array(blocks.iter().map(|block| {
            if claude_thinking(block) {
                let thinking = Value::Array(vec![block.clone()]);
                json!({
                    "type": "text",
                    "text": franken_agent_detection::connectors::pi_wire::flatten_message_content(&thinking),
                })
            } else {
                block.clone()
            }
        }).collect());
        message.content = flatten_content(&rendered);
    }
    messages.push(message);
}

fn claude_thinking(block: &Value) -> bool {
    block.get("type").and_then(Value::as_str) == Some("thinking")
        && block.get("thinking").is_some_and(Value::is_string)
}

fn codex(raw: &Value) -> Projection {
    let kind = raw.get("type").and_then(Value::as_str);
    if matches!(kind, Some("session_meta" | "turn_context")) {
        return if raw.get("payload").is_some_and(Value::is_object) {
            Ok(Vec::new())
        } else {
            Err(TranscriptGapKind::UnsupportedRecord)
        };
    }
    // Older directly serialized message records have no response envelope.
    if kind == Some("message") || (kind.is_none() && raw.get("role").is_some()) {
        return normalize_message(raw).map(|message| vec![message]);
    }
    if !matches!(kind, Some("response_item" | "event_msg")) {
        return Err(TranscriptGapKind::UnsupportedRecord);
    }
    let payload = raw
        .get("payload")
        .filter(|payload| payload.is_object())
        .ok_or(TranscriptGapKind::InvalidMessage)?;
    let payload_kind = payload.get("type").and_then(Value::as_str);
    let created_at = timestamp(raw, payload)?;
    let author = author(raw, payload)?;
    if kind == Some("response_item") && matches!(payload_kind, None | Some("message")) {
        let content = payload
            .get("content")
            .ok_or(TranscriptGapKind::InvalidMessage)?;
        let role = payload
            .get("role")
            .and_then(Value::as_str)
            .filter(|role| !role.trim().is_empty())
            .ok_or(TranscriptGapKind::InvalidMessage)?;
        if !supported_content(content) {
            return Err(TranscriptGapKind::UnsupportedContent);
        }
        return Ok(vec![text_message(
            role,
            content,
            author,
            created_at,
            raw.clone(),
        )]);
    }
    if kind == Some("event_msg") && payload_kind == Some("user_message") {
        let content = payload
            .get("message")
            .or_else(|| payload.get("text"))
            .filter(|value| value.is_string())
            .ok_or(TranscriptGapKind::InvalidMessage)?;
        return Ok(vec![text_message(
            "user",
            content,
            author,
            created_at,
            raw.clone(),
        )]);
    }
    if kind == Some("event_msg") && payload_kind == Some("token_count") {
        return Ok(Vec::new());
    }
    // Existing CASS normalization preserves literal custom tool input,
    // invocation IDs, function outputs, native web actions and agent messages.
    let mut message = super::super::codex::modern_codex_message_unbounded(raw)
        .ok_or(TranscriptGapKind::UnsupportedRecord)?;
    message.role = normalize_role(&message.role);
    message.author = author;
    message.created_at = created_at;
    Ok(vec![message])
}

fn pi(raw: &Value) -> Projection {
    let kind = raw
        .get("type")
        .and_then(Value::as_str)
        .ok_or(TranscriptGapKind::UnsupportedRecord)?;
    if matches!(
        kind,
        "model_change"
            | "thinking_level_change"
            | "label"
            | "session_info"
            | "title"
            | "context_edit"
            | "custom"
    ) {
        // Keep controls and parent links without inferring a branch-local
        // model or claiming to reconstruct the active model context.
        return Ok(Vec::new());
    }
    let (message, raw_role) = match kind {
        "message" => {
            let message = raw
                .get("message")
                .filter(|message| message.is_object())
                .ok_or(TranscriptGapKind::InvalidMessage)?;
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .filter(|role| !role.trim().is_empty())
                .ok_or(TranscriptGapKind::InvalidMessage)?;
            if role == "system" {
                // Pi prompt/tool declarations remain raw context metadata,
                // as in the existing archive connector.
                return Ok(Vec::new());
            }
            (message, role)
        }
        "custom_message" => (raw, "custom"),
        "compaction" => (raw, "compactionSummary"),
        "branch_summary" => (raw, "branchSummary"),
        _ => return Err(TranscriptGapKind::UnsupportedRecord),
    };
    let created_at = timestamp(raw, message)?;
    let author = author(raw, message)?;
    let role = match raw_role {
        "user" | "bashExecution" | "custom" | "hookMessage" => "user",
        "toolResult" => "tool",
        "branchSummary" | "compactionSummary" => "system",
        other => other,
    };
    let (content, invocations) = match raw_role {
        "bashExecution" => {
            let command = optional_text(message, "command")?;
            let output = optional_text(message, "output")?;
            let text = if command.is_empty() && output.is_empty() {
                String::new()
            } else {
                format!("$ {command}\n{output}")
            };
            (text, Vec::new())
        }
        "branchSummary" | "compactionSummary" => {
            let summary = message
                .get("summary")
                .and_then(Value::as_str)
                .ok_or(TranscriptGapKind::InvalidMessage)?;
            let label = if raw_role == "branchSummary" {
                "branch summary"
            } else {
                "compaction"
            };
            (format!("[{label}] {summary}"), Vec::new())
        }
        _ => {
            let content = message
                .get("content")
                .ok_or(TranscriptGapKind::InvalidMessage)?;
            if !pi_content_supported(content) {
                return Err(TranscriptGapKind::UnsupportedContent);
            }
            let invocations = content
                .as_array()
                .into_iter()
                .flatten()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("toolCall"))
                .map(|block| NormalizedInvocation {
                    kind: "tool".to_owned(),
                    name: block["name"].as_str().unwrap_or_default().to_owned(),
                    raw_name: None,
                    call_id: nonempty_string(block.get("id")),
                    arguments: block.get("arguments").cloned(),
                })
                .collect();
            (
                franken_agent_detection::connectors::pi_wire::flatten_message_content(content),
                invocations,
            )
        }
    };
    Ok(vec![NormalizedMessage {
        idx: 0,
        role: normalize_role(role),
        author,
        created_at,
        content,
        extra: raw.clone(),
        snippets: Vec::new(),
        invocations,
    }])
}

fn optional_text<'a>(message: &'a Value, key: &str) -> Result<&'a str, TranscriptGapKind> {
    match message.get(key) {
        None => Ok(""),
        Some(Value::String(value)) => Ok(value),
        Some(_) => Err(TranscriptGapKind::InvalidMessage),
    }
}

fn pi_content_supported(content: &Value) -> bool {
    content.is_string()
        || content.as_array().is_some_and(|blocks| {
            blocks
                .iter()
                .all(|block| match block.get("type").and_then(Value::as_str) {
                    Some("text") => block.get("text").is_some_and(Value::is_string),
                    Some("thinking") => block.get("thinking").is_some_and(Value::is_string),
                    Some("toolCall") => block.get("name").is_some_and(Value::is_string),
                    _ => false,
                })
        })
}

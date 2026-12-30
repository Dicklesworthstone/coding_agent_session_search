//! Conversation to HTML rendering.
//!
//! Converts session messages into semantic HTML markup with proper
//! role-based styling, agent-specific theming, and syntax highlighting support.
//!
//! # Features
//!
//! - **Role-based styling**: User, assistant, tool, and system messages
//! - **Agent-specific theming**: Visual differentiation for supported agents
//! - **Code blocks**: Syntax highlighting with Prism.js language classes
//! - **Tool calls**: Collapsible details with formatted JSON
//! - **Long message collapse**: Optional folding for lengthy content
//! - **XSS prevention**: All user content is properly escaped
//! - **Accessible**: Semantic HTML with ARIA attributes

use std::time::Instant;

use super::template::html_escape;
use pulldown_cmark::{CowStr, Options, Parser, html};
use serde_json;
use tracing::{debug, info, trace};

/// Errors that can occur during rendering.
#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    /// Invalid message data
    #[error("invalid message: {0}")]
    InvalidMessage(String),
    /// Content parsing failed
    #[error("parse error: {0}")]
    ParseError(String),
}

/// Options for rendering conversations.
#[derive(Debug, Clone)]
pub struct RenderOptions {
    /// Show message timestamps
    pub show_timestamps: bool,

    /// Show tool call details
    pub show_tool_calls: bool,

    /// Enable syntax highlighting markers (for Prism.js)
    pub syntax_highlighting: bool,

    /// Wrap long lines in code blocks
    pub wrap_code: bool,

    /// Collapse messages longer than this threshold (characters)
    /// Set to 0 to disable collapsing
    pub collapse_threshold: usize,

    /// Maximum lines to show in collapsed code blocks preview
    pub code_preview_lines: usize,

    /// Agent slug for agent-specific styling
    pub agent_slug: Option<String>,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            show_timestamps: true,
            show_tool_calls: true,
            syntax_highlighting: true,
            wrap_code: false,
            collapse_threshold: 0, // Disabled by default
            code_preview_lines: 20,
            agent_slug: None,
        }
    }
}

/// A message to render.
#[derive(Debug, Clone)]
pub struct Message {
    /// Role: user, assistant, tool, system
    pub role: String,

    /// Message content (may contain markdown)
    pub content: String,

    /// Optional timestamp (ISO 8601)
    pub timestamp: Option<String>,

    /// Optional tool call information
    pub tool_call: Option<ToolCall>,

    /// Optional message index for anchoring
    pub index: Option<usize>,

    /// Optional author name (for multi-participant sessions)
    pub author: Option<String>,
}

/// Tool call information.
#[derive(Debug, Clone)]
pub struct ToolCall {
    /// Tool name (e.g., "Bash", "Read", "Write")
    pub name: String,

    /// Tool input/arguments (usually JSON)
    pub input: String,

    /// Tool output/result
    pub output: Option<String>,

    /// Execution status (success, error, etc.)
    pub status: Option<ToolStatus>,

    /// Provider correlation ID linking a tool call to its later result.
    pub correlation_id: Option<String>,
}

/// Status of a tool execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Success,
    Error,
    Pending,
}

impl ToolStatus {
    fn css_class(&self) -> &'static str {
        match self {
            ToolStatus::Success => "tool-status-success",
            ToolStatus::Error => "tool-status-error",
            ToolStatus::Pending => "tool-status-pending",
        }
    }

    fn icon_svg(&self) -> &'static str {
        match self {
            ToolStatus::Success => ICON_CHECK,
            ToolStatus::Error => ICON_X,
            ToolStatus::Pending => ICON_LOADER,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            ToolStatus::Success => "success",
            ToolStatus::Error => "error",
            ToolStatus::Pending => "pending",
        }
    }
}

// ============================================
// Message Grouping Types for Consolidated Rendering
// ============================================
/// Type of message group for rendering decisions.
///
/// Determines how a group of related messages should be styled and displayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageGroupType {
    /// User-initiated message (question, instruction, etc.)
    User,
    /// Assistant/agent response with potential tool calls
    Assistant,
    /// System message (context, instructions)
    System,
    /// Orphan tool calls without a parent assistant message
    ToolOnly,
}

impl MessageGroupType {
    /// Get the role icon for this group type.
    pub fn role_icon(&self) -> &'static str {
        match self {
            MessageGroupType::User => "user",
            MessageGroupType::Assistant => "assistant",
            MessageGroupType::System => "system",
            MessageGroupType::ToolOnly => "tool",
        }
    }
}

/// Extended tool result with status and content.
///
/// Represents the output from a tool execution, paired with metadata
/// for correlation and status tracking.
#[derive(Debug, Clone)]
pub struct ToolResult {
    /// Tool name this result responds to.
    pub tool_name: String,
    /// Result content (may be truncated for display).
    pub content: String,
    /// Execution status.
    pub status: ToolStatus,
    /// Correlation ID to match with the originating call (e.g., tool_use_id).
    pub correlation_id: Option<String>,
}

impl ToolResult {
    /// Create a new tool result.
    pub fn new(
        tool_name: impl Into<String>,
        content: impl Into<String>,
        status: ToolStatus,
    ) -> Self {
        Self {
            tool_name: tool_name.into(),
            content: content.into(),
            status,
            correlation_id: None,
        }
    }

    /// Set the correlation ID for matching with tool calls.
    pub fn with_correlation_id(mut self, id: impl Into<String>) -> Self {
        self.correlation_id = Some(id.into());
        self
    }

    /// Check if this result indicates an error.
    pub fn is_error(&self) -> bool {
        self.status == ToolStatus::Error
    }
}

/// Tool call paired with its result for correlation.
///
/// Keeps a tool invocation together with its response, enabling
/// consolidated rendering of the complete tool interaction.
#[derive(Debug, Clone)]
pub struct ToolCallWithResult {
    /// The original tool call.
    pub call: ToolCall,
    /// The result (if received).
    pub result: Option<ToolResult>,
    /// Correlation ID (tool_use_id in Claude format).
    pub correlation_id: Option<String>,
}

impl ToolCallWithResult {
    /// Create a new tool call without a result yet.
    pub fn new(call: ToolCall) -> Self {
        let correlation_id = call.correlation_id.clone();
        Self {
            call,
            result: None,
            correlation_id,
        }
    }

    /// Set the correlation ID.
    pub fn with_correlation_id(mut self, id: impl Into<String>) -> Self {
        self.correlation_id = Some(id.into());
        self
    }

    /// Attach a result to this tool call.
    pub fn with_result(mut self, result: ToolResult) -> Self {
        self.result = Some(result);
        self
    }

    /// Check if this tool call has a result.
    pub fn has_result(&self) -> bool {
        self.result.is_some()
    }

    /// Check if the tool call resulted in an error.
    pub fn is_error(&self) -> bool {
        self.result.as_ref().is_some_and(|r| r.is_error())
    }

    /// Get the effective status (from result or call).
    pub fn effective_status(&self) -> ToolStatus {
        self.result
            .as_ref()
            .map(|r| r.status)
            .or(self.call.status)
            .unwrap_or(ToolStatus::Pending)
    }
}

/// A group of related messages for consolidated rendering.
///
/// Represents a logical unit of conversation: a primary message (user question
/// or assistant response) along with all associated tool calls and their results.
/// This enables rendering an entire interaction as a cohesive block rather than
/// separate messages.
#[derive(Debug, Clone)]
pub struct MessageGroup {
    /// Group type for rendering decisions.
    pub group_type: MessageGroupType,
    /// The primary message (user or assistant text).
    pub primary: Message,
    /// Tool calls paired with their results.
    pub tool_calls: Vec<ToolCallWithResult>,
    /// Timestamp of the first message/action in this group.
    pub start_timestamp: Option<String>,
    /// Timestamp of the last message/action in this group.
    pub end_timestamp: Option<String>,
}

impl MessageGroup {
    /// Create a new message group with a primary message.
    pub fn new(primary: Message, group_type: MessageGroupType) -> Self {
        let end_timestamp = primary.timestamp.clone();
        let start_timestamp = primary.timestamp.clone();
        Self {
            group_type,
            primary,
            tool_calls: Vec::new(),
            start_timestamp,
            end_timestamp,
        }
    }

    /// Create a user message group.
    pub fn user(primary: Message) -> Self {
        Self::new(primary, MessageGroupType::User)
    }

    /// Create an assistant message group.
    pub fn assistant(primary: Message) -> Self {
        Self::new(primary, MessageGroupType::Assistant)
    }

    /// Create a system message group.
    pub fn system(primary: Message) -> Self {
        Self::new(primary, MessageGroupType::System)
    }

    /// Create a tool-only group (orphan tool calls).
    pub fn tool_only(primary: Message) -> Self {
        Self::new(primary, MessageGroupType::ToolOnly)
    }

    /// Add a tool call to this group.
    pub fn add_tool_call(&mut self, call: ToolCall, correlation_id: Option<String>) {
        tracing::trace!(
            tool_name = %call.name,
            correlation_id = ?correlation_id,
            "Adding tool call to message group"
        );
        let mut tc = ToolCallWithResult::new(call);
        if let Some(id) = correlation_id {
            tc = tc.with_correlation_id(id);
        }
        self.tool_calls.push(tc);
    }

    /// Add a tool result, matching it with an existing call by correlation ID.
    ///
    /// If a matching call is found, the result is attached to it.
    /// If no match is found, returns `false` so the caller can preserve the
    /// result as a standalone transcript entry instead of silently losing it.
    pub fn add_tool_result(&mut self, result: ToolResult) -> bool {
        // Try to match by correlation ID first
        if let Some(ref corr_id) = result.correlation_id {
            for tc in &mut self.tool_calls {
                if tc.correlation_id.as_ref() == Some(corr_id) {
                    tracing::trace!(
                        tool_name = %result.tool_name,
                        correlation_id = %corr_id,
                        "Matched tool result to call"
                    );
                    tc.result = Some(result);
                    return true;
                }
            }
            tracing::warn!(
                tool_name = %result.tool_name,
                correlation_id = %corr_id,
                "Could not match correlated tool result to any call"
            );
            return false;
        }

        // Fall back to matching by tool name (first unmatched call)
        for tc in &mut self.tool_calls {
            if tc.result.is_none() && tc.call.name == result.tool_name {
                tracing::trace!(
                    tool_name = %result.tool_name,
                    "Matched tool result to call by name"
                );
                tc.result = Some(result);
                return true;
            }
        }

        tracing::warn!(
            tool_name = %result.tool_name,
            correlation_id = ?result.correlation_id,
            "Could not match tool result to any call"
        );
        false
    }

    /// Update the end timestamp if the given timestamp is later.
    pub fn update_end_timestamp(&mut self, timestamp: Option<String>) {
        if let Some(ts) = timestamp {
            match (&self.end_timestamp, &ts) {
                (Some(existing), new) if new > existing => {
                    self.end_timestamp = Some(ts);
                }
                (None, _) => {
                    self.end_timestamp = Some(ts);
                }
                _ => {}
            }
        }
    }

    /// Get the number of tool calls in this group.
    pub fn tool_count(&self) -> usize {
        self.tool_calls.len()
    }

    /// Check if any tool call in this group resulted in an error.
    pub fn has_errors(&self) -> bool {
        self.tool_calls.iter().any(|tc| tc.is_error())
    }

    /// Check if all tool calls have results.
    pub fn all_tools_complete(&self) -> bool {
        self.tool_calls.iter().all(|tc| tc.has_result())
    }

    /// Get a summary of tool call statuses for display.
    pub fn tool_summary(&self) -> (usize, usize, usize) {
        let mut success = 0;
        let mut error = 0;
        let mut pending = 0;
        for tc in &self.tool_calls {
            match tc.effective_status() {
                ToolStatus::Success => success += 1,
                ToolStatus::Error => error += 1,
                ToolStatus::Pending => pending += 1,
            }
        }
        (success, error, pending)
    }
}

// ============================================
// Lucide SVG Icons (16x16, stroke-width: 2)
// ============================================

/// User icon - for user messages
const ICON_USER: &str = r#"<svg class="lucide-icon" xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M19 21v-2a4 4 0 0 0-4-4H9a4 4 0 0 0-4 4v2"/><circle cx="12" cy="7" r="4"/></svg>"#;

/// Bot icon - for assistant messages
const ICON_BOT: &str = r#"<svg class="lucide-icon" xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 8V4H8"/><rect width="16" height="12" x="4" y="8" rx="2"/><path d="M2 14h2"/><path d="M20 14h2"/><path d="M15 13v2"/><path d="M9 13v2"/></svg>"#;

/// Wrench icon - for tool messages
const ICON_WRENCH: &str = r#"<svg class="lucide-icon" xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76z"/></svg>"#;

/// Settings icon - for system messages
const ICON_SETTINGS: &str = r#"<svg class="lucide-icon" xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M9.671 4.136a2.34 2.34 0 0 1 4.659 0 2.34 2.34 0 0 0 3.319 1.915 2.34 2.34 0 0 1 2.33 4.033 2.34 2.34 0 0 0 0 3.831 2.34 2.34 0 0 1-2.33 4.033 2.34 2.34 0 0 0-3.319 1.915 2.34 2.34 0 0 1-4.659 0 2.34 2.34 0 0 0-3.32-1.915 2.34 2.34 0 0 1-2.33-4.033 2.34 2.34 0 0 0 0-3.831A2.34 2.34 0 0 1 6.35 6.051a2.34 2.34 0 0 0 3.319-1.915"/><circle cx="12" cy="12" r="3"/></svg>"#;

/// Message square icon - fallback
const ICON_MESSAGE: &str = r#"<svg class="lucide-icon" xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"/></svg>"#;

/// Terminal icon - for bash/shell
const ICON_TERMINAL: &str = r#"<svg class="lucide-icon" xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="4 17 10 11 4 5"/><line x1="12" x2="20" y1="19" y2="19"/></svg>"#;

/// File text icon - for read
const ICON_FILE_TEXT: &str = r#"<svg class="lucide-icon" xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M10 9H8"/><path d="M16 13H8"/><path d="M16 17H8"/></svg>"#;

/// Pencil icon - for write/edit
const ICON_PENCIL: &str = r#"<svg class="lucide-icon" xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21.174 6.812a1 1 0 0 0-3.986-3.987L3.842 16.174a2 2 0 0 0-.5.83l-1.321 4.352a.5.5 0 0 0 .623.622l4.353-1.32a2 2 0 0 0 .83-.497z"/><path d="m15 5 4 4"/></svg>"#;

/// Search icon - for glob/grep/search
const ICON_SEARCH: &str = r#"<svg class="lucide-icon" xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/></svg>"#;

/// Globe icon - for web fetch
const ICON_GLOBE: &str = r#"<svg class="lucide-icon" xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="10"/><path d="M12 2a14.5 14.5 0 0 0 0 20 14.5 14.5 0 0 0 0-20"/><path d="M2 12h20"/></svg>"#;

/// Check icon - for success status
const ICON_CHECK: &str = r#"<svg class="lucide-icon" xmlns="http://www.w3.org/2000/svg" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><path d="M20 6 9 17l-5-5"/></svg>"#;

/// X icon - for error status
const ICON_X: &str = r#"<svg class="lucide-icon" xmlns="http://www.w3.org/2000/svg" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><path d="M18 6 6 18"/><path d="m6 6 12 12"/></svg>"#;

/// Loader icon - for pending status
const ICON_LOADER: &str = r#"<svg class="lucide-icon lucide-spin" xmlns="http://www.w3.org/2000/svg" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 2v4"/><path d="m16.2 7.8 2.9-2.9"/><path d="M18 12h4"/><path d="m16.2 16.2 2.9 2.9"/><path d="M12 18v4"/><path d="m4.9 19.1 2.9-2.9"/><path d="M2 12h4"/><path d="m4.9 4.9 2.9 2.9"/></svg>"#;

/// Mail icon - for MCP agent mail
const ICON_MAIL: &str = r#"<svg class="lucide-icon" xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect width="20" height="16" x="2" y="4" rx="2"/><path d="m22 7-8.97 5.7a1.94 1.94 0 0 1-2.06 0L2 7"/></svg>"#;

/// Database icon - for data operations
const ICON_DATABASE: &str = r#"<svg class="lucide-icon" xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><ellipse cx="12" cy="5" rx="9" ry="3"/><path d="M3 5V19A9 3 0 0 0 21 19V5"/><path d="M3 12A9 3 0 0 0 21 12"/></svg>"#;

/// Sparkles icon - for AI/task operations
const ICON_SPARKLES: &str = r#"<svg class="lucide-icon" xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M9.937 15.5A2 2 0 0 0 8.5 14.063l-6.135-1.582a.5.5 0 0 1 0-.962L8.5 9.936A2 2 0 0 0 9.937 8.5l1.582-6.135a.5.5 0 0 1 .963 0L14.063 8.5A2 2 0 0 0 15.5 9.937l6.135 1.581a.5.5 0 0 1 0 .964L15.5 14.063a2 2 0 0 0-1.437 1.437l-1.582 6.135a.5.5 0 0 1-.963 0z"/><path d="M20 3v4"/><path d="M22 5h-4"/><path d="M4 17v2"/><path d="M5 18H3"/></svg>"#;

/// Get the CSS class for an agent slug.
///
/// Maps agent identifiers to their visual styling class.
pub fn agent_css_class(slug: &str) -> &'static str {
    if super::filename::is_omp_agent_alias(slug) {
        return "agent-aider";
    }

    let slug = slug.trim().to_ascii_lowercase().replace('-', "_");
    match slug.as_str() {
        "claude_code" | "claude" => "agent-claude",
        "codex" | "codex_cli" => "agent-codex",
        "cursor" | "cursor_ai" => "agent-cursor",
        "chatgpt" | "openai" => "agent-chatgpt",
        "gemini" | "gemini_cli" | "google" => "agent-gemini",
        "antigravity" | "agy" => "agent-antigravity",
        "aider" => "agent-aider",
        "copilot" | "copilot_cli" | "github_copilot" | "github_copilot_cli" => "agent-copilot",
        "cody" | "sourcegraph" | "continue" | "continue_dev" => "agent-cody",
        "windsurf" => "agent-windsurf",
        "amp" => "agent-amp",
        "grok" | "grok_bot" => "agent-grok",
        "cline" | "clawdbot" | "kimi" => "agent-gemini",
        "opencode" | "qwen" | "zcode" | "dsh" | "craft_agent" | "mcode" | "alma" | "maka" => {
            "agent-codex"
        }
        "pi_agent" | "pi_durable" | "bonsai" | "omp" | "factory" | "droid" => "agent-aider",
        "openclaw" => "agent-copilot",
        "vibe" | "mistral" => "agent-chatgpt",
        "crush" => "agent-amp",
        "hermes" => "agent-hermes",
        "goose" => "agent-goose",
        "openhands" | "open_hands" | "shelley" => "agent-aider",
        "muse" | "muse_code" => "agent-amp",
        "prime_agent" => "agent-codex",
        "kiro" => "agent-gemini",
        "devin" => "agent-cursor",
        "codebuff" | "freebuff" | "manicode" => "agent-codex",
        _ => "agent-default",
    }
}

/// Get human-readable agent name.
pub fn agent_display_name(slug: &str) -> &'static str {
    if super::filename::is_omp_agent_alias(slug) {
        return "Oh My Pi";
    }

    let slug = slug.trim().to_ascii_lowercase().replace('-', "_");
    match slug.as_str() {
        "claude_code" | "claude" => "Claude",
        "codex" | "codex_cli" => "Codex",
        "cursor" | "cursor_ai" => "Cursor",
        "chatgpt" | "openai" => "ChatGPT",
        "gemini" | "gemini_cli" | "google" => "Gemini",
        "antigravity" | "agy" => "Antigravity",
        "aider" => "Aider",
        "copilot" | "github_copilot" => "GitHub Copilot",
        "copilot_cli" | "github_copilot_cli" => "GitHub Copilot CLI",
        "cody" | "sourcegraph" => "Cody",
        "continue" | "continue_dev" => "Continue",
        "windsurf" => "Windsurf",
        "amp" => "Amp",
        "grok" => "Grok",
        "cline" => "Cline",
        "opencode" => "OpenCode",
        "zcode" => "ZCode",
        "dsh" => "DeepSeek Harness",
        "craft_agent" => "Craft Agents",
        "mcode" => "MiniMax Code",
        "alma" => "Alma",
        "maka" => "Maka",
        "pi_agent" => "Pi Agent",
        "pi_durable" => "Pi Durable",
        "bonsai" => "Bonsai",
        "omp" => "Oh My Pi",
        "factory" | "droid" => "Factory",
        "openclaw" => "OpenClaw",
        "clawdbot" => "ClawdBot",
        "vibe" => "Vibe",
        "mistral" => "Mistral",
        "crush" => "Crush",
        "hermes" => "Hermes",
        "muse" | "muse_code" => "Muse Code",
        "goose" => "Goose",
        "kimi" => "Kimi",
        "qwen" => "Qwen",
        "openhands" | "open_hands" => "OpenHands",
        "prime_agent" => "Prime Agent",
        "kiro" => "Kiro",
        "devin" => "Devin",
        "shelley" => "Shelley",
        "grok_bot" => "Grok Bot",
        // One shared Manicode store; no per-chat writer marker exists (GH #423).
        "codebuff" | "freebuff" | "manicode" => "Codebuff / Freebuff",
        _ => "AI Assistant",
    }
}

// ============================================================================
// MessageGroup Rendering (Consolidated Tool Calls)
// ============================================================================

/// Maximum number of tool badges to show before overflow indicator.
const MAX_VISIBLE_BADGES: usize = 6;

/// Render a list of message groups to HTML (consolidated rendering).
///
/// This is the preferred rendering method when messages have been grouped
/// via `group_messages_for_export()`. Each group renders as a single article
/// with all associated tool calls shown as compact badges.
pub fn render_message_groups(
    groups: &[MessageGroup],
    options: &RenderOptions,
) -> Result<String, RenderError> {
    let started = Instant::now();
    let mut html = String::with_capacity(groups.len() * 3000);

    // Add agent-specific class to conversation wrapper if specified
    let agent_class = options
        .agent_slug
        .as_ref()
        .map(|s| agent_css_class(s))
        .unwrap_or("");

    info!(
        component = "renderer",
        operation = "render_message_groups",
        group_count = groups.len(),
        agent_slug = options.agent_slug.as_deref().unwrap_or(""),
        "Rendering conversation from message groups"
    );

    if !agent_class.is_empty() {
        html.push_str(&format!(
            r#"<div class="conversation-messages {}">"#,
            agent_class
        ));
        html.push('\n');
    }

    for (idx, group) in groups.iter().enumerate() {
        html.push_str(&render_message_group(group, idx, options)?);
        html.push('\n');
    }

    if !agent_class.is_empty() {
        html.push_str("</div>\n");
    }

    debug!(
        component = "renderer",
        operation = "render_message_groups_complete",
        duration_ms = started.elapsed().as_millis(),
        bytes = html.len(),
        groups = groups.len(),
        "Message groups rendered"
    );

    Ok(html)
}

/// Render a single message group to HTML.
///
/// A message group consists of:
/// - A primary message (user/assistant/system)
/// - Zero or more associated tool calls with their results
///
/// The output is a single `<article>` element with tool badges in the header.
fn render_message_group(
    group: &MessageGroup,
    index: usize,
    options: &RenderOptions,
) -> Result<String, RenderError> {
    let started = Instant::now();
    trace!(
        component = "renderer",
        operation = "render_message_group",
        index = index,
        group_type = ?group.group_type,
        tool_count = group.tool_count(),
        "Rendering message group"
    );

    // Role class based on group type
    let role_class = match group.group_type {
        MessageGroupType::User => "message-user",
        MessageGroupType::Assistant => "message-assistant",
        MessageGroupType::System => "message-system",
        MessageGroupType::ToolOnly => "message-tool",
    };

    // Role icon
    let role_icon = match group.group_type {
        MessageGroupType::User => ICON_USER,
        MessageGroupType::Assistant => ICON_BOT,
        MessageGroupType::System => ICON_SETTINGS,
        MessageGroupType::ToolOnly => ICON_WRENCH,
    };

    // Author display
    let author_display = group
        .primary
        .author
        .as_ref()
        .map(|a| super::template::html_escape(a))
        .unwrap_or_else(|| match group.group_type {
            MessageGroupType::User => "You".to_string(),
            MessageGroupType::Assistant => "Assistant".to_string(),
            MessageGroupType::System => "System".to_string(),
            MessageGroupType::ToolOnly => "Tool".to_string(),
        });

    // Message anchor
    let anchor_id = group
        .primary
        .index
        .or(Some(index))
        .map(|idx| format!(r#" id="msg-{}""#, idx))
        .unwrap_or_default();

    // Timestamp
    let timestamp_html = if options.show_timestamps {
        if let Some(ts) = &group.start_timestamp {
            format!(
                r#"<time class="message-time" datetime="{}">{}</time>"#,
                super::template::html_escape(ts),
                super::template::html_escape(&format_timestamp(ts))
            )
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    // Render content
    let content_html = render_content(&group.primary.content, options);

    // Render tool badges with overflow handling
    let (tool_badges_html, overflow_count) =
        if options.show_tool_calls && !group.tool_calls.is_empty() {
            render_tool_badges_with_overflow(&group.tool_calls, options)
        } else {
            (String::new(), 0)
        };

    // ARIA label for the article
    let aria_label = if group.tool_calls.is_empty() {
        format!("{} message", group.group_type.role_icon())
    } else {
        format!(
            "{} message with {} tool call{}",
            group.group_type.role_icon(),
            group.tool_calls.len(),
            if group.tool_calls.len() == 1 { "" } else { "s" }
        )
    };

    // Check for content collapse
    let content_bytes = group.primary.content.len();
    let mut content_chars = 0; // Calculated lazily
    let should_collapse =
        options.collapse_threshold > 0 && content_bytes > options.collapse_threshold && {
            let mut chars = group.primary.content.chars();
            let mut count = 0;
            while count <= options.collapse_threshold && chars.next().is_some() {
                count += 1;
            }
            content_chars = if count > options.collapse_threshold {
                // We know it exceeds, but we need the full count for display
                count + chars.count()
            } else {
                count
            };
            content_chars > options.collapse_threshold
        };

    let (content_wrapper_start, content_wrapper_end) = if should_collapse {
        let preview_chars = options.collapse_threshold.min(500);
        let safe_len = byte_index_for_char_count(&group.primary.content, preview_chars);
        let preview = group.primary.content.get(..safe_len).unwrap_or("");
        (
            format!(
                r#"<details class="message-collapse">
                    <summary>
                        <span class="message-preview">{}</span>
                        <span class="message-expand-hint">Click to expand ({} chars)</span>
                    </summary>
                    <div class="message-expanded">"#,
                super::template::html_escape(preview),
                content_chars
            ),
            "</div></details>".to_string(),
        )
    } else {
        (String::new(), String::new())
    };

    // Only render content div if there's actual content
    let content_section = if content_html.trim().is_empty() {
        String::new()
    } else {
        format!(
            r#"
                <div class="message-content">
                    {wrapper_start}{content}{wrapper_end}
                </div>"#,
            wrapper_start = content_wrapper_start,
            content = content_html,
            wrapper_end = content_wrapper_end,
        )
    };

    // Tool badges container with accessibility
    let tool_container = if !tool_badges_html.is_empty() {
        format!(
            r#"<div class="message-header-right" role="group" aria-label="Tool calls{}">
                        {badges}
                    </div>"#,
            if overflow_count > 0 {
                format!(" ({} shown, {} more)", MAX_VISIBLE_BADGES, overflow_count)
            } else {
                String::new()
            },
            badges = tool_badges_html,
        )
    } else {
        r#"<div class="message-header-right"></div>"#.to_string()
    };

    let rendered = format!(
        r#"            <article class="message {role_class}"{anchor} role="article" aria-label="{aria_label}">
                <header class="message-header">
                    <div class="message-header-left">
                        <span class="message-icon" aria-hidden="true">{role_icon}</span>
                        <span class="message-author">{author}</span>
                        {timestamp}
                    </div>
                    {tool_container}
                </header>{content_section}
            </article>"#,
        role_class = role_class,
        anchor = anchor_id,
        aria_label = super::template::html_escape(&aria_label),
        role_icon = role_icon,
        author = author_display,
        timestamp = timestamp_html,
        tool_container = tool_container,
        content_section = content_section,
    );

    debug!(
        component = "renderer",
        operation = "render_message_group_complete",
        index = index,
        duration_ms = started.elapsed().as_millis(),
        bytes = rendered.len(),
        "Message group rendered"
    );

    Ok(rendered)
}

/// Render tool badges with overflow handling.
///
/// When there are more than `MAX_VISIBLE_BADGES` tool calls, shows the first N
/// badges plus a "+X more" overflow indicator.
fn render_tool_badges_with_overflow(
    tools: &[ToolCallWithResult],
    _options: &RenderOptions,
) -> (String, usize) {
    if tools.is_empty() {
        return (String::new(), 0);
    }

    if tools.len() <= MAX_VISIBLE_BADGES {
        // Render all badges
        let badges: String = tools
            .iter()
            .map(|tool| render_single_tool_badge(tool, false))
            .collect::<Vec<_>>()
            .join("\n                        ");
        (badges, 0)
    } else {
        // Render all badges so the overflow control can reveal the extra tools.
        // The extra badges are hidden by CSS until the header is expanded.
        let badges: String = tools
            .iter()
            .enumerate()
            .map(|(idx, tool)| render_single_tool_badge(tool, idx >= MAX_VISIBLE_BADGES))
            .collect::<Vec<_>>()
            .join("\n                        ");

        let overflow_count = tools.len() - MAX_VISIBLE_BADGES;
        let overflow_badge = format!(
            r#"<button class="tool-badge tool-overflow"
                    aria-label="{count} more tool{s}"
                    aria-expanded="false"
                    data-overflow-count="{count}">
                <span class="tool-badge-text">+{count}</span>
            </button>"#,
            count = overflow_count,
            s = if overflow_count == 1 { "" } else { "s" },
        );

        (
            format!("{}\n                        {}", badges, overflow_badge),
            overflow_count,
        )
    }
}

/// Render a single tool badge as a button with Lucide SVG icon.
fn render_single_tool_badge(tool: &ToolCallWithResult, overflow_extra: bool) -> String {
    let icon = get_tool_lucide_icon(&tool.call.name);
    let status = tool.effective_status();
    let status_class = status.css_class();
    let status_label = status.label();
    let status_icon = status.icon_svg();
    let overflow_extra_class = if overflow_extra {
        " tool-overflow-extra"
    } else {
        ""
    };

    // Format input/output for popover (full content, pretty-printed if JSON)
    let formatted_input = format_json_or_raw(&tool.call.input);
    let formatted_output = tool
        .result
        .as_ref()
        .map(|r| format_json_or_raw(&r.content))
        .unwrap_or_default();

    let popover_input = if !formatted_input.trim().is_empty() {
        format!(
            r#"<div class="tool-popover-section"><span class="tool-popover-label">Input</span><pre><code>{}</code></pre></div>"#,
            super::template::html_escape(&formatted_input)
        )
    } else {
        String::new()
    };

    let popover_output = if !formatted_output.trim().is_empty() {
        format!(
            r#"<div class="tool-popover-section"><span class="tool-popover-label">Output</span><pre><code>{}</code></pre></div>"#,
            super::template::html_escape(&formatted_output)
        )
    } else {
        String::new()
    };

    let status_badge = if !status_label.is_empty() {
        format!(
            r#"<span class="tool-badge-status {}">{}</span>"#,
            status_label, status_icon
        )
    } else {
        String::new()
    };

    format!(
        r#"<button class="tool-badge {status_class}{overflow_extra_class}"
                aria-label="{name}: {status_label}"
                aria-expanded="false"
                data-tool-name="{name}">
            <span class="tool-badge-icon">{icon}</span>
            <span class="tool-badge-status">{status_icon}</span>
            <div class="tool-popover" role="tooltip">
                <div class="tool-popover-header">{icon} <span>{name}</span> {status_badge}</div>
                {input}{output}
            </div>
        </button>"#,
        status_class = status_class,
        overflow_extra_class = overflow_extra_class,
        name = super::template::html_escape(&tool.call.name),
        status_label = status_label,
        icon = icon,
        status_icon = status_icon,
        status_badge = status_badge,
        input = popover_input,
        output = popover_output,
    )
}

/// Get the appropriate Lucide SVG icon for a tool by name.
fn get_tool_lucide_icon(tool_name: &str) -> &'static str {
    match tool_name.to_lowercase().as_str() {
        "bash" | "shell" | "terminal" => ICON_TERMINAL,
        "read" | "read_file" | "readfile" => ICON_FILE_TEXT,
        "write" | "write_file" | "writefile" | "edit" => ICON_PENCIL,
        "glob" | "find" | "grep" | "search" | "websearch" => ICON_SEARCH,
        "webfetch" | "fetch" | "http" | "curl" => ICON_GLOBE,
        "task" | "agent" => ICON_SPARKLES,
        n if n.starts_with("mcp__mcp-agent-mail") => ICON_MAIL,
        n if n.contains("sql") || n.contains("db") || n.contains("database") => ICON_DATABASE,
        _ => ICON_WRENCH,
    }
}

/// Render a single message to HTML.
pub fn render_message(message: &Message, options: &RenderOptions) -> Result<String, RenderError> {
    let started = Instant::now();
    trace!(
        component = "renderer",
        operation = "render_message",
        message_index = message.index.unwrap_or(0),
        has_index = message.index.is_some(),
        role = message.role.as_str(),
        content_len = message.content.len(),
        "Rendering message"
    );

    // Role class for semantic styling (matches styles.rs)
    let role_class = match message.role.as_str() {
        "user" => "message-user",
        "assistant" | "agent" => "message-assistant",
        "tool" => "message-tool",
        "system" => "message-system",
        _ => "",
    };

    // Message anchor for deep linking
    let anchor_id = message
        .index
        .map(|idx| format!(r#" id="msg-{}""#, idx))
        .unwrap_or_default();

    // Author display (falls back to role)
    let author_display = message
        .author
        .as_ref()
        .map(|a| html_escape(a))
        .unwrap_or_else(|| format_role_display(&message.role));

    let timestamp_html = if options.show_timestamps {
        if let Some(ts) = &message.timestamp {
            format!(
                r#"<time class="message-time" datetime="{}">{}</time>"#,
                html_escape(ts),
                html_escape(&format_timestamp(ts))
            )
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    let content_html = render_content(&message.content, options);

    // Check if message should be collapsed
    let content_bytes = message.content.len();
    let mut content_chars = 0; // Calculated lazily
    let should_collapse =
        options.collapse_threshold > 0 && content_bytes > options.collapse_threshold && {
            let mut chars = message.content.chars();
            let mut count = 0;
            while count <= options.collapse_threshold && chars.next().is_some() {
                count += 1;
            }
            content_chars = if count > options.collapse_threshold {
                // We know it exceeds, but we need the full count for display
                count + chars.count()
            } else {
                count
            };
            content_chars > options.collapse_threshold
        };

    let (content_wrapper_start, content_wrapper_end) = if should_collapse {
        debug!(
            component = "renderer",
            operation = "collapse_message",
            message_index = message.index.unwrap_or(0),
            content_len = content_chars,
            collapse_threshold = options.collapse_threshold,
            "Collapsing long message"
        );
        let preview_chars = options.collapse_threshold.min(500);
        // Safe truncation at char boundary to avoid panic on multi-byte UTF-8.
        let safe_len = byte_index_for_char_count(&message.content, preview_chars);
        let preview = message.content.get(..safe_len).unwrap_or("");
        (
            format!(
                r#"<details class="message-collapse">
                    <summary>
                        <span class="message-preview">{}</span>
                        <span class="message-expand-hint">Click to expand ({} chars)</span>
                    </summary>
                    <div class="message-expanded">"#,
                html_escape(preview),
                content_chars
            ),
            "</div></details>".to_string(),
        )
    } else {
        (String::new(), String::new())
    };

    // Tool badges rendered as compact icons in header (upper-right)
    let tool_badges_html = if options.show_tool_calls {
        if let Some(tc) = &message.tool_call {
            render_tool_badge(tc, options)
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    // Role icon for visual differentiation - using Lucide SVG icons
    let role_icon = match message.role.as_str() {
        "user" => ICON_USER,
        "assistant" | "agent" => ICON_BOT,
        "tool" => ICON_WRENCH,
        "system" => ICON_SETTINGS,
        _ => ICON_MESSAGE,
    };

    // Only render content div if there's actual content
    let content_section = if content_html.trim().is_empty() {
        String::new()
    } else {
        format!(
            r#"
                <div class="message-content">
                    {wrapper_start}{content}{wrapper_end}
                </div>"#,
            wrapper_start = content_wrapper_start,
            content = content_html,
            wrapper_end = content_wrapper_end,
        )
    };

    let rendered = format!(
        r#"            <article class="message {role_class}"{anchor} role="article" aria-label="{role} message">
                <header class="message-header">
                    <div class="message-header-left">
                        <span class="message-icon" aria-hidden="true">{role_icon}</span>
                        <span class="message-author">{author}</span>
                        {timestamp}
                    </div>
                    <div class="message-header-right">
                        {tool_badges}
                    </div>
                </header>{content_section}
            </article>"#,
        role_class = role_class,
        anchor = anchor_id,
        role = html_escape(&message.role),
        role_icon = role_icon,
        author = author_display,
        timestamp = timestamp_html,
        content_section = content_section,
        tool_badges = tool_badges_html,
    );

    debug!(
        component = "renderer",
        operation = "render_message_complete",
        message_index = message.index.unwrap_or(0),
        duration_ms = started.elapsed().as_millis(),
        bytes = rendered.len(),
        "Message rendered"
    );

    Ok(rendered)
}

/// Format role for display.
fn format_role_display(role: &str) -> String {
    match role {
        "user" => "You".to_string(),
        "assistant" | "agent" => "Assistant".to_string(),
        "tool" => "Tool".to_string(),
        "system" => "System".to_string(),
        other => html_escape(other),
    }
}

/// Render message content, converting markdown to HTML using pulldown-cmark.
/// Raw HTML in the input is escaped for security (XSS prevention).
fn render_content(content: &str, _options: &RenderOptions) -> String {
    use pulldown_cmark::{Event, Tag};

    // Configure pulldown-cmark with all common extensions
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_FOOTNOTES);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_SMART_PUNCTUATION);

    // Parse markdown and filter out raw HTML for security
    let parser = Parser::new_ext(content, opts).map(|event| match event {
        // Convert raw HTML to escaped text (XSS prevention)
        Event::Html(html) => Event::Text(html),
        Event::InlineHtml(html) => Event::Text(html),
        // Sanitize link destinations to prevent javascript:/vbscript:/data: XSS
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Link {
            link_type,
            dest_url: sanitize_markdown_dest_url(dest_url),
            title,
            id,
        }),
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Image {
            link_type,
            dest_url: sanitize_markdown_dest_url(dest_url),
            title,
            id,
        }),
        // Pass through all other events
        other => other,
    });

    let mut html_output = String::new();
    html::push_html(&mut html_output, parser);

    html_output
}

fn sanitize_markdown_dest_url(dest_url: CowStr<'_>) -> CowStr<'_> {
    let trimmed = dest_url.trim();
    // Quick check: if it doesn't contain ':', it can't be a dangerous scheme.
    // This avoids allocation for most common URLs (http://, https://, or relative paths).
    if !trimmed.contains(':') {
        return dest_url;
    }

    // Schemes like javascript: are short. We only need to check the beginning.
    let mut normalized = String::with_capacity(16);
    for ch in trimmed
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && !c.is_ascii_control())
    {
        normalized.push(ch.to_ascii_lowercase());
        if normalized.len() >= 15 {
            break;
        }
    }

    if normalized.starts_with("javascript:")
        || normalized.starts_with("vbscript:")
        || normalized.starts_with("data:")
    {
        "#".into()
    } else {
        dest_url
    }
}

/// Render a compact tool badge with hover popover for the message header.
fn render_tool_badge(tool_call: &ToolCall, options: &RenderOptions) -> String {
    let started = Instant::now();
    trace!(
        component = "renderer",
        operation = "render_tool_badge",
        tool = tool_call.name.as_str(),
        input_len = tool_call.input.len(),
        output_len = tool_call.output.as_ref().map(|s| s.len()).unwrap_or(0),
        "Rendering tool badge"
    );

    // Status indicator - get CSS class and SVG icon
    let (status_class, status_icon_svg, status_label) = tool_call
        .status
        .as_ref()
        .map(|s| (s.css_class(), s.icon_svg(), s.label()))
        .unwrap_or(("", "", ""));

    // Format input as pretty JSON if possible
    let formatted_input = format_json_or_raw(&tool_call.input);

    // Tool icon based on name - using Lucide SVG icons
    let tool_icon = match tool_call.name.to_lowercase().as_str() {
        "bash" | "shell" => ICON_TERMINAL,
        "read" | "read_file" => ICON_FILE_TEXT,
        "write" | "write_file" | "edit" => ICON_PENCIL,
        "glob" | "find" | "grep" | "search" | "websearch" => ICON_SEARCH,
        "webfetch" | "fetch" | "http" => ICON_GLOBE,
        "task" => ICON_SPARKLES,
        n if n.starts_with("mcp__mcp-agent-mail") => ICON_MAIL,
        n if n.contains("sql") || n.contains("db") => ICON_DATABASE,
        _ => ICON_WRENCH,
    };

    // Suppress unused warning for options - may be used for future customization
    let _ = options;

    // Preserve full input/output for popover display (no truncation)
    let input_preview = formatted_input.clone();

    let output_preview = if let Some(output) = &tool_call.output {
        format_json_or_raw(output)
    } else {
        String::new()
    };

    // Build popover content
    let popover_input = if !input_preview.trim().is_empty() {
        format!(
            r#"<div class="tool-popover-section"><span class="tool-popover-label">Input</span><pre><code>{}</code></pre></div>"#,
            html_escape(&input_preview)
        )
    } else {
        String::new()
    };

    let popover_output = if !output_preview.is_empty() {
        format!(
            r#"<div class="tool-popover-section"><span class="tool-popover-label">Output</span><pre><code>{}</code></pre></div>"#,
            html_escape(&output_preview)
        )
    } else {
        String::new()
    };

    // Compact badge with hover popover - using SVG icons
    let rendered = format!(
        r#"<span class="tool-badge {status_class}" tabindex="0" role="button" aria-label="{name} tool call">
            <span class="tool-badge-icon">{icon}</span>
            {status_badge}
            <div class="tool-popover" role="tooltip">
                <div class="tool-popover-header">{icon} <span>{name}</span> {status_badge}</div>
                {input}{output}
            </div>
        </span>"#,
        icon = tool_icon,
        name = html_escape(&tool_call.name),
        status_class = status_class,
        status_badge = if !status_label.is_empty() {
            format!(
                r#"<span class="tool-badge-status {}">{}</span>"#,
                status_label, status_icon_svg
            )
        } else {
            String::new()
        },
        input = popover_input,
        output = popover_output,
    );

    debug!(
        component = "renderer",
        operation = "render_tool_badge_complete",
        tool = tool_call.name.as_str(),
        duration_ms = started.elapsed().as_millis(),
        bytes = rendered.len(),
        "Tool call rendered"
    );

    rendered
}

/// Try to format as pretty JSON, otherwise return raw.
fn format_json_or_raw(s: &str) -> String {
    // Try to parse as JSON and pretty print
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(s)
        && let Ok(pretty) = serde_json::to_string_pretty(&value)
    {
        return pretty;
    }
    s.to_string()
}

/// Format a timestamp for display.
fn format_timestamp(ts: &str) -> String {
    // Simple formatting: "2024-01-15T10:30:00Z" -> "2024-01-15 10:30:00"
    if ts.len() >= 19
        && ts.is_char_boundary(10)
        && ts.is_char_boundary(11)
        && ts.is_char_boundary(19)
        && let (Some(date_part), Some(time_part)) = (ts.get(..10), ts.get(11..19))
    {
        format!("{} {}", date_part, time_part)
    } else {
        ts.to_string()
    }
}

/// Find the largest byte index <= `max_bytes` that is on a UTF-8 char boundary.
#[cfg(test)]
fn truncate_to_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    // Walk backwards from max_bytes to find a char boundary
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Convert a maximum character count to a safe byte index in `s`.
fn byte_index_for_char_count(s: &str, max_chars: usize) -> usize {
    if max_chars == 0 {
        return 0;
    }
    s.char_indices()
        .nth(max_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_render_error_display_strings() {
        assert_eq!(
            RenderError::InvalidMessage("missing role".to_string()).to_string(),
            "invalid message: missing role"
        );
        assert_eq!(
            RenderError::ParseError("bad markdown".to_string()).to_string(),
            "parse error: bad markdown"
        );
    }

    fn test_message(role: &str, content: &str) -> Message {
        Message {
            role: role.to_string(),
            content: content.to_string(),
            timestamp: None,
            tool_call: None,
            index: None,
            author: None,
        }
    }

    #[test]
    fn test_render_message_user() {
        let msg = test_message("user", "Hello, world!");
        let opts = RenderOptions::default();
        let html = render_message(&msg, &opts).unwrap();

        assert!(html.contains("message-user"));
        assert!(html.contains("Hello, world!"));
        assert!(html.contains("lucide-icon")); // SVG Lucide icon
        assert!(html.contains("M19 21v-2")); // User icon path
    }

    #[test]
    fn test_render_message_with_code() {
        let msg = test_message("assistant", "Here's code:\n```rust\nfn main() {}\n```");
        let opts = RenderOptions {
            syntax_highlighting: true,
            ..Default::default()
        };
        let html = render_message(&msg, &opts).unwrap();

        assert!(html.contains("<pre>"));
        assert!(html.contains("language-rust"));
        assert!(html.contains("fn main()"));
        assert!(html.contains("lucide-icon")); // SVG Lucide icon (bot)
    }

    #[test]
    fn test_url_with_query_params_not_double_escaped() {
        // Test that URLs with & in query params are correctly escaped once, not twice.
        // The render_content function HTML-escapes first, then render_links processes.
        // If render_links re-escapes, &amp; becomes &amp;amp; (broken).
        let msg = test_message("user", "Visit https://example.com?a=1&b=2 for info");
        let html = render_message(&msg, &RenderOptions::default()).unwrap();

        // Should contain &amp; (single escape), NOT &amp;amp; (double escape)
        assert!(
            html.contains("https://example.com?a=1&amp;b=2"),
            "URL should have single-escaped ampersand. HTML: {}",
            html
        );
        assert!(
            !html.contains("&amp;amp;"),
            "URL should NOT be double-escaped. HTML: {}",
            html
        );
    }

    #[test]
    fn test_html_escape_in_content() {
        let msg = test_message("user", "<script>alert('xss')</script>");
        let html = render_message(&msg, &RenderOptions::default()).unwrap();
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn test_javascript_url_sanitized_in_markdown_links() {
        let msg = test_message("user", "[click](javascript:alert(1))");
        let html = render_message(&msg, &RenderOptions::default()).unwrap();
        assert!(
            !html.contains("javascript:"),
            "javascript: URL should be sanitized, got: {}",
            html
        );
        assert!(html.contains("click")); // link text preserved
    }

    #[test]
    fn test_vbscript_and_data_urls_sanitized() {
        let msg = test_message("user", "[a](vbscript:foo) [b](data:text/html,<script>)");
        let html = render_message(&msg, &RenderOptions::default()).unwrap();
        assert!(
            !html.contains("vbscript:"),
            "vbscript: URL should be sanitized, got: {}",
            html
        );
        assert!(
            !html.contains("data:text"),
            "data: URL should be sanitized, got: {}",
            html
        );
    }

    #[test]
    fn test_unsafe_markdown_image_urls_sanitized() {
        let msg = test_message(
            "user",
            "![a](javascript:alert(1)) ![b](data:image/svg+xml,<svg/onload=alert(1)>)",
        );
        let html = render_message(&msg, &RenderOptions::default()).unwrap();
        assert!(
            !html.contains("javascript:"),
            "unsafe image URL should be sanitized, got: {}",
            html
        );
        assert!(
            !html.contains("data:image"),
            "data: image URL should be sanitized, got: {}",
            html
        );
        assert!(
            html.contains("<img"),
            "image markup should still render, got: {}",
            html
        );
        assert!(
            html.contains("src=\"#\""),
            "unsafe image src should be rewritten, got: {}",
            html
        );
    }

    #[test]
    fn test_normal_markdown_image_urls_not_affected() {
        let msg = test_message("user", "![logo](https://example.com/logo.png)");
        let html = render_message(&msg, &RenderOptions::default()).unwrap();
        assert!(
            html.contains("https://example.com/logo.png"),
            "normal image URLs should be preserved, got: {}",
            html
        );
    }

    #[test]
    fn test_javascript_url_case_insensitive() {
        let msg = test_message("user", "[x](JaVaScRiPt:alert(1))");
        let html = render_message(&msg, &RenderOptions::default()).unwrap();
        assert!(
            !html.contains("javascript:"),
            "case-variant javascript: should be sanitized, got: {}",
            html
        );
        assert!(
            !html.contains("JaVaScRiPt:"),
            "case-variant javascript: should be sanitized, got: {}",
            html
        );
    }

    #[test]
    fn test_sanitize_markdown_dest_url_blocks_control_character_variants() {
        assert!(
            sanitize_markdown_dest_url("java\tscript:alert(1)".into()) == CowStr::from("#"),
            "tab-obfuscated javascript: URL should be rejected"
        );
        assert!(
            sanitize_markdown_dest_url("\u{0000}data:image/svg+xml,<svg/onload=1>".into())
                == CowStr::from("#"),
            "control-character data: URL should be rejected"
        );
    }

    #[test]
    fn test_normal_urls_not_affected() {
        let msg = test_message("user", "[link](https://example.com)");
        let html = render_message(&msg, &RenderOptions::default()).unwrap();
        assert!(
            html.contains("https://example.com"),
            "normal URLs should be preserved, got: {}",
            html
        );
    }

    #[test]
    fn test_format_role_display_escapes_unknown_roles() {
        let display = format_role_display("<img src=x onerror=alert(1)>");
        assert!(
            !display.contains("<img"),
            "unknown role should be HTML-escaped, got: {}",
            display
        );
        assert!(display.contains("&lt;img"));
    }

    #[test]
    fn test_agent_css_class() {
        assert_eq!(agent_css_class("claude_code"), "agent-claude");
        assert_eq!(agent_css_class("codex"), "agent-codex");
        assert_eq!(agent_css_class("cursor"), "agent-cursor");
        assert_eq!(agent_css_class("gemini"), "agent-gemini");
        assert_eq!(agent_css_class("opencode"), "agent-codex");
        assert_eq!(agent_css_class("zcode"), "agent-codex");
        assert_eq!(agent_css_class("dsh"), "agent-codex");
        assert_eq!(agent_css_class("craft_agent"), "agent-codex");
        assert_eq!(agent_css_class("mcode"), "agent-codex");
        assert_eq!(agent_css_class("alma"), "agent-codex");
        assert_eq!(agent_css_class("maka"), "agent-codex");
        assert_eq!(agent_css_class("copilot-cli"), "agent-copilot");
        assert_eq!(agent_css_class("qwen"), "agent-codex");
        for alias in ["omp", "Oh My Pi", "oh-my-pi", "oh_my_pi", "ohmypi"] {
            assert_eq!(agent_css_class(alias), "agent-aider", "OMP alias {alias:?}");
        }
        assert_eq!(agent_css_class("oh_my_pipeline"), "agent-default");
        assert_eq!(agent_css_class("hermes"), "agent-hermes");
        assert_eq!(agent_css_class("goose"), "agent-goose");
        assert_eq!(agent_css_class("shelley"), "agent-aider");
        assert_eq!(agent_css_class("pi_durable"), "agent-aider");
        assert_eq!(agent_css_class("bonsai"), "agent-aider");
        for alias in ["grok", "grok_bot", "grok-bot"] {
            assert_eq!(agent_css_class(alias), "agent-grok", "Grok alias {alias:?}");
        }
        assert_eq!(agent_css_class("unknown"), "agent-default");
    }

    #[test]
    fn test_agent_display_name() {
        assert_eq!(agent_display_name("claude_code"), "Claude");
        assert_eq!(agent_display_name("codex"), "Codex");
        assert_eq!(agent_display_name("github_copilot"), "GitHub Copilot");
        assert_eq!(agent_display_name("copilot-cli"), "GitHub Copilot CLI");
        assert_eq!(agent_display_name("opencode"), "OpenCode");
        assert_eq!(agent_display_name("zcode"), "ZCode");
        assert_eq!(agent_display_name("dsh"), "DeepSeek Harness");
        assert_eq!(agent_display_name("craft_agent"), "Craft Agents");
        assert_eq!(agent_display_name("mcode"), "MiniMax Code");
        assert_eq!(agent_display_name("alma"), "Alma");
        assert_eq!(agent_display_name("maka"), "Maka");
        assert_eq!(agent_display_name("pi_agent"), "Pi Agent");
        assert_eq!(agent_display_name("pi_durable"), "Pi Durable");
        assert_eq!(agent_display_name("bonsai"), "Bonsai");
        for alias in ["omp", "Oh My Pi", "oh-my-pi", "oh_my_pi", "ohmypi"] {
            assert_eq!(agent_display_name(alias), "Oh My Pi", "OMP alias {alias:?}");
        }
        assert_eq!(agent_display_name("oh_my_pipeline"), "AI Assistant");
        assert_eq!(agent_display_name("factory"), "Factory");
        assert_eq!(agent_display_name("openclaw"), "OpenClaw");
        assert_eq!(agent_display_name("clawdbot"), "ClawdBot");
        assert_eq!(agent_display_name("vibe"), "Vibe");
        assert_eq!(agent_display_name("crush"), "Crush");
        assert_eq!(agent_display_name("kimi"), "Kimi");
        assert_eq!(agent_display_name("qwen"), "Qwen");
        assert_eq!(agent_display_name("unknown"), "AI Assistant");
        assert_eq!(agent_display_name("shelley"), "Shelley");
        assert_eq!(agent_display_name("grok_bot"), "Grok Bot");
        assert_eq!(agent_display_name("grok-bot"), "Grok Bot");
    }

    #[test]
    fn pi_agent_slug_normalization_composes_with_renderer_identity() {
        for alias in ["pi_agent", "pi-agent", "piagent", "pi"] {
            let slug = crate::html_export::agent_slug(alias);
            assert_eq!(slug, "pi_agent", "Pi Agent alias {alias:?}");
            assert_eq!(agent_css_class(&slug), "agent-aider");
            assert_eq!(agent_display_name(&slug), "Pi Agent");
        }
    }

    #[test]
    fn connector_registry_slugs_have_specific_html_identity() {
        for (slug, _) in crate::indexer::get_connector_factories() {
            assert_ne!(
                agent_css_class(slug),
                "agent-default",
                "registered connector {slug} should not use default HTML export styling"
            );
            assert_ne!(
                agent_display_name(slug),
                "AI Assistant",
                "registered connector {slug} should have a specific HTML export display name"
            );
        }
    }

    #[test]
    fn test_tool_status_rendering() {
        let msg = Message {
            role: "tool".to_string(),
            content: "Tool executed".to_string(),
            timestamp: None,
            tool_call: Some(ToolCall {
                name: "Bash".to_string(),
                input: r#"{"command": "ls -la"}"#.to_string(),
                output: Some("file1.txt\nfile2.txt".to_string()),
                status: Some(ToolStatus::Success),
                correlation_id: None,
            }),
            index: None,
            author: None,
        };

        let html = render_message(&msg, &RenderOptions::default()).unwrap();
        assert!(html.contains("tool-status-success"));
        assert!(html.contains("lucide-icon")); // SVG icon
        assert!(html.contains("M20 6 9 17l-5-5")); // Check icon path (success)
        assert!(html.contains("polyline points=\"4 17 10 11 4 5\"")); // Terminal icon path (bash)
    }

    #[test]
    fn test_message_with_index() {
        let msg = Message {
            role: "user".to_string(),
            content: "Test message".to_string(),
            timestamp: None,
            tool_call: None,
            index: Some(42),
            author: None,
        };

        let html = render_message(&msg, &RenderOptions::default()).unwrap();
        assert!(html.contains(r#"id="msg-42""#));
    }

    #[test]
    fn test_message_with_author() {
        let msg = Message {
            role: "user".to_string(),
            content: "Test message".to_string(),
            timestamp: None,
            tool_call: None,
            index: None,
            author: Some("Alice".to_string()),
        };

        let html = render_message(&msg, &RenderOptions::default()).unwrap();
        assert!(html.contains("Alice"));
    }

    #[test]
    fn test_format_json_or_raw() {
        // Valid JSON gets pretty printed
        let json_input = r#"{"key":"value"}"#;
        let formatted = format_json_or_raw(json_input);
        assert!(formatted.contains('\n')); // Pretty printed has newlines

        // Invalid JSON passes through unchanged
        let raw_input = "not json at all";
        let formatted = format_json_or_raw(raw_input);
        assert_eq!(formatted, raw_input);
    }

    #[test]
    fn test_long_message_collapse() {
        let long_content = "x".repeat(2000);
        let msg = test_message("user", &long_content);
        let opts = RenderOptions {
            collapse_threshold: 1000,
            ..Default::default()
        };

        let html = render_message(&msg, &opts).unwrap();
        assert!(html.contains("<details"));
        assert!(html.contains("Click to expand"));
    }

    #[test]
    fn test_tool_icons_for_different_tools() {
        // Check that different tools get appropriate Lucide SVG icons
        let tools_and_svg_markers = vec![
            ("Read", "M15 2H6a2 2 0 0 0-2 2v16"), // FileText icon path
            ("Write", "M21.174 6.812"),           // Pencil icon path
            ("Bash", "polyline points=\"4 17 10 11 4 5\""), // Terminal icon
            ("Grep", "circle cx=\"11\" cy=\"11\" r=\"8\""), // Search icon
            ("WebFetch", "circle cx=\"12\" cy=\"12\" r=\"10\""), // Globe icon
        ];

        for (tool_name, svg_marker) in tools_and_svg_markers {
            let tc = ToolCall {
                name: tool_name.to_string(),
                input: "{}".to_string(),
                output: None,
                status: None,
                correlation_id: None,
            };
            let html = render_tool_badge(&tc, &RenderOptions::default());
            assert!(
                html.contains("lucide-icon"),
                "Tool {} should have lucide-icon class",
                tool_name
            );
            assert!(
                html.contains(svg_marker),
                "Tool {} should have SVG marker '{}', got: {}",
                tool_name,
                svg_marker,
                html
            );
        }
    }

    // ========================================================================
    // UTF-8 boundary safety tests
    // ========================================================================

    #[test]
    fn test_truncate_to_char_boundary() {
        // ASCII string
        assert_eq!(truncate_to_char_boundary("hello", 3), 3);
        assert_eq!(truncate_to_char_boundary("hello", 10), 5);

        // UTF-8 multi-byte characters
        // "日本語" = 3 chars, 9 bytes (each char is 3 bytes)
        let japanese = "日本語";
        assert_eq!(japanese.len(), 9);
        // Truncating at byte 4 should back up to byte 3 (end of first char)
        assert_eq!(truncate_to_char_boundary(japanese, 4), 3);
        // Truncating at byte 6 should stay at 6 (end of second char)
        assert_eq!(truncate_to_char_boundary(japanese, 6), 6);
    }

    #[test]
    fn test_long_message_collapse_utf8_safe() {
        // Create a message with multi-byte UTF-8 content that would panic if sliced incorrectly
        let content_with_emoji = "This is a message with emoji 🎉🎊🎈 ".repeat(50);
        let msg = test_message("user", &content_with_emoji);
        let opts = RenderOptions {
            collapse_threshold: 100,
            ..Default::default()
        };

        // Should not panic even though the emoji may be at the slice boundary
        let html = render_message(&msg, &opts).unwrap();
        assert!(html.contains("<details"));
        // The preview should be valid UTF-8 (this would fail if we sliced incorrectly)
        assert!(!html.is_empty());
    }

    #[test]
    fn test_collapse_threshold_uses_character_count() {
        // "é" is 2 bytes in UTF-8, so this string has 60 chars but 120 bytes.
        let msg = test_message("user", &"é".repeat(60));
        let opts = RenderOptions {
            collapse_threshold: 100,
            ..Default::default()
        };

        // Should NOT collapse because threshold is in characters, not bytes.
        let html = render_message(&msg, &opts).unwrap();
        assert!(
            !html.contains("<details"),
            "message should not collapse when char count is below threshold"
        );
    }

    #[test]
    fn test_tool_output_with_unicode_renders_safely() {
        // Create a very long tool output with multi-byte chars
        let long_output_with_unicode = "结果: ".repeat(5000); // Chinese characters

        let msg = Message {
            role: "tool".to_string(),
            content: "Tool result".to_string(),
            timestamp: None,
            tool_call: Some(ToolCall {
                name: "Test".to_string(),
                input: "{}".to_string(),
                output: Some(long_output_with_unicode),
                status: Some(ToolStatus::Success),
                correlation_id: None,
            }),
            index: None,
            author: None,
        };

        // Should not panic with long multi-byte output
        let html = render_message(&msg, &RenderOptions::default()).unwrap();
        // Verify we have a tool badge with full content in popover
        assert!(html.contains("tool-badge"));
        assert!(html.contains("tool-popover-section"));
        // Full content is preserved (no truncation) — popovers scroll
        assert!(html.contains("结果"));
    }

    #[test]
    fn test_format_timestamp_utf8_safe() {
        // Malformed timestamp with multi-byte chars (edge case)
        let weird_ts = "2026-01-25T12:30:00日本語";
        let formatted = format_timestamp(weird_ts);
        // Should not panic and should produce valid output
        assert!(!formatted.is_empty());
    }

    // ========================================================================
    // MessageGroup Rendering Tests
    // ========================================================================

    fn test_tool_call(name: &str) -> ToolCall {
        ToolCall {
            name: name.to_string(),
            input: r#"{"test": "input"}"#.to_string(),
            output: Some("test output".to_string()),
            status: Some(ToolStatus::Success),
            correlation_id: None,
        }
    }

    fn test_tool_call_with_result(name: &str, status: ToolStatus) -> ToolCallWithResult {
        let call = test_tool_call(name);
        let result = ToolResult::new(name, "test output", status);
        ToolCallWithResult::new(call).with_result(result)
    }

    #[test]
    fn test_render_message_group_user() {
        let msg = test_message("user", "Hello, assistant!");
        let group = MessageGroup::user(msg);
        let opts = RenderOptions::default();
        let html = render_message_group(&group, 0, &opts).unwrap();

        assert!(html.contains("message-user"));
        assert!(html.contains("Hello, assistant!"));
        assert!(html.contains(r#"role="article""#));
        assert!(html.contains("lucide-icon")); // Has role icon
    }

    #[test]
    fn test_render_message_group_assistant_with_tools() {
        let msg = test_message("assistant", "Let me read that file.");
        let mut group = MessageGroup::assistant(msg);

        // Add tool calls
        group.add_tool_call(test_tool_call("Read"), Some("toolu_abc123".to_string()));
        assert!(
            group.add_tool_result(
                ToolResult::new("Read", "file contents here", ToolStatus::Success)
                    .with_correlation_id("toolu_abc123"),
            )
        );

        let opts = RenderOptions::default();
        let html = render_message_group(&group, 0, &opts).unwrap();

        assert!(html.contains("message-assistant"));
        assert!(html.contains("Let me read that file."));
        assert!(html.contains("tool-badge")); // Has tool badge
        assert!(html.contains("Read")); // Tool name in badge
        assert!(html.contains(r#"role="group""#)); // Accessibility for tool container
        assert!(html.contains("aria-label")); // Accessible
    }

    #[test]
    fn test_tool_result_uses_exact_correlation_before_name_fallback() {
        let msg = test_message("assistant", "Reading two files.");
        let mut group = MessageGroup::assistant(msg);
        group.add_tool_call(test_tool_call("Read"), Some("toolu_first".to_string()));
        group.add_tool_call(test_tool_call("Read"), Some("toolu_second".to_string()));

        assert!(
            group.add_tool_result(
                ToolResult::new("Read", "second file contents", ToolStatus::Success)
                    .with_correlation_id("toolu_second"),
            )
        );

        assert!(
            group.tool_calls[0].result.is_none(),
            "correlated result must not attach to the first same-name tool call"
        );
        assert_eq!(
            group.tool_calls[1]
                .result
                .as_ref()
                .map(|result| result.content.as_str()),
            Some("second file contents")
        );
    }

    #[test]
    fn test_mismatched_correlated_tool_result_does_not_fall_back_by_name() {
        let msg = test_message("assistant", "Reading a file.");
        let mut group = MessageGroup::assistant(msg);
        group.add_tool_call(test_tool_call("Read"), Some("toolu_expected".to_string()));

        assert!(
            !group.add_tool_result(
                ToolResult::new("Read", "wrong file contents", ToolStatus::Success)
                    .with_correlation_id("toolu_other"),
            )
        );

        assert!(
            group.tool_calls[0].result.is_none(),
            "a result with an explicit mismatched provider ID must not attach by name"
        );
    }

    #[test]
    fn test_tool_call_with_result_preserves_call_correlation_id() {
        let mut call = test_tool_call("Read");
        call.correlation_id = Some("toolu_from_call".to_string());

        let tool = ToolCallWithResult::new(call);

        assert_eq!(tool.correlation_id.as_deref(), Some("toolu_from_call"));
    }

    #[test]
    fn test_render_message_group_multiple_tools() {
        let msg = test_message("assistant", "I'll run several commands.");
        let mut group = MessageGroup::assistant(msg);

        // Add multiple tool calls
        let tools = ["Bash", "Read", "Write"];
        for (i, name) in tools.iter().enumerate() {
            group.add_tool_call(test_tool_call(name), Some(format!("toolu_{}", i)));
        }

        let opts = RenderOptions::default();
        let html = render_message_group(&group, 0, &opts).unwrap();

        // Should have all tool badges
        for tool_name in tools {
            assert!(
                html.contains(tool_name),
                "Should contain badge for {}",
                tool_name
            );
        }
        assert!(html.contains("with 3 tool calls")); // Aria label mentions count
    }

    #[test]
    fn test_render_tool_badges_overflow() {
        // Create more tools than MAX_VISIBLE_BADGES
        let tool_names = [
            "Read", "Write", "Bash", "Glob", "Grep", "WebFetch", "Task", "Search",
        ];
        let tools: Vec<ToolCallWithResult> = tool_names
            .iter()
            .map(|name| test_tool_call_with_result(name, ToolStatus::Success))
            .collect();

        let opts = RenderOptions::default();
        let (html, overflow) = render_tool_badges_with_overflow(&tools, &opts);

        // Should render all badges and hide extras until the overflow control expands them.
        assert!(overflow > 0, "Should have overflow");
        assert_eq!(overflow, tools.len() - MAX_VISIBLE_BADGES);
        for name in tool_names {
            assert!(html.contains(name), "overflow HTML should retain {name}");
        }
        assert_eq!(html.matches("tool-overflow-extra").count(), overflow);

        // Should have overflow badge
        assert!(html.contains("tool-overflow"));
        assert!(html.contains(&format!("+{}", overflow)));
    }

    #[test]
    fn test_render_tool_badges_no_overflow() {
        let tools: Vec<ToolCallWithResult> = ["Read", "Write", "Bash"]
            .iter()
            .map(|name| test_tool_call_with_result(name, ToolStatus::Success))
            .collect();

        let opts = RenderOptions::default();
        let (html, overflow) = render_tool_badges_with_overflow(&tools, &opts);

        assert_eq!(overflow, 0);
        assert!(!html.contains("tool-overflow"));
        assert!(html.contains("Read"));
        assert!(html.contains("Write"));
        assert!(html.contains("Bash"));
    }

    #[test]
    fn test_render_single_tool_badge_success() {
        let tool = test_tool_call_with_result("Bash", ToolStatus::Success);
        let html = render_single_tool_badge(&tool, false);

        assert!(html.contains("tool-badge"));
        assert!(html.contains("tool-status-success"));
        assert!(html.contains("Bash"));
        assert!(html.contains(r#"aria-label="Bash: success""#));
        assert!(html.contains("lucide-icon")); // Has SVG icon
    }

    #[test]
    fn test_render_single_tool_badge_error() {
        let tool = test_tool_call_with_result("Bash", ToolStatus::Error);
        let html = render_single_tool_badge(&tool, false);

        assert!(html.contains("tool-status-error"));
        assert!(html.contains(r#"aria-label="Bash: error""#));
    }

    #[test]
    fn test_render_single_tool_badge_with_inline_popover() {
        let tool = test_tool_call_with_result("Read", ToolStatus::Success);
        let html = render_single_tool_badge(&tool, false);

        assert!(html.contains(r#"data-tool-name="Read""#));
        assert!(html.contains("tool-popover"));
        assert!(html.contains("tool-popover-label"));
    }

    #[test]
    fn test_render_single_tool_badge_can_mark_overflow_extra() {
        let tool = test_tool_call_with_result("Search", ToolStatus::Success);
        let html = render_single_tool_badge(&tool, true);

        assert!(html.contains(r#"class="tool-badge tool-status-success tool-overflow-extra""#));
        assert!(html.contains(r#"data-tool-name="Search""#));
    }

    #[test]
    fn test_get_tool_lucide_icon() {
        // Check icon mappings
        assert!(get_tool_lucide_icon("Bash").contains("polyline")); // Terminal
        assert!(get_tool_lucide_icon("Read").contains("M15 2H6")); // FileText
        let pencil = get_tool_lucide_icon("Write");
        assert!(pencil.contains("M21.174"));
        assert!(pencil.contains("a2 2 0 0 0 .83-.497z"));
        assert!(pencil.contains(r#"<path d="m15 5 4 4"/>"#));
        assert!(!pencil.contains("a2 2 0 0 0 2 0l.43.25"));
        assert!(get_tool_lucide_icon("Glob").contains("circle cx=\"11\"")); // Search
        assert!(get_tool_lucide_icon("WebFetch").contains("circle cx=\"12\" cy=\"12\" r=\"10\"")); // Globe
        assert!(get_tool_lucide_icon("mcp__mcp-agent-mail__send").contains("rect width=\"20\"")); // Mail
        assert!(get_tool_lucide_icon("unknown_tool").contains("path d=\"M14.7 6.3")); // Wrench fallback
    }

    #[test]
    fn test_render_message_groups_empty() {
        let groups: Vec<MessageGroup> = vec![];
        let opts = RenderOptions::default();
        let html = render_message_groups(&groups, &opts).unwrap();

        // Should just have the wrapper if agent class is set
        assert!(html.is_empty() || !html.contains("conversation-messages"));
    }

    #[test]
    fn test_render_message_groups_with_agent_class() {
        let groups = vec![
            MessageGroup::user(test_message("user", "Hello")),
            MessageGroup::assistant(test_message("assistant", "Hi there")),
        ];
        let opts = RenderOptions {
            agent_slug: Some("claude_code".to_string()),
            ..Default::default()
        };
        let html = render_message_groups(&groups, &opts).unwrap();

        assert!(html.contains("agent-claude"));
        assert!(html.contains("conversation-messages"));
        assert!(html.contains("message-user"));
        assert!(html.contains("message-assistant"));
    }

    #[test]
    fn test_render_message_group_system() {
        let msg = test_message("system", "You are a helpful assistant.");
        let group = MessageGroup::system(msg);
        let opts = RenderOptions::default();
        let html = render_message_group(&group, 0, &opts).unwrap();

        assert!(html.contains("message-system"));
        assert!(html.contains("System")); // Author display
        assert!(html.contains("You are a helpful assistant."));
        assert!(html.contains("M9.671 4.136"));
        assert!(html.contains("3.319-1.915"));
        assert!(!html.contains("a2 2 0 0 0-2.73.73"));
    }

    #[test]
    fn test_render_message_group_tool_only() {
        let msg = test_message("tool", "Tool result content");
        let group = MessageGroup::tool_only(msg);
        let opts = RenderOptions::default();
        let html = render_message_group(&group, 0, &opts).unwrap();

        assert!(html.contains("message-tool"));
    }

    #[test]
    fn test_render_message_group_with_timestamp() {
        let mut msg = test_message("user", "Test message");
        msg.timestamp = Some("2026-01-25T14:30:00Z".to_string());
        let group = MessageGroup::user(msg);

        let opts = RenderOptions {
            show_timestamps: true,
            ..Default::default()
        };
        let html = render_message_group(&group, 0, &opts).unwrap();

        assert!(html.contains("<time"));
        assert!(html.contains("datetime="));
        assert!(html.contains("2026-01-25"));
    }

    #[test]
    fn test_render_message_group_without_timestamps() {
        let mut msg = test_message("user", "Test message");
        msg.timestamp = Some("2026-01-25T14:30:00Z".to_string());
        let group = MessageGroup::user(msg);

        let opts = RenderOptions {
            show_timestamps: false,
            ..Default::default()
        };
        let html = render_message_group(&group, 0, &opts).unwrap();

        assert!(!html.contains("<time"));
    }

    #[test]
    fn test_render_message_group_tool_badges_hidden_when_disabled() {
        let msg = test_message("assistant", "Let me check that file.");
        let mut group = MessageGroup::assistant(msg);
        group.add_tool_call(test_tool_call("Read"), None);

        let opts = RenderOptions {
            show_tool_calls: false,
            ..Default::default()
        };
        let html = render_message_group(&group, 0, &opts).unwrap();

        assert!(!html.contains("tool-badge"));
    }

    #[test]
    fn test_render_message_group_with_collapse() {
        let long_content = "x".repeat(2000);
        let msg = test_message("user", &long_content);
        let group = MessageGroup::user(msg);

        let opts = RenderOptions {
            collapse_threshold: 1000,
            ..Default::default()
        };
        let html = render_message_group(&group, 0, &opts).unwrap();

        assert!(html.contains("<details"));
        assert!(html.contains("message-collapse"));
        assert!(html.contains("Click to expand"));
    }

    #[test]
    fn test_render_message_group_anchors() {
        let mut msg = test_message("user", "Test message");
        msg.index = Some(42);
        let group = MessageGroup::user(msg);
        let opts = RenderOptions::default();
        let html = render_message_group(&group, 0, &opts).unwrap();

        assert!(html.contains(r#"id="msg-42""#));
    }

    #[test]
    fn test_render_message_group_uses_fallback_index() {
        // No message index, should use the group index
        let msg = test_message("user", "Test message");
        let group = MessageGroup::user(msg);
        let opts = RenderOptions::default();
        let html = render_message_group(&group, 5, &opts).unwrap();

        assert!(html.contains(r#"id="msg-5""#));
    }

    #[test]
    fn test_tool_badge_preserves_full_input_in_popover() {
        let long_input = r#"{"command": ""#.to_owned() + &"x".repeat(500) + r#""}"#;
        let mut call = test_tool_call("Bash");
        call.input = long_input;
        let tool = ToolCallWithResult::new(call);
        let html = render_single_tool_badge(&tool, false);

        // Inline popovers preserve full content (scrollable), no truncation
        assert!(html.contains("tool-popover-section"));
        assert!(html.contains(&"x".repeat(100))); // Full content present
    }

    #[test]
    fn test_tool_badge_accessibility() {
        let tool = test_tool_call_with_result("Read", ToolStatus::Success);
        let html = render_single_tool_badge(&tool, false);

        // Must be a button (keyboard accessible)
        assert!(html.contains("<button"));
        assert!(html.contains("</button>"));
        // Must have aria-label
        assert!(html.contains("aria-label="));
        // Must have aria-expanded for popover
        assert!(html.contains("aria-expanded="));
    }

    #[test]
    fn test_render_message_groups_all_roles() {
        let groups = vec![
            MessageGroup::user(test_message("user", "User message")),
            MessageGroup::assistant(test_message("assistant", "Assistant response")),
            MessageGroup::system(test_message("system", "System context")),
            MessageGroup::tool_only(test_message("tool", "Tool result")),
        ];
        let opts = RenderOptions::default();
        let html = render_message_groups(&groups, &opts).unwrap();

        assert!(html.contains("message-user"));
        assert!(html.contains("message-assistant"));
        assert!(html.contains("message-system"));
        assert!(html.contains("message-tool"));
    }
}

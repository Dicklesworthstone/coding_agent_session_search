use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, Clone)]
pub struct RedactionConfig {
    /// Redact home directory paths (e.g., /Users/alice -> ~).
    pub redact_home_paths: bool,
    /// Redact usernames in path contexts.
    pub redact_usernames: bool,
    /// Username mappings (real -> fake).
    pub username_map: HashMap<String, String>,
    /// Path prefix replacements.
    pub path_replacements: Vec<(String, String)>,
    /// Custom regex patterns.
    pub custom_patterns: Vec<CustomPattern>,
    /// Apply custom patterns before home and username rewriting.
    pub custom_patterns_first: bool,
    /// Preserve structure but anonymize project directory names.
    pub anonymize_project_names: bool,
    /// Redact hostnames (e.g., internal server names).
    pub redact_hostnames: bool,
    /// Redact email addresses.
    pub redact_emails: bool,
    /// Block export if critical secrets are detected (private keys, cloud credentials).
    pub block_on_critical_secrets: bool,
}

impl Default for RedactionConfig {
    fn default() -> Self {
        Self {
            redact_home_paths: true,
            redact_usernames: true,
            username_map: HashMap::new(),
            path_replacements: Vec::new(),
            custom_patterns: Vec::new(),
            custom_patterns_first: false,
            anonymize_project_names: false,
            redact_hostnames: false,
            redact_emails: true,
            block_on_critical_secrets: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CustomPattern {
    pub name: String,
    pub pattern: Regex,
    pub replacement: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RedactionKind {
    HomePath,
    Username,
    Email,
    Hostname,
    PathReplacement,
    CustomPattern,
    ProjectName,
}

impl RedactionKind {
    pub fn label(self) -> &'static str {
        match self {
            RedactionKind::HomePath => "home_path",
            RedactionKind::Username => "username",
            RedactionKind::Email => "email",
            RedactionKind::Hostname => "hostname",
            RedactionKind::PathReplacement => "path_replace",
            RedactionKind::CustomPattern => "custom_pattern",
            RedactionKind::ProjectName => "project_name",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RedactionChange {
    pub kind: RedactionKind,
}

#[derive(Debug, Clone)]
pub struct RedactedString {
    pub output: String,
    pub changes: Vec<RedactionChange>,
}

#[derive(Debug, Clone, Default)]
pub struct RedactionReport {
    pub total_redactions: usize,
    pub by_kind: HashMap<RedactionKind, usize>,
    pub samples: Vec<RedactionSample>,
    pub scanned_conversations: usize,
    pub scanned_messages: usize,
    pub truncated: bool,
    max_samples: usize,
}

#[derive(Debug, Clone)]
pub struct RedactionSample {
    pub location: String,
    pub kinds: Vec<RedactionKind>,
}

pub struct RedactionEngine {
    config: RedactionConfig,
    home_str: Option<String>,
    username_patterns: Vec<(Regex, String)>,
    project_map: Mutex<HashMap<String, String>>,
    project_counter: AtomicUsize,
}

pub const SWARM_REDACTION_POLICY: &str = "strict";
pub const SWARM_MAIL_BODY_OMITTED: &str = "[MAIL_BODY_OMITTED]";
pub const SWARM_ENV_VALUE_REDACTED: &str = "[ENV_VALUE_REDACTED]";
pub const SWARM_SECRET_ENV_ASSIGNMENT_REDACTED: &str = "[SECRET_ENV_REDACTED]";
pub const SWARM_SECRET_LITERAL_REDACTED: &str = "[SECRET_REDACTED]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwarmEvidenceField {
    SensitivePath,
    CommandArgument,
    EnvironmentValue,
    MailboxSnippet,
    EvidenceReference,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SwarmEvidenceRedactionConfig {
    pub include_mail_body_snippets: bool,
    pub include_raw_session_content: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmEvidenceRedactionReport {
    pub redaction_policy: &'static str,
    pub raw_session_content_included: bool,
    pub mail_body_snippets_included: bool,
    pub redaction_applied: bool,
    pub sensitive_paths_scrubbed: usize,
    pub command_arguments_scrubbed: usize,
    pub env_values_scrubbed: usize,
    pub mailbox_snippets_omitted: usize,
    pub evidence_references_scrubbed: usize,
    pub opt_in_boundary: &'static str,
}

impl Default for SwarmEvidenceRedactionReport {
    fn default() -> Self {
        Self {
            redaction_policy: SWARM_REDACTION_POLICY,
            raw_session_content_included: false,
            mail_body_snippets_included: false,
            redaction_applied: false,
            sensitive_paths_scrubbed: 0,
            command_arguments_scrubbed: 0,
            env_values_scrubbed: 0,
            mailbox_snippets_omitted: 0,
            evidence_references_scrubbed: 0,
            opt_in_boundary: "mail body snippets require --include-evidence; raw session content is unsupported in cass.swarm.status.v1",
        }
    }
}

pub struct SwarmEvidenceRedactor {
    engine: RedactionEngine,
    report: SwarmEvidenceRedactionReport,
}

impl SwarmEvidenceRedactor {
    pub fn strict_default() -> Self {
        Self::new(SwarmEvidenceRedactionConfig::default())
    }

    pub fn new(config: SwarmEvidenceRedactionConfig) -> Self {
        let engine = RedactionEngine::new(swarm_evidence_redaction_config());
        let report = SwarmEvidenceRedactionReport {
            raw_session_content_included: false,
            mail_body_snippets_included: config.include_mail_body_snippets,
            ..Default::default()
        };
        Self { engine, report }
    }

    pub fn redact_sensitive_path(&mut self, value: &str) -> String {
        let redacted = redact_swarm_scalar_with_engine(&self.engine, value);
        self.record(
            SwarmEvidenceField::SensitivePath,
            redacted.changes.len(),
            value != redacted.output,
        );
        redacted.output
    }

    pub fn redact_command_argument(&mut self, value: &str) -> String {
        let redacted = redact_swarm_scalar_with_engine(&self.engine, value);
        self.record(
            SwarmEvidenceField::CommandArgument,
            redacted.changes.len(),
            value != redacted.output,
        );
        redacted.output
    }

    pub fn redact_environment_value(&mut self, value: &str) -> String {
        if value.is_empty() {
            return String::new();
        }
        self.record(SwarmEvidenceField::EnvironmentValue, 1, true);
        SWARM_ENV_VALUE_REDACTED.to_string()
    }

    pub fn redact_mail_body_snippet(&mut self, value: &str) -> String {
        if !self.report.mail_body_snippets_included {
            self.record(SwarmEvidenceField::MailboxSnippet, 1, true);
            return SWARM_MAIL_BODY_OMITTED.to_string();
        }

        let redacted = redact_swarm_scalar_with_engine(&self.engine, value);
        if !redacted.changes.is_empty() || value != redacted.output {
            self.report.redaction_applied = true;
        }
        redacted.output
    }

    pub fn redact_evidence_reference(&mut self, value: &str) -> String {
        let redacted = redact_swarm_scalar_with_engine(&self.engine, value);
        self.record(
            SwarmEvidenceField::EvidenceReference,
            redacted.changes.len(),
            value != redacted.output,
        );
        redacted.output
    }

    pub fn report(&self) -> SwarmEvidenceRedactionReport {
        self.report.clone()
    }

    fn record(&mut self, field: SwarmEvidenceField, change_count: usize, changed: bool) {
        if change_count == 0 && !changed {
            return;
        }
        self.report.redaction_applied = true;
        let count = change_count.max(1);
        match field {
            SwarmEvidenceField::SensitivePath => self.report.sensitive_paths_scrubbed += count,
            SwarmEvidenceField::CommandArgument => self.report.command_arguments_scrubbed += count,
            SwarmEvidenceField::EnvironmentValue => self.report.env_values_scrubbed += count,
            SwarmEvidenceField::MailboxSnippet => self.report.mailbox_snippets_omitted += count,
            SwarmEvidenceField::EvidenceReference => {
                self.report.evidence_references_scrubbed += count;
            }
        }
    }
}

impl RedactionEngine {
    pub fn new(config: RedactionConfig) -> Self {
        let home_dir = directories::UserDirs::new().map(|u| u.home_dir().to_path_buf());
        let home_str = home_dir.as_ref().map(|p| p.to_string_lossy().to_string());

        let username_patterns = build_username_patterns(
            config.redact_usernames,
            &config.username_map,
            home_dir.as_ref(),
        );

        Self {
            config,
            home_str,
            username_patterns,
            project_map: Mutex::new(HashMap::new()),
            project_counter: AtomicUsize::new(0),
        }
    }

    pub fn redact_text(&self, input: &str) -> RedactedString {
        self.redact_internal(input, false)
    }

    pub fn redact_path(&self, input: &str) -> RedactedString {
        self.redact_internal(input, false)
    }

    pub fn redact_workspace(&self, input: &str) -> RedactedString {
        self.redact_internal(input, true)
    }

    fn redact_internal(&self, input: &str, anonymize_project: bool) -> RedactedString {
        let mut output = input.to_string();
        let mut changes = Vec::new();

        if self.config.custom_patterns_first {
            self.apply_custom_patterns(&mut output, &mut changes);
        }

        if self.config.redact_home_paths
            && let Some(home_str) = &self.home_str
            && let Some(redacted) = replace_home_path_prefixes(&output, home_str)
        {
            output = redacted;
            changes.push(RedactionChange {
                kind: RedactionKind::HomePath,
            });
        }

        if self.config.redact_usernames {
            for (pattern, replacement) in &self.username_patterns {
                if pattern.is_match(&output) {
                    let replaced = pattern.replace_all(&output, |caps: &regex::Captures| {
                        format!("{}{}{}", &caps["prefix"], replacement, &caps["suffix"])
                    });
                    output = replaced.to_string();
                    changes.push(RedactionChange {
                        kind: RedactionKind::Username,
                    });
                }
            }
        }

        for (from, to) in &self.config.path_replacements {
            if output.contains(from) {
                output = output.replace(from, to);
                changes.push(RedactionChange {
                    kind: RedactionKind::PathReplacement,
                });
            }
        }

        if self.config.redact_emails && EMAIL_RE.is_match(&output) {
            output = EMAIL_RE
                .replace_all(&output, "[EMAIL_REDACTED]")
                .to_string();
            changes.push(RedactionChange {
                kind: RedactionKind::Email,
            });
        }

        if self.config.redact_hostnames && URL_HOST_RE.is_match(&output) {
            output = URL_HOST_RE
                .replace_all(&output, |caps: &regex::Captures| {
                    let scheme = caps.name("scheme").map_or("", |m| m.as_str());
                    let userinfo = caps.name("userinfo").map_or("", |m| m.as_str());
                    let port = caps.name("port").map_or("", |m| m.as_str());
                    if userinfo.is_empty() {
                        format!("{scheme}://[HOST_REDACTED]{port}")
                    } else {
                        format!("{scheme}://[USERINFO_REDACTED]@[HOST_REDACTED]{port}")
                    }
                })
                .to_string();
            changes.push(RedactionChange {
                kind: RedactionKind::Hostname,
            });
        }

        if !self.config.custom_patterns_first {
            self.apply_custom_patterns(&mut output, &mut changes);
        }

        if anonymize_project
            && self.config.anonymize_project_names
            && let Some(redacted) =
                anonymize_last_segment(&output, |name| self.map_project_name(name))
            && redacted != output
        {
            changes.push(RedactionChange {
                kind: RedactionKind::ProjectName,
            });
            output = redacted;
        }

        RedactedString { output, changes }
    }

    fn apply_custom_patterns(&self, output: &mut String, changes: &mut Vec<RedactionChange>) {
        for pattern in &self.config.custom_patterns {
            if pattern.enabled && pattern.pattern.is_match(output) {
                *output = pattern
                    .pattern
                    .replace_all(output, pattern.replacement.as_str())
                    .to_string();
                changes.push(RedactionChange {
                    kind: RedactionKind::CustomPattern,
                });
            }
        }
    }

    fn map_project_name(&self, name: &str) -> String {
        let mut map = self
            .project_map
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = map.get(name) {
            return existing.clone();
        }

        let next = self.project_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let anonymized = format!("project-{}", next);
        map.insert(name.to_string(), anonymized.clone());
        anonymized
    }
}

pub fn swarm_evidence_redaction_config() -> RedactionConfig {
    swarm_evidence_redaction_config_for_temp_root(&std::env::temp_dir())
}

fn swarm_evidence_redaction_config_for_temp_root(temp_dir: &Path) -> RedactionConfig {
    let mut config = RedactionConfig {
        anonymize_project_names: true,
        redact_hostnames: true,
        // Match the original absolute path: shortening a home prefix to `~`
        // first would expose its private project and session-name suffix.
        custom_patterns_first: true,
        ..Default::default()
    };
    // Temporary archives can contain the same private paths as home-based
    // archives, including an operator's nonstandard TMPDIR. Match the whole
    // path so replacing only its root does not expose project/session names.
    let temp_dir = temp_dir.to_string_lossy();
    let temp_root = temp_dir.trim_end_matches(['/', '\\']);
    let configured_temp_prefix = if temp_root.is_empty() {
        String::new()
    } else {
        format!(r"|{}[/\\]", regex::escape(temp_root))
    };
    let private_path_prefix = format!(
        r"(?i)(?:/home/|/Users/|[A-Z]:\\Users\\|/data/projects/|/(?:private/)?tmp/|/(?:private/)?var/(?:tmp|folders)/|[A-Z]:\\Windows\\Temp\\{configured_temp_prefix})"
    );
    config.custom_patterns.push(CustomPattern {
        name: "absolute_path_with_spaces".to_string(),
        pattern: Regex::new(&format!(r#"{private_path_prefix}[^"'<>;,)#\r\n]+"#))
            .expect("swarm absolute path redaction regex must compile"),
        replacement: "[REDACTED_PATH]".to_string(),
        enabled: true,
    });
    config.custom_patterns.push(CustomPattern {
        name: "absolute_path".to_string(),
        pattern: Regex::new(&format!(r#"{private_path_prefix}[^\s"'<>;,)#]+"#))
            .expect("swarm absolute path redaction regex must compile"),
        replacement: "[REDACTED_PATH]".to_string(),
        enabled: true,
    });
    config.custom_patterns.push(CustomPattern {
        name: "secret_env_assignment".to_string(),
        pattern: Regex::new(
            r#"(?i)\b(?:TOKEN|SECRET|KEY|PASSWORD|PASS|CREDENTIAL|AUTH|[A-Z_][A-Z0-9_]*(?:TOKEN|SECRET|KEY|PASSWORD|PASS|CREDENTIAL|AUTH)[A-Z0-9_]*)=(?:"(?:\\(?s:.)|[^"\\])*(?:"|(?:\\)?\z)|'(?:\\(?s:.)|[^'\\])*(?:'|(?:\\)?\z)|[^\s]+)"#,
        )
        .expect("swarm secret env redaction regex must compile"),
        replacement: SWARM_SECRET_ENV_ASSIGNMENT_REDACTED.to_string(),
        enabled: true,
    });
    config.custom_patterns.push(CustomPattern {
        name: "bearer_secret".to_string(),
        pattern: Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}")
            .expect("swarm bearer redaction regex must compile"),
        replacement: format!("Bearer {SWARM_SECRET_LITERAL_REDACTED}"),
        enabled: true,
    });
    config.custom_patterns.push(CustomPattern {
        name: "api_key_literal".to_string(),
        pattern: Regex::new(
            r"(?i)\b(?:sk-(?:ant-)?[A-Za-z0-9_-]{8,}|gh[pousr]_[A-Za-z0-9_]{8,}|github_pat_[A-Za-z0-9_]{8,}|(?:AKIA|ASIA)[A-Z0-9]{16})\b",
        )
        .expect("swarm API key literal redaction regex must compile"),
        replacement: SWARM_SECRET_LITERAL_REDACTED.to_string(),
        enabled: true,
    });
    config
}

pub fn redact_swarm_text(input: &str) -> String {
    let engine = RedactionEngine::new(swarm_evidence_redaction_config());
    redact_swarm_scalar_with_engine(&engine, input).output
}

pub fn redact_swarm_json_value(value: &Value) -> Value {
    let engine = RedactionEngine::new(swarm_evidence_redaction_config());
    // Inspect original keys and encoded JSON before a scalar rewrite can hide
    // a field's credential semantics or consume a JSON quote's escape. The
    // scalar policy still preserves precise swarm markers and RCH admission.
    crate::indexer::redact_secrets::redact_json_with_text_redactor(value, &mut |text| {
        redact_swarm_plain_scalar_with_engine(&engine, text).output
    })
}

/// Fixed markers for the original spans admitted by the swarm policy.
fn swarm_pattern_marker(name: &str) -> Option<&'static str> {
    match name {
        "absolute_path_with_spaces" | "absolute_path" => Some("[REDACTED_PATH]"),
        "secret_env_assignment" => Some(SWARM_SECRET_ENV_ASSIGNMENT_REDACTED),
        "bearer_secret" => Some("Bearer [SECRET_REDACTED]"),
        "api_key_literal" => Some(SWARM_SECRET_LITERAL_REDACTED),
        _ => None,
    }
}

/// Preserve complete original credential and private-path spans before any
/// rewrite can erase a recognizer's prefix. Select one fixed marker for each
/// union; never retain a partially transformed credential.
fn redact_swarm_original_scalar(engine: &RedactionEngine, input: &str) -> RedactedString {
    let patterns = &engine.config.custom_patterns;
    let canonical_class = patterns.len();
    let mut applied = vec![false; canonical_class + 1];
    let admitted = crate::indexer::redact_secrets::redact_text_with_additional_patterns(
        input,
        patterns
            .iter()
            .filter(|pattern| pattern.enabled && swarm_pattern_marker(&pattern.name).is_some())
            .map(|pattern| &pattern.pattern),
        |span| {
            for (idx, pattern) in patterns.iter().enumerate() {
                if !pattern.enabled {
                    continue;
                }
                let Some(marker) = swarm_pattern_marker(&pattern.name) else {
                    continue;
                };
                if pattern
                    .pattern
                    .find(span)
                    .is_some_and(|found| found.start() == 0)
                {
                    applied[idx] = true;
                    return marker;
                }
            }
            applied[canonical_class] = true;
            "[REDACTED]"
        },
    );
    let mut redacted = engine.redact_text(admitted.as_ref());
    // Count each emitted pattern class once, matching the existing report's
    // per-class accounting without retaining source secret bytes.
    redacted
        .changes
        .extend(
            applied
                .into_iter()
                .filter(|applied| *applied)
                .map(|_| RedactionChange {
                    kind: RedactionKind::CustomPattern,
                }),
        );
    redacted
}

fn apply_swarm_secret_floor(mut redacted: RedactedString) -> RedactedString {
    let floored = crate::indexer::redact_secrets::redact_text(&redacted.output).into_owned();
    if floored != redacted.output {
        redacted.output = floored;
        // `changes` counts pattern-class passes rather than individual matches.
        // Record one safe synthetic entry so the swarm evidence report remains
        // truthful without retaining any source secret bytes.
        redacted.changes.push(RedactionChange {
            kind: RedactionKind::CustomPattern,
        });
    }
    redacted
}

/// Plain-text callback for the shared JSON walker. Do not restart JSON parsing
/// here: malformed quoted prose reaches this callback unchanged, and restarting
/// the walker would recurse without consuming input or its encoded-depth budget.
fn redact_swarm_plain_scalar_with_engine(engine: &RedactionEngine, input: &str) -> RedactedString {
    apply_swarm_secret_floor(
        redact_rch_command(engine, input)
            .unwrap_or_else(|| redact_swarm_original_scalar(engine, input)),
    )
}

fn redact_swarm_structured_scalar(engine: &RedactionEngine, input: &str) -> RedactedString {
    let mut original = None;
    let output = crate::indexer::redact_secrets::redact_content_with_text_redactor(
        input,
        &mut |text| {
            let redacted = redact_swarm_plain_scalar_with_engine(engine, text);
            if original.is_none() {
                original = Some((redacted.output.clone(), redacted.changes));
            }
            redacted.output
        },
    );
    // Reconciliation may inspect the same credential more than once. Preserve
    // the original policy's counts only when that exact output is selected;
    // otherwise record one structural transformation of the containing field.
    let mut changes = match original {
        Some((original_output, changes)) if output == original_output => changes,
        _ => Vec::new(),
    };
    if output != input && changes.is_empty() {
        changes.push(RedactionChange {
            kind: RedactionKind::CustomPattern,
        });
    }
    apply_swarm_secret_floor(RedactedString { output, changes })
}

/// Swarm evidence can contain live tool output that never passed ingestion.
/// Apply the shared structured credential policy to text as well as JSON nodes.
fn redact_swarm_scalar_with_engine(engine: &RedactionEngine, input: &str) -> RedactedString {
    // Admit the original command before a JSON rewrite can conceal unsafe shell
    // syntax. Each decoded word receives structural inspection below, without
    // treating a partial command split around a JSON span as a new command.
    match redact_rch_command(engine, input) {
        Some(redacted) => apply_swarm_secret_floor(redacted),
        None => redact_swarm_structured_scalar(engine, input),
    }
}

// Only recognized RCH cargo invocations supply enough context to distinguish
// shell word boundaries from private paths in arbitrary prose. Decode adjacent
// quoted fragments together before redaction; never interpret or execute them.
fn redact_rch_command(engine: &RedactionEngine, input: &str) -> Option<RedactedString> {
    let rest = input.strip_prefix("rch exec -- env ")?;
    let refused = || RedactedString {
        output: "[REDACTED_COMMAND]".to_string(),
        changes: vec![RedactionChange {
            kind: RedactionKind::CustomPattern,
        }],
    };
    let mut words = Vec::new();
    let mut word = String::new();
    let mut word_started = false;
    let mut quote = None;
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        if matches!(ch, '\n' | '\r') {
            return Some(refused());
        }
        match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (None, '\'' | '"') => {
                word_started = true;
                quote = Some(ch);
            }
            (None | Some('"'), '\\') => {
                let Some(next) = chars.next() else {
                    return Some(refused());
                };
                if matches!(next, '\n' | '\r') {
                    return Some(refused());
                }
                if quote.is_none() && !matches!(next, ' ' | '\t' | '\'' | '"' | '\\') {
                    return Some(refused());
                }
                // Preserve Windows separators and double-quoted shell escapes
                // that are not quote/backslash escapes.
                if quote == Some('"') && !matches!(next, '"' | '\\' | '$' | '`') {
                    word.push('\\');
                }
                word.push(next);
                word_started = true;
            }
            (None, ' ' | '\t') => {
                if word_started {
                    words.push(std::mem::take(&mut word));
                    word_started = false;
                }
            }
            (_, '\n' | '\r' | '$' | '`') | (None, ';' | '|' | '&' | '<' | '>') => {
                return Some(refused());
            }
            _ => {
                word.push(ch);
                word_started = true;
            }
        }
    }
    if quote.is_some() {
        return Some(refused());
    }
    if word_started {
        words.push(word);
    }
    let assignment_count = words
        .iter()
        .take_while(|word| {
            word.as_str() == SWARM_SECRET_ENV_ASSIGNMENT_REDACTED
                || word.split_once('=').is_some_and(|(name, _)| {
                    !name.is_empty()
                        && name.bytes().enumerate().all(|(idx, ch)| {
                            ch == b'_'
                                || ch.is_ascii_alphabetic()
                                || (idx > 0 && ch.is_ascii_digit())
                        })
                })
        })
        .count();
    if words.get(assignment_count).map(String::as_str) != Some("cargo")
        || !matches!(
            words.get(assignment_count + 1).map(String::as_str),
            Some("test" | "clippy" | "check" | "build" | "fmt" | "bench")
        )
    {
        return Some(refused());
    }
    let mut output = String::from("rch exec -- env");
    let mut changes = Vec::new();
    for (idx, word) in words.into_iter().enumerate() {
        let mut redacted = redact_swarm_structured_scalar(engine, &word);
        if redacted.output != word
            && redacted
                .output
                .contains(SWARM_SECRET_ENV_ASSIGNMENT_REDACTED)
        {
            redacted.output = SWARM_SECRET_ENV_ASSIGNMENT_REDACTED.to_string();
        } else if redacted.output != word && redacted.output.contains("[REDACTED_PATH]") {
            // A decoded shell word can contain literal quotes or punctuation
            // that delimit prose regexes. Once private, hide its entire value.
            redacted.output = if idx < assignment_count
                && let Some((name, _)) = word.split_once('=')
            {
                engine
                    .redact_text(&format!("{name}=[REDACTED_PATH]"))
                    .output
            } else {
                "[REDACTED_PATH]".to_string()
            };
        }
        output.push(' ');
        output.push_str(&redacted.output);
        changes.extend(redacted.changes);
    }
    Some(RedactedString { output, changes })
}

static EMAIL_RE: once_cell::sync::Lazy<Regex> = once_cell::sync::Lazy::new(|| {
    Regex::new(r"(?i)\b[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}\b")
        .expect("email redaction regex must compile")
});

static URL_HOST_RE: once_cell::sync::Lazy<Regex> = once_cell::sync::Lazy::new(|| {
    Regex::new(
        r"(?i)\b(?P<scheme>https?|ssh|wss?)://(?:(?P<userinfo>[^\s/@]+)@)?(?P<host>\[[0-9A-F:.]+\]|[A-Z0-9](?:[A-Z0-9.-]{0,253}[A-Z0-9])?)(?P<port>:\d+)?",
    )
    .expect("URL hostname redaction regex must compile")
});

impl RedactionReport {
    pub fn new(max_samples: usize) -> Self {
        Self {
            max_samples,
            ..Default::default()
        }
    }

    pub fn record(&mut self, location: &str, changes: &[RedactionChange]) {
        if changes.is_empty() {
            return;
        }

        self.total_redactions += changes.len();
        for change in changes {
            *self.by_kind.entry(change.kind).or_insert(0) += 1;
        }

        if self.samples.len() < self.max_samples {
            let mut kinds = Vec::new();
            for change in changes {
                if !kinds.contains(&change.kind) {
                    kinds.push(change.kind);
                }
            }
            self.samples.push(RedactionSample {
                location: sanitize_report_location(location),
                kinds,
            });
        }
    }
}

fn sanitize_report_location(location: &str) -> String {
    if !location.is_empty()
        && location.len() <= 64
        && location
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        location.to_string()
    } else {
        "[redacted-location]".to_string()
    }
}

fn build_username_patterns(
    redact_usernames: bool,
    username_map: &HashMap<String, String>,
    home_dir: Option<&PathBuf>,
) -> Vec<(Regex, String)> {
    if !redact_usernames {
        return Vec::new();
    }

    let mut patterns = Vec::new();

    for (from, to) in username_map {
        if let Some(pattern) = build_username_pattern(from, to) {
            patterns.push(pattern);
        }
    }

    if let Some(home) = home_dir
        && let Some(username) = home.file_name().and_then(|s| s.to_str())
        && let Some(pattern) = build_username_pattern(username, "user")
    {
        patterns.push(pattern);
    }

    patterns
}

fn build_username_pattern(username: &str, replacement: &str) -> Option<(Regex, String)> {
    // A username equal to its replacement would "redact" forever: every pass
    // reports a change, so a verifier rescanning redacted text never converges.
    if username.is_empty() || username == replacement {
        return None;
    }
    let escaped = regex::escape(username);
    let pattern = format!(
        r"(?P<prefix>/Users/|/home/|\\Users\\){}(?P<suffix>[/\\])",
        escaped
    );
    let regex = Regex::new(&pattern).ok()?;
    Some((regex, replacement.to_string()))
}

fn anonymize_last_segment<F>(path: &str, map_name: F) -> Option<String>
where
    F: FnOnce(&str) -> String,
{
    let (sep, idx) = find_last_separator(path)?;
    let last = &path[idx + sep.len_utf8()..];
    if last.is_empty() {
        return None;
    }
    let replacement = map_name(last);
    Some(format!("{}{}", &path[..idx + sep.len_utf8()], replacement))
}

fn replace_home_path_prefixes(input: &str, home_str: &str) -> Option<String> {
    if home_str.is_empty() {
        return None;
    }

    let mut output = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut changed = false;

    for (idx, matched) in input.match_indices(home_str) {
        let after_idx = idx + matched.len();
        let next_char = input[after_idx..].chars().next();
        if !matches!(next_char, None | Some('/' | '\\')) {
            continue;
        }

        changed = true;
        output.push_str(&input[cursor..idx]);
        output.push('~');
        cursor = after_idx;
    }

    if !changed {
        return None;
    }

    output.push_str(&input[cursor..]);
    Some(output)
}

fn find_last_separator(path: &str) -> Option<(char, usize)> {
    let slash_idx = path.rfind('/');
    let backslash_idx = path.rfind('\\');

    match (slash_idx, backslash_idx) {
        (Some(slash), Some(backslash)) => {
            if slash > backslash {
                Some(('/', slash))
            } else {
                Some(('\\', backslash))
            }
        }
        (Some(slash), None) => Some(('/', slash)),
        (None, Some(backslash)) => Some(('\\', backslash)),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine_with_context(home: &str) -> RedactionEngine {
        let config = RedactionConfig::default();
        let home_dir = PathBuf::from(home);
        let home_str = Some(home.to_string());
        let username_patterns = build_username_patterns(
            config.redact_usernames,
            &config.username_map,
            Some(&home_dir),
        );

        RedactionEngine {
            config,
            home_str,
            username_patterns,
            project_map: Mutex::new(HashMap::new()),
            project_counter: AtomicUsize::new(0),
        }
    }

    #[test]
    fn test_home_path_redaction() {
        let engine = engine_with_context("/home/alice");
        let result = engine.redact_text("/home/alice/projects/cass/src/main.rs");
        assert!(result.output.contains("~/projects"));
    }

    #[test]
    fn test_home_path_redaction_respects_segment_boundaries() {
        let engine = engine_with_context("/home/alice");
        let input = "/home/alice2/projects/cass/src/main.rs";
        let result = engine.redact_text(input);
        assert_eq!(result.output, input);
        assert!(result.changes.is_empty());
    }

    #[test]
    fn test_username_redaction_in_paths() {
        let mut engine = engine_with_context("/home/alice");
        engine.config.redact_home_paths = false;
        let result = engine.redact_text("Error in /home/alice/projects/app.rs");
        assert!(result.output.contains("/home/user/"));
    }

    #[test]
    fn redacted_paths_rescan_clean_even_for_an_account_named_user() {
        for home in ["/home/alice", "/home/user"] {
            let mut engine = engine_with_context(home);
            engine.config.redact_home_paths = false;
            let once = engine.redact_text(&format!("Error in {home}/projects/app.rs"));
            assert_eq!(once.output, "Error in /home/user/projects/app.rs");
            let again = engine.redact_text(&once.output);
            assert!(
                again.changes.is_empty(),
                "{home}: a second pass must find nothing to redact, got {:?}",
                again.changes
            );
        }
        // Negative: a different account's path is still rewritten.
        let mut engine = engine_with_context("/home/alice");
        engine.config.redact_home_paths = false;
        assert!(
            !engine
                .redact_text("/home/alice/notes.txt")
                .changes
                .is_empty()
        );
    }

    #[test]
    fn test_custom_pattern_redaction() {
        let mut config = RedactionConfig::default();
        config.custom_patterns.push(CustomPattern {
            name: "codename".to_string(),
            pattern: Regex::new(r"Project\s+Falcon").unwrap(),
            replacement: "Project X".to_string(),
            enabled: true,
        });
        let engine = RedactionEngine::new(config);
        let result = engine.redact_text("Working on Project Falcon");
        assert_eq!(result.output, "Working on Project X");
    }

    #[test]
    fn test_project_anonymization() {
        let config = RedactionConfig {
            anonymize_project_names: true,
            ..Default::default()
        };
        let engine = RedactionEngine::new(config);

        let result1 = engine.redact_workspace("/home/alice/project-alpha");
        let result2 = engine.redact_workspace("/home/alice/project-alpha");
        assert!(result1.output.contains("project-1"));
        assert!(result2.output.contains("project-1"));
    }

    #[test]
    fn test_email_redaction_enabled() {
        let engine = engine_with_context("/home/alice");
        let result = engine.redact_text("Contact me at alice@example.com for details");
        assert!(!result.output.contains("alice@example.com"));
        assert!(result.output.contains("[EMAIL_REDACTED]"));
        assert!(
            result
                .changes
                .iter()
                .any(|change| change.kind == RedactionKind::Email)
        );
    }

    #[test]
    fn test_email_redaction_disabled() {
        let config = RedactionConfig {
            redact_emails: false,
            ..Default::default()
        };
        let engine = RedactionEngine::new(config);
        let result = engine.redact_text("Email bob@example.com");
        assert!(result.output.contains("bob@example.com"));
    }

    #[test]
    fn test_hostname_redaction_in_urls() {
        let config = RedactionConfig {
            redact_hostnames: true,
            redact_emails: false,
            ..Default::default()
        };
        let engine = RedactionEngine::new(config);
        let result = engine.redact_text("Fetch https://internal.example.corp:8443/api now");
        assert!(result.output.contains("https://[HOST_REDACTED]:8443/api"));
        assert!(
            result
                .changes
                .iter()
                .any(|change| change.kind == RedactionKind::Hostname)
        );
    }

    #[test]
    fn test_hostname_redaction_redacts_url_userinfo() {
        let config = RedactionConfig {
            redact_hostnames: true,
            redact_emails: false,
            ..Default::default()
        };
        let engine = RedactionEngine::new(config);

        let token_result = engine.redact_text("Fetch https://token@internal.example.corp/api");
        assert_eq!(
            token_result.output,
            "Fetch https://[USERINFO_REDACTED]@[HOST_REDACTED]/api"
        );
        assert!(!token_result.output.contains("token"));

        let password_result =
            engine.redact_text("Clone ssh://alice:secret@git.internal.example.corp:2222/repo");
        assert_eq!(
            password_result.output,
            "Clone ssh://[USERINFO_REDACTED]@[HOST_REDACTED]:2222/repo"
        );
        assert!(!password_result.output.contains("alice:secret"));
    }

    #[test]
    fn test_hostname_redaction_covers_single_label_and_ip_hosts() -> Result<(), &'static str> {
        let config = RedactionConfig {
            redact_hostnames: true,
            redact_emails: false,
            ..Default::default()
        };
        let engine = RedactionEngine::new(config);

        for (input, expected) in [
            (
                "Open http://trj:8000/status",
                "Open http://[HOST_REDACTED]:8000/status",
            ),
            (
                "Open http://localhost:8000/status",
                "Open http://[HOST_REDACTED]:8000/status",
            ),
            (
                "Fetch https://192.168.1.124:8443/api",
                "Fetch https://[HOST_REDACTED]:8443/api",
            ),
            (
                "Fetch http://[::1]:8000/health",
                "Fetch http://[HOST_REDACTED]:8000/health",
            ),
        ] {
            let result = engine.redact_text(input);

            if !result.output.as_str().eq(expected) {
                return Err("hostname redaction output mismatch");
            }
            if !result
                .changes
                .iter()
                .any(|change| change.kind == RedactionKind::Hostname)
            {
                return Err("hostname redaction change missing");
            }
        }

        Ok(())
    }

    #[test]
    fn test_hostname_redaction_preserves_non_url_paths() {
        let config = RedactionConfig {
            redact_hostnames: true,
            redact_home_paths: false,
            redact_usernames: false,
            ..Default::default()
        };
        let engine = RedactionEngine::new(config);
        let input = "/home/alice/project/main.rs";
        let result = engine.redact_text(input);
        assert_eq!(result.output, input);
    }

    #[test]
    fn swarm_evidence_redactor_scrubs_paths_secrets_and_omits_mail_by_default() {
        let mut redactor = SwarmEvidenceRedactor::strict_default();

        let path = redactor.redact_sensitive_path("/home/alice/private-client/src/lib.rs");
        assert_eq!(path, "[REDACTED_PATH]");

        let command = redactor.redact_command_argument(
            "rch exec -- env TOKEN=SECRET_VALUE CARGO_TARGET_DIR=/home/alice/build cargo test",
        );
        assert!(!command.contains("SECRET_VALUE"));
        assert!(!command.contains("/home/alice"));
        assert!(!command.contains("TOKEN="));
        assert!(command.contains(SWARM_SECRET_ENV_ASSIGNMENT_REDACTED));
        assert!(command.contains("CARGO_TARGET_DIR=[REDACTED_PATH]"));
        assert!(command.ends_with(" cargo test"));

        let env_value = redactor.redact_environment_value("sk-live-secret");
        assert_eq!(env_value, SWARM_ENV_VALUE_REDACTED);

        let snippet = redactor.redact_mail_body_snippet(
            "Please inspect /Users/alice/acme and email alice@example.com",
        );
        assert_eq!(snippet, SWARM_MAIL_BODY_OMITTED);

        let evidence_ref = redactor
            .redact_evidence_reference("pack:///data/projects/private-client/session.jsonl#L44");
        assert_eq!(evidence_ref, "pack://[REDACTED_PATH]#L44");
        assert!(!evidence_ref.contains("/data/projects/private-client"));

        let report = redactor.report();
        assert_eq!(report.redaction_policy, SWARM_REDACTION_POLICY);
        assert!(!report.raw_session_content_included);
        assert!(!report.mail_body_snippets_included);
        assert!(report.redaction_applied);
        assert!(report.sensitive_paths_scrubbed >= 1);
        assert!(report.command_arguments_scrubbed >= 2);
        assert_eq!(report.env_values_scrubbed, 1);
        assert_eq!(report.mailbox_snippets_omitted, 1);
        assert!(report.evidence_references_scrubbed >= 1);
    }

    #[test]
    fn swarm_evidence_mail_snippet_opt_in_still_redacts_content() {
        let mut redactor = SwarmEvidenceRedactor::new(SwarmEvidenceRedactionConfig {
            include_mail_body_snippets: true,
            include_raw_session_content: false,
        });

        let snippet =
            redactor.redact_mail_body_snippet("Contact alice@example.com about /home/alice/secret");

        assert!(redactor.report().mail_body_snippets_included);
        assert!(snippet.contains("[EMAIL_REDACTED]"));
        assert!(snippet.contains("[REDACTED_PATH]"));
        assert!(!snippet.contains("alice@example.com"));
        assert!(!snippet.contains("/home/alice"));
    }

    #[test]
    fn strict_swarm_redaction_applies_the_canonical_secret_floor() {
        let private_key = "before\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA";
        let jwt = "eyJhbGciOiJIUzI1NiJ9.cGF5bG9hZDEyMzQ1Njc4OTA.c2lnbmF0dXJlMTIzNDU2Nzg5MA";
        let stripe = format!("{}_{}", "sk_live", "ABCdef0123456789AAAAbbbb0007");

        for (input, leaked_fragment) in [
            (private_key, "b3BlbnNzaC1rZXktdjE"),
            (jwt, "cGF5bG9hZDEyMzQ1Njc4OTA"),
            (&stripe, "ABCdef0123456789AAAAbbbb0007"),
        ] {
            let output = redact_swarm_text(input);
            assert!(output.contains("[REDACTED]"));
            assert!(
                !output.contains(leaked_fragment),
                "strict swarm text leaked canonical secret bytes: {output}"
            );
        }

        let nested = redact_swarm_json_value(&serde_json::json!({
            private_key: {
                "jwt": jwt,
                "stripe": &stripe,
            }
        }));
        let serialized =
            serde_json::to_string(&nested).expect("redacted swarm JSON must serialize");
        for leaked_fragment in [
            "b3BlbnNzaC1rZXktdjE",
            "cGF5bG9hZDEyMzQ1Njc4OTA",
            "ABCdef0123456789AAAAbbbb0007",
        ] {
            assert!(!serialized.contains(leaked_fragment));
        }

        let mut report_redactor = SwarmEvidenceRedactor::new(SwarmEvidenceRedactionConfig {
            include_mail_body_snippets: true,
            include_raw_session_content: false,
        });
        let command = report_redactor.redact_command_argument(private_key);
        let mail = report_redactor.redact_mail_body_snippet(jwt);
        let evidence = report_redactor.redact_evidence_reference(&stripe);
        assert!(!command.contains("b3BlbnNzaC1rZXktdjE"));
        assert!(!mail.contains("cGF5bG9hZDEyMzQ1Njc4OTA"));
        assert!(!evidence.contains("ABCdef0123456789AAAAbbbb0007"));
        let report = report_redactor.report();
        assert!(report.redaction_applied);
        assert!(report.command_arguments_scrubbed > 0);
        assert!(report.evidence_references_scrubbed > 0);
    }

    #[test]
    fn strict_swarm_json_redacts_structured_credentials_by_key() {
        let input = serde_json::json!({
            "AWS_SESSION_TOKEN": "AQoEXAMPLE-session/value+=with.punctuation", // ubs:ignore -- synthetic redaction fixture.
            "password": "correct horse battery staple!", // ubs:ignore -- synthetic redaction fixture.
            "nested": {
                "oauth-token": "opaque-short-value",
                "pin": 123456,
                "cookie": "session=short"
            },
            "token_count": 42,
            "keyframe": "safe"
        });

        let output = redact_swarm_json_value(&input);
        for pointer in [
            "/AWS_SESSION_TOKEN",
            "/password",
            "/nested/oauth-token",
            "/nested/pin",
            "/nested/cookie",
        ] {
            assert_eq!(
                output.pointer(pointer),
                Some(&serde_json::json!("[REDACTED]")),
                "structured swarm credential leaked at {pointer}: {output}"
            );
        }
        assert_eq!(output["token_count"], input["token_count"]);
        assert_eq!(output["keyframe"], input["keyframe"]);
    }

    #[test]
    fn swarm_text_and_evidence_fields_redact_json_credentials() {
        let input = concat!(
            "Registration response:\n~~~json\n",
            "{\"registration_token\":\"fixture-opaque-value\",",
            "\"pin\":1234,\"token_count\":7,\"note\":\"kept café\"}",
            "\n~~~\nPublic follow-up."
        );
        // A redacted fragment is re-serialized through serde_json, whose map
        // order is a build feature (dependencies enable `preserve_order`), not
        // redaction policy. Render the expected payload the same way, in the
        // input's key order, so the comparison stays byte-exact either way.
        let expected = format!(
            "Registration response:\n~~~json\n{}\n~~~\nPublic follow-up.",
            serde_json::json!({
                "registration_token": "[REDACTED]",
                "pin": "[REDACTED]",
                "token_count": 7,
                "note": "kept café"
            })
        );
        let expected = expected.as_str();
        assert_eq!(redact_swarm_text(input), expected);
        assert_eq!(redact_swarm_text(expected), expected);

        let mut redactor = SwarmEvidenceRedactor::new(SwarmEvidenceRedactionConfig {
            include_mail_body_snippets: true,
            include_raw_session_content: false,
        });
        assert_eq!(redactor.redact_command_argument(input), expected);
        assert_eq!(redactor.redact_sensitive_path(input), expected);
        assert_eq!(redactor.redact_evidence_reference(input), expected);
        assert_eq!(redactor.redact_mail_body_snippet(input), expected);
        let report = redactor.report();
        assert!(report.redaction_applied);
        assert!(report.command_arguments_scrubbed > 0);
        assert!(report.sensitive_paths_scrubbed > 0);
        assert!(report.evidence_references_scrubbed > 0);
        assert!(report.mail_body_snippets_included);
        assert_eq!(report.mailbox_snippets_omitted, 0);

        let mut hidden = SwarmEvidenceRedactor::strict_default();
        assert_eq!(hidden.redact_mail_body_snippet(input), SWARM_MAIL_BODY_OMITTED);
    }

    #[test]
    fn swarm_structural_only_redaction_reports_changes_and_keeps_clean_text() {
        let mut redactor = SwarmEvidenceRedactor::strict_default();
        let clean = "Result: { \"token_count\" : 7, \"ok\": true }\nunchanged";
        assert_eq!(redactor.redact_evidence_reference(clean), clean);
        assert!(!redactor.report().redaction_applied);

        let output = redactor.redact_evidence_reference(
            "Result: {\"registration_token\":\"fixture-small-value\"}",
        );
        assert_eq!(output, "Result: {\"registration_token\":\"[REDACTED]\"}");
        assert!(redactor.report().redaction_applied);
        assert_eq!(redactor.report().evidence_references_scrubbed, 1);

        for input in [
            "Response: {\"registration_token\":\"fixture-small-value\",",
            "Response: {\"registration_token\":\"fixture-small-value\",\"registration_token\":null}",
        ] {
            let output = redact_swarm_text(input);
            assert!(!output.contains("fixture-small-value"));
            assert!(output.contains("[REDACTED]"));
        }
        assert_eq!(
            redact_swarm_text("\"ordinary quoted prose"),
            "\"ordinary quoted prose"
        );
    }

    #[test]
    fn swarm_rch_json_arguments_preserve_original_command_admission() {
        let command = concat!(
            "rch exec -- env PAYLOAD='{\"registration_token\":\"fixture-short-value\",",
            "\"token_count\":7}' CARGO_TARGET_DIR=/home/alice/build cargo test"
        );
        let output = redact_swarm_text(command);
        assert_eq!(
            output,
            concat!(
                "rch exec -- env PAYLOAD={\"registration_token\":\"[REDACTED]\",",
                "\"token_count\":7} CARGO_TARGET_DIR=[REDACTED_PATH] cargo test"
            )
        );
        assert!(!output.contains("fixture-short-value"));

        for unsafe_command in [
            "rch exec -- env PAYLOAD='{\"registration_token\":\"$(hidden-command)\"}' cargo test",
            "rch exec -- env PAYLOAD='{\"registration_token\":\"\u{0060}hidden-command\u{0060}\"}' cargo test",
            "rch exec -- env PAYLOAD='{\"registration_token\":\"fixture-short-value\"}' cargo test; hidden-command",
        ] {
            assert_eq!(redact_swarm_text(unsafe_command), "[REDACTED_COMMAND]");
        }
    }

    #[test]
    fn swarm_mixed_json_preserves_original_custom_secret_spans() {
        let input = concat!(
            "Result: KEY='private-prefix {\"registration_token\":",
            "\"fixture-opaque-value\"} private-suffix' public"
        );
        let output = redact_swarm_text(input);
        assert!(
            output == "[REDACTED]" || output == "Result: [SECRET_ENV_REDACTED] public",
            "original custom assignment must remain completely hidden"
        );
        assert!(!output.contains("fixture-opaque-value"));
        assert!(!output.contains("private-prefix"));
        assert!(!output.contains("private-suffix"));
        assert_eq!(redact_swarm_text(&output), output);

        let ambiguous = concat!(
            "Result: {\"registration_token\":\"fixture-opaque-value\",",
            "\"path\":\"/home/alice/private-client\",\"token_count\":7} done"
        );
        assert_eq!(redact_swarm_text(ambiguous), "[REDACTED]");
        assert_eq!(
            redact_swarm_json_value(&serde_json::json!({"content": ambiguous})),
            serde_json::json!({"content": "[REDACTED]"})
        );
    }

    #[test]
    fn swarm_structured_redaction_counts_outputs_instead_of_policy_passes() {
        let input = concat!(
            "{\"registration_token\":\"fixture-opaque-value\",",
            "\"path\":\"/home/alice/private-client\"}"
        );
        let mut redactor = SwarmEvidenceRedactor::strict_default();
        let output = redactor.redact_evidence_reference(input);
        assert_eq!(output, "[REDACTED]");
        assert_eq!(redactor.report().evidence_references_scrubbed, 1);
        assert_eq!(redactor.redact_evidence_reference(&output), output);
        assert_eq!(redactor.report().evidence_references_scrubbed, 1);

        let path_only = "{\"path\":\"/home/alice/private-client\",\"token_count\":7}";
        let mut redactor = SwarmEvidenceRedactor::strict_default();
        let output = redactor.redact_sensitive_path(path_only);
        assert_eq!(
            output,
            "{\"path\":\"[REDACTED_PATH]\",\"token_count\":7}"
        );
        assert_eq!(redactor.report().sensitive_paths_scrubbed, 1);
    }

    #[test]
    fn swarm_encoded_rch_commands_keep_original_refusals()
    -> Result<(), Box<dyn std::error::Error>> {
        let command = concat!(
            "rch exec -- env PAYLOAD='{\"registration_token\":",
            "\"$(hidden-command)\"}' cargo test"
        );
        for wrappers in [0, 1, 3] {
            let mut encoded = command.to_owned();
            for _ in 0..wrappers {
                encoded = serde_json::to_string(&encoded)?;
            }
            let text_output = redact_swarm_text(&encoded);
            assert!(!text_output.contains("cargo"));
            assert!(!text_output.contains("hidden-command"));
            assert!(text_output.contains("[REDACTED"));
            assert_eq!(redact_swarm_text(&text_output), text_output);

            let output = redact_swarm_json_value(&serde_json::json!({
                "command": encoded,
                "message_index": 7,
            }));
            let command_output = output["command"]
                .as_str()
                .ok_or("command changed JSON type")?;
            assert!(!command_output.contains("cargo"));
            assert!(!command_output.contains("hidden-command"));
            assert!(command_output.contains("[REDACTED"));
            assert_eq!(output["message_index"], 7);
            assert_eq!(redact_swarm_json_value(&output), output);
        }
        Ok(())
    }

    #[test]
    fn swarm_json_preserves_original_field_privacy_and_collisions()
    -> Result<(), Box<dyn std::error::Error>> {
        let input = serde_json::json!({
            "/home/alice/password": "tiny",
            "/home/alice/token_count": 7,
            "/home/alice/null_password": null,
            "[REDACTED_PATH]#2": "preexisting",
            "public_note": "kept",
        });
        let output = redact_swarm_json_value(&input);
        let object = output
            .as_object()
            .ok_or("redacted JSON was not an object")?;
        assert_eq!(object.len(), 5);
        assert!(object.keys().all(|key| !key.contains("/home/alice")));
        assert_eq!(output["public_note"], "kept");
        let mut values = object.values().cloned().collect::<Vec<_>>();
        values.sort_by_key(Value::to_string);
        let mut expected = vec![
            serde_json::json!("[REDACTED]"),
            serde_json::json!(7),
            Value::Null,
            serde_json::json!("preexisting"),
            serde_json::json!("kept"),
        ];
        expected.sort_by_key(Value::to_string);
        assert_eq!(values, expected);
        assert_eq!(redact_swarm_json_value(&output), output);
        Ok(())
    }

    #[test]
    fn swarm_json_preserves_native_fields_and_hides_ambiguous_encoded_content()
    -> Result<(), Box<dyn std::error::Error>> {
        let original = serde_json::json!({
            "password": "tiny",
            "path": "/home/alice/private-client",
            "public_note": "kept café 界",
            "token_count": 7,
            "nullable_password": null,
        });
        let scrubbed = serde_json::json!({
            "password": "[REDACTED]",
            "path": "[REDACTED_PATH]",
            "public_note": "kept café 界",
            "token_count": 7,
            "nullable_password": null,
        });
        assert_eq!(redact_swarm_json_value(&original), scrubbed);

        for wrappers in [0, 1, 3] {
            let mut encoded = original.to_string();
            for _ in 0..wrappers {
                encoded = serde_json::to_string(&encoded)?;
            }
            let input = serde_json::json!({
                "content": encoded,
                "command_shape": "TOKEN=synthetic-marker-value",
                "message_index": 7,
            });
            // The original path policy and decoded credential-field policy
            // change different bytes. Withhold the ambiguous encoded payload.
            let expected = serde_json::json!({
                "content": "[REDACTED]",
                "command_shape": SWARM_SECRET_ENV_ASSIGNMENT_REDACTED,
                "message_index": 7,
            });
            let output = redact_swarm_json_value(&input);
            assert_eq!(output, expected, "encoded wrappers: {wrappers}");
            assert_eq!(redact_swarm_json_value(&output), output);
        }

        let path_only = serde_json::json!({
            "path": "/home/alice/private-client",
            "public_note": "kept",
        });
        let expected = serde_json::json!({
            "path": "[REDACTED_PATH]",
            "public_note": "kept",
        });
        assert_eq!(
            redact_swarm_text(&path_only.to_string()),
            expected.to_string()
        );
        Ok(())
    }

    #[test]
    fn swarm_json_keeps_duplicate_key_and_encoded_depth_refusals()
    -> Result<(), Box<dyn std::error::Error>> {
        let duplicate = r#"{"password":"tiny","note":"first","note":"second"}"#;
        let input = serde_json::json!({
            "content": serde_json::to_string(duplicate)?,
            "public_note": "kept",
        });
        assert_eq!(
            redact_swarm_json_value(&input),
            serde_json::json!({
                "content": serde_json::to_string("[REDACTED]")?,
                "public_note": "kept",
            })
        );

        // The common walker admits at most eight encoded JSON layers.
        let mut expected = "[REDACTED]".to_owned();
        for _ in 0..8 {
            expected = serde_json::to_string(&expected)?;
        }
        for wrappers in [8, 9] {
            let mut encoded = serde_json::json!({
                "password": "tiny",
                "public_note": "kept",
            })
            .to_string();
            for _ in 0..wrappers {
                encoded = serde_json::to_string(&encoded)?;
            }
            let input = serde_json::json!({"content": encoded, "public_note": "kept"});
            let output = redact_swarm_json_value(&input);
            assert_eq!(
                output,
                serde_json::json!({"content": expected, "public_note": "kept"})
            );
            assert_eq!(redact_swarm_json_value(&output), output);
        }
        Ok(())
    }

    #[test]
    fn swarm_redaction_scrubs_absolute_paths_with_spaces() {
        let configured_temp_path = std::env::temp_dir()
            .join("Secret Project")
            .join("session.jsonl");
        let configured_temp_path = configured_temp_path.to_string_lossy();
        for path in [
            "/home/alice/Secret Project",
            "/Users/alice/Secret Project",
            "C:\\Users\\alice\\Secret Project",
            "/data/projects/Secret Project",
            "/tmp/Secret Project/session.jsonl",
            "/private/tmp/Secret Project/session.jsonl",
            "/var/tmp/Secret Project/session.jsonl",
            "/var/folders/ab/Secret Project/session.jsonl",
            "/private/var/folders/ab/Secret Project/session.jsonl",
            "C:\\Windows\\Temp\\Secret Project\\session.jsonl",
            configured_temp_path.as_ref(),
        ] {
            let redacted = redact_swarm_text(&format!("Blocked on {path}"));

            assert_eq!(redacted, "Blocked on [REDACTED_PATH]");
            assert!(!redacted.contains(path));
            assert!(!redacted.contains("Secret Project"));
        }
    }

    #[test]
    fn swarm_redaction_preserves_commands_after_private_path_assignments() {
        for value in [
            "/home/alice/build",
            "'/home/alice/Secret Project'",
            r#""/home/alice/Secret Project""#,
            r"/home/alice/Secret\ Project",
            r#""C:\Users\alice\Secret Project""#,
            r#"/home/alice/"Secret Project""#,
            r"'/home/alice/'Secret\ Project",
        ] {
            let input = format!(
                "rch exec -- env CARGO_TARGET_DIR={value} cargo clippy --all-targets -- -D warnings"
            );
            let expected = "rch exec -- env CARGO_TARGET_DIR=[REDACTED_PATH] cargo clippy --all-targets -- -D warnings";
            assert_eq!(redact_swarm_text(&input), expected);
            let mut redactor = SwarmEvidenceRedactor::strict_default();
            assert_eq!(redactor.redact_command_argument(&input), expected);
            let json = serde_json::json!({"command_shape": input});
            assert_eq!(redact_swarm_json_value(&json)["command_shape"], expected);
        }
        // A command-looking suffix inside a quoted path remains private.
        assert_eq!(
            redact_swarm_text(
                "rch exec -- env CARGO_TARGET_DIR='/home/alice/Secret cargo clippy' cargo test"
            ),
            "rch exec -- env CARGO_TARGET_DIR=[REDACTED_PATH] cargo test"
        );
        assert_eq!(
            redact_swarm_text("rch exec -- env TOKEN=/home/alice/private cargo test"),
            "rch exec -- env [SECRET_ENV_REDACTED] cargo test"
        );
        let private_temp = std::env::temp_dir().join("Secret Project");
        let command = format!(
            "rch exec -- env CARGO_TARGET_DIR='{}' cargo clippy --all-targets -- -D warnings",
            private_temp.display()
        );
        assert_eq!(
            redact_swarm_text(&command),
            "rch exec -- env CARGO_TARGET_DIR=[REDACTED_PATH] cargo clippy --all-targets -- -D warnings"
        );
    }

    #[test]
    fn swarm_command_redaction_preserves_conservative_privacy_for_ambiguous_paths() {
        for input in [
            "Archive PATH=/home/alice/Secret Project",
            r"Archive PATH=C:\Users\alice\Secret Project",
        ] {
            assert_eq!(redact_swarm_text(input), "Archive PATH=[REDACTED_PATH]");
        }
        for input in [
            "rch exec -- env \"\" cargo clippy",
            "rch exec -- env '' cargo clippy",
            "rch exec -- env CARGO_TARGET_DIR=/home/alice/build\ncargo test",
            "rch exec -- env CARGO_TARGET_DIR=/home/alice/build\rcargo test",
            "rch exec -- env CARGO_TARGET_DIR=/home/alice/build\\\ncargo test",
            "rch exec -- env CARGO_TARGET_DIR='/home/alice/Secret Project cargo test",
            "rch exec -- env CARGO_TARGET_DIR=/home/alice/Secret Project cargo test",
            r"rch exec -- env CARGO_TARGET_DIR=C:\Users\alice\Secret Project cargo test",
            r"rch exec -- env CARGO_TARGET_DIR=C:\Users\alice\Secret cargo test",
        ] {
            assert_eq!(redact_swarm_text(input), "[REDACTED_COMMAND]");
            let json = serde_json::json!({"command_shape": input});
            assert_eq!(
                redact_swarm_json_value(&json)["command_shape"],
                "[REDACTED_COMMAND]"
            );
        }
        let input = r#"rch exec -- env CARGO_TARGET_DIR=/home/alice/build cargo test '/home/alice/Secret" Project'"#;
        let expected =
            "rch exec -- env CARGO_TARGET_DIR=[REDACTED_PATH] cargo test [REDACTED_PATH]";
        assert_eq!(redact_swarm_text(input), expected);
        let mut redactor = SwarmEvidenceRedactor::strict_default();
        assert_eq!(redactor.redact_command_argument(input), expected);
        assert_eq!(
            redact_swarm_json_value(&serde_json::json!({"command_shape": input}))["command_shape"],
            expected
        );
        for input in [
            "rch exec -- env CARGO_TARGET_DIR=/home/alice/Secret\u{00a0}Project cargo test",
            "rch exec -- env CARGO_TARGET_DIR=/home/alice/build cargo test /home/alice/Secret\u{00a0}Project",
        ] {
            let expected = if input.ends_with("cargo test") {
                "rch exec -- env CARGO_TARGET_DIR=[REDACTED_PATH] cargo test"
            } else {
                "rch exec -- env CARGO_TARGET_DIR=[REDACTED_PATH] cargo test [REDACTED_PATH]"
            };
            assert_eq!(redact_swarm_text(input), expected);
            assert_eq!(redactor.redact_command_argument(input), expected);
            assert_eq!(
                redact_swarm_json_value(&serde_json::json!({"command_shape": input}))["command_shape"],
                expected
            );
        }
    }

    #[test]
    fn swarm_rch_command_redaction_is_idempotent_and_literal_markers_are_not_changes() {
        for input in [
            "rch exec -- env cargo clippy --all-targets -- -D warnings",
            "rch exec -- env CARGO_TARGET_DIR='/home/alice/Secret Project' cargo test",
            "rch exec -- env TOKEN='correct horse battery staple' cargo test",
        ] {
            let once = redact_swarm_text(input);
            assert_ne!(once, "[REDACTED_COMMAND]");
            assert_eq!(redact_swarm_text(&once), once);
            let json = serde_json::json!({"command_shape": input});
            let once = redact_swarm_json_value(&json);
            assert_eq!(redact_swarm_json_value(&once), once);
        }
        let engine = RedactionEngine::new(swarm_evidence_redaction_config());
        let input = "rch exec -- env cargo test prefix[SECRET_ENV_REDACTED]suffix prefix[REDACTED_PATH]suffix";
        let redacted = redact_swarm_scalar_with_engine(&engine, input);
        assert_eq!(redacted.output, input);
        assert!(redacted.changes.is_empty());
    }

    #[test]
    fn swarm_redaction_scrubs_configured_temp_roots_literally() {
        for root in ["/scratch/private [run]", r"D:\agent temp\[run]"] {
            let engine = RedactionEngine::new(swarm_evidence_redaction_config_for_temp_root(
                Path::new(root),
            ));
            let separator = if root.starts_with('/') { "/" } else { "\\" };
            let path = format!("{root}{separator}Secret Project{separator}session.jsonl");
            assert_eq!(
                engine
                    .redact_text(&format!("Missing source: {path}"))
                    .output,
                "Missing source: [REDACTED_PATH]"
            );
            // The configured root is a literal prefix with a segment boundary,
            // not a regular expression or a prefix of a neighboring directory.
            let neighbor = format!("{root}-public/session.jsonl");
            assert_eq!(engine.redact_text(&neighbor).output, neighbor);
        }
    }

    #[test]
    fn swarm_redaction_scrubs_temp_paths_before_home_rewriting() {
        for (home, root, separator) in [
            ("/scratch/alice", "/scratch/alice/private [run]", "/"),
            (
                r"C:\Users\alice",
                r"C:\Users\alice\AppData\Local\Temp",
                "\\",
            ),
        ] {
            let mut engine = RedactionEngine::new(swarm_evidence_redaction_config_for_temp_root(
                Path::new(root),
            ));
            engine.home_str = Some(home.to_string());
            let path = format!("{root}{separator}Secret Project{separator}session.jsonl");
            let input = format!("Missing source: {path}");
            assert_eq!(
                engine.redact_text(&input).output,
                "Missing source: [REDACTED_PATH]"
            );
            assert_eq!(
                redact_swarm_scalar_with_engine(&engine, &input).output,
                "Missing source: [REDACTED_PATH]"
            );
        }
    }

    #[test]
    fn swarm_json_redaction_scrubs_object_keys_and_values() {
        let input = serde_json::json!({
            "/home/alice/private-client/src/lib.rs": {
                "TOKEN=SECRET_VALUE": "pack:///data/projects/private-client/session.jsonl#L44",
                "owner": "alice@example.com"
            }
        });

        let output = redact_swarm_json_value(&input);
        let serialized = output.to_string();

        assert!(!serialized.contains("/home/alice"));
        assert!(!serialized.contains("/data/projects/private-client"));
        assert!(!serialized.contains("SECRET_VALUE"));
        assert!(!serialized.contains("TOKEN="));
        assert!(!serialized.contains("alice@example.com"));
        assert!(serialized.contains("[REDACTED_PATH]"));
        assert!(serialized.contains("[SECRET_ENV_REDACTED]"));
        assert!(serialized.contains("pack://[REDACTED_PATH]#L44"));
    }

    #[test]
    fn swarm_json_redaction_preserves_values_when_keys_collide() -> Result<(), String> {
        let input = serde_json::json!({
            "TOKEN=abcdefgh": "first", // ubs:ignore — synthetic collision fixture, not a credential.
            "PASSWORD=ijklmnop": "second", // ubs:ignore — synthetic collision fixture, not a credential.
            "[SECRET_ENV_REDACTED]#2": "preexisting",
        });

        let output = redact_swarm_json_value(&input);
        let object = output
            .as_object()
            .ok_or_else(|| "redacted swarm JSON was not an object".to_owned())?;
        if object.len() != 3 {
            return Err("swarm redaction overwrote an object value".to_owned());
        }
        let mut values = object
            .values()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        values.sort_unstable();
        if values != ["first", "preexisting", "second"] {
            return Err(format!("redacted swarm values changed: {values:?}"));
        }
        object
            .keys()
            .all(|key| !key.contains("abcdefgh") && !key.contains("ijklmnop"))
            .then_some(())
            .ok_or_else(|| "collision suffix leaked source-key bytes".to_owned())
    }

    #[test]
    fn swarm_redaction_scrubs_quoted_secret_env_values() {
        for (command, leaked_fragments) in [
            (
                r#"rch exec -- env TOKEN="super secret value" cargo test"#,
                &["TOKEN=", "super", "secret", "value"][..],
            ),
            (
                "rch exec -- env PASSWORD='correct horse battery staple' cargo test",
                &["PASSWORD=", "correct", "horse", "battery", "staple"][..],
            ),
            (
                r#"API_TOKEN="secret \"quoted\" value" cargo check"#,
                &["API_TOKEN=", "secret", "quoted", "value"][..],
            ),
        ] {
            let redacted = redact_swarm_text(command);
            let mut redactor = SwarmEvidenceRedactor::strict_default();
            assert_eq!(redactor.redact_command_argument(command), redacted);
            assert_eq!(
                redact_swarm_json_value(&serde_json::json!({"command_shape": command}))["command_shape"],
                redacted
            );
            assert!(redacted.ends_with(if command.ends_with("cargo test") {
                " cargo test"
            } else {
                " cargo check"
            }));
            assert!(
                redacted.contains(SWARM_SECRET_ENV_ASSIGNMENT_REDACTED),
                "secret assignment should be replaced in {redacted:?}"
            );
            for fragment in leaked_fragments {
                assert!(
                    !redacted.contains(fragment),
                    "redacted command leaked {fragment:?}: {redacted:?}"
                );
            }
        }
    }

    #[test]
    fn swarm_original_spans_preserve_secret_markers_and_public_suffixes() {
        let cases = [
            (
                "TOKEN=\"FIRST_SECRET_LINE\nSECOND_SECRET_LINE\" public=kept",
                "[SECRET_ENV_REDACTED] public=kept",
            ),
            (
                "PASS='FIRST_SECRET_LINE\r\nSECOND_SECRET_LINE' public=kept",
                "[SECRET_ENV_REDACTED] public=kept",
            ),
            (
                "KEY=\"FIRST_SECRET_LINE\\\nSECOND_SECRET_LINE\" public=kept",
                "[SECRET_ENV_REDACTED] public=kept",
            ),
            (
                "TOKEN=\"FIRST_SECRET_LINE\nSECOND_SECRET_LINE\\",
                "[SECRET_ENV_REDACTED]",
            ),
            (
                "awsSecretAccessKey=\"AKIAABCDEFGHIJKLMNOP abcdefghijklmnopqrst\nTAIL\" public=kept",
                "[SECRET_ENV_REDACTED] public=kept",
            ),
            (
                concat!(
                    "API_SECRET=-----BEGIN RSA PRIVATE KEY-----\n",
                    "FIRST_PRIVATE_PART\n-----END RSA PRIVATE KEY-----\npublic=kept"
                ), // ubs:ignore — synthetic key-block redaction fixture, not a private key.
                "[SECRET_ENV_REDACTED]\npublic=kept",
            ),
            (
                concat!(
                    "awsSecretAccessKey=\"-----BEGIN RSA PRIVATE KEY-----\n",
                    "FIRST_PRIVATE_PART\" tail\nSECOND_PRIVATE_PART\n",
                    "-----END RSA PRIVATE KEY-----\npublic=kept"
                ), // ubs:ignore — synthetic key-block redaction fixture, not a private key.
                "[SECRET_ENV_REDACTED]\npublic=kept",
            ),
            ("TOKEN=/home/alice/Secret Project", "[SECRET_ENV_REDACTED]"),
            ("Read /home/alice/Secret Project", "Read [REDACTED_PATH]"),
            (
                "Use ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij now",
                "Use [SECRET_REDACTED] now",
            ),
            (
                "Authorization: Bearer abcdefghijklmnopqrstuvwxyz1234",
                "Authorization: Bearer [SECRET_REDACTED]",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_swarm_text(input), expected, "{input:?}");
            assert_eq!(redact_swarm_text(expected), expected);
            let mut report_redactor = SwarmEvidenceRedactor::strict_default();
            assert_eq!(report_redactor.redact_command_argument(input), expected);
            assert!(report_redactor.report().redaction_applied);
            assert!(report_redactor.report().command_arguments_scrubbed > 0);
            let json = serde_json::json!({
                "command_shape": input,
                "password": "short",
                "token_count": 7,
                "public_note": "kept",
            });
            let redacted = redact_swarm_json_value(&json);
            assert_eq!(redacted["command_shape"], expected);
            assert_eq!(redacted["password"], "[REDACTED]");
            assert_eq!(redacted["token_count"], 7);
            assert_eq!(redacted["public_note"], "kept");
        }
        let input = "PUBLIC_TEXT=\"first\nsecond\" build=passed";
        let engine = RedactionEngine::new(swarm_evidence_redaction_config());
        let redacted = redact_swarm_scalar_with_engine(&engine, input);
        assert_eq!(redacted.output, input);
        assert!(redacted.changes.is_empty());
    }

    #[test]
    fn swarm_original_spans_preserve_rch_admission_before_redaction() {
        for (input, expected) in [
            (
                "rch exec -- env TOKEN='abcd'efgh cargo test",
                "rch exec -- env [SECRET_ENV_REDACTED] cargo test",
            ),
            (
                "rch exec -- env CARGO_TARGET_DIR='/home/alice/Secret Project' cargo test",
                "rch exec -- env CARGO_TARGET_DIR=[REDACTED_PATH] cargo test",
            ),
            (
                "rch exec -- env cargo test 'awsSecretAccessKey:\"AKIAABCDEFGHIJKLMNOP abcdefghijklmnopqrst TAIL\"'",
                "rch exec -- env cargo test [REDACTED]",
            ),
            (
                "rch exec -- env TOKEN=\"FIRST_SECRET_LINE\nSECOND_SECRET_LINE\" cargo test",
                "[REDACTED_COMMAND]",
            ),
            (
                "rch exec -- env TOKEN=longsecret; echo public cargo test",
                "[REDACTED_COMMAND]",
            ),
            (
                "rch exec -- env TOKEN='secret$VALUE' cargo test",
                "[REDACTED_COMMAND]",
            ),
            (
                "rch exec -- env TOKEN=\"secret cargo test",
                "[REDACTED_COMMAND]",
            ),
        ] {
            assert_eq!(redact_swarm_text(input), expected, "{input:?}");
            let mut redactor = SwarmEvidenceRedactor::strict_default();
            assert_eq!(redactor.redact_command_argument(input), expected);
            assert_eq!(
                redact_swarm_json_value(&serde_json::json!({"command_shape": input}))["command_shape"],
                expected
            );
        }
    }

    #[test]
    fn swarm_redaction_scrubs_api_key_literals_in_command_args() {
        for (input, leaked_fragments) in [
            (
                "cass pack --api-key sk-live-secret --json",
                &["sk-live-secret"][..],
            ),
            (
                "curl -H 'Authorization: Bearer ghp_1234567890abcdef' https://api.example.com",
                &["ghp_1234567890abcdef"][..],
            ),
            (
                "AWS_ACCESS_KEY_ID ASIA1234567890ABCDEF",
                &["ASIA1234567890ABCDEF"][..],
            ),
        ] {
            let redacted = redact_swarm_text(input);

            assert!(
                redacted.contains(SWARM_SECRET_LITERAL_REDACTED),
                "API key literal should be replaced in {redacted:?}"
            );
            for fragment in leaked_fragments {
                assert!(
                    !redacted.contains(fragment),
                    "redacted command leaked {fragment:?}: {redacted:?}"
                );
            }
        }

        let redacted_json = redact_swarm_json_value(&serde_json::json!({
            "command": "cass pack --api-key sk-live-secret --json"
        }));
        let serialized = redacted_json.to_string();

        assert!(!serialized.contains("sk-live-secret"));
        assert!(serialized.contains(SWARM_SECRET_LITERAL_REDACTED));
    }

    #[test]
    fn test_report_records_changes() {
        let engine = engine_with_context("/home/alice");
        let result = engine.redact_text("/home/alice/projects/app.rs");
        let mut report = RedactionReport::new(2);

        report.record("/home/alice/private/session.jsonl", &result.changes);

        assert!(report.total_redactions > 0);
        assert!(!report.samples.is_empty());
        let diagnostics = format!("{:?}{:?}", result.changes, report.samples);
        assert!(
            !diagnostics.contains("/home/alice"),
            "redaction diagnostics must not retain source bytes: {diagnostics}"
        );
        assert_eq!(report.samples[0].location, "[redacted-location]");
    }
}

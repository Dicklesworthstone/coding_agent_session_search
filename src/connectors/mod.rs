//! Connectors for agent histories.
//!
//! Most connector implementations live in `franken_agent_detection`.
//! This module provides re-export stubs plus the CASS-specific wrappers used by
//! every connector factory exposed to the indexer.

pub(crate) mod source_dependencies;
pub mod transcript;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

// Re-export normalized types and connector infrastructure from franken_agent_detection.
pub use franken_agent_detection::{
    Connector,
    DetectionResult,
    DiscoveredSourceFile,
    DiscoveredSourceRole,
    ExtractedTokenUsage,
    LOCAL_SOURCE_ID,
    ModelInfo,
    // Scan & provenance types
    NormalizedConversation,
    NormalizedMessage,
    NormalizedSnippet,
    Origin,
    PathMapping,
    // Connector infrastructure
    PathTrie,
    Platform,
    ScanContext,
    ScanRoot,
    SourceKind,
    TokenDataSource,
    WorkspaceCache,
    estimate_tokens_from_content,
    extract_claude_code_tokens,
    extract_codex_tokens,
    file_modified_since,
    flatten_content,
    franken_detection_for_connector,
    normalize_model,
    parse_timestamp,
    reindex_messages,
};

/// Extract token/model metadata for every CASS connector identity.
///
/// OMP and Pi Agent share the pi-family wire schema, so they intentionally use
/// the same token-extraction branch while retaining distinct archive slugs.
///
/// cass stores assistant turns as `MessageRole::Agent` ("agent"), while the
/// extractors read usage only on the providers' wire role "assistant" (Amp,
/// Gemini, Qwen, Copilot, Cline's SDK store and Continue check for exactly
/// that), so the canonical role is translated back before extraction.
#[must_use]
pub fn extract_tokens_for_agent(
    agent_slug: &str,
    extra: &serde_json::Value,
    content: &str,
    role: &str,
) -> ExtractedTokenUsage {
    let extraction_slug = if agent_slug == "omp" {
        "pi_agent"
    } else {
        agent_slug
    };
    let wire_role = if role == "agent" { "assistant" } else { role };
    let mut usage = franken_agent_detection::extract_tokens_for_agent(
        extraction_slug,
        extra,
        content,
        wire_role,
    );
    if agent_slug == "omp"
        && usage
            .provider
            .as_deref()
            .is_none_or(|provider| provider == "unknown")
        && let Some(provider) = usage
            .model_name
            .as_deref()
            .and_then(|model| model.split_once('/').map(|(provider, _)| provider))
            .filter(|provider| !provider.is_empty())
    {
        usage.provider = Some(provider.to_string());
    }
    usage
}

/// Result of a Codex scan-root preflight. The preflight replaces directory
/// roots with explicit rollout files while preserving each root's provenance
/// and workspace rewrite metadata.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct CodexScanPreflight {
    pub scan_roots: Vec<ScanRoot>,
    pub original_roots: usize,
    pub explicit_file_roots: usize,
    pub fallback_roots: usize,
}

/// Expand Codex directory roots into explicit rollout-file roots where doing so
/// preserves Codex's session-relative external IDs.
///
/// Parent directories that contain a `.codex` child fall back to the original
/// directory root: `franken_agent_detection` includes `.codex/sessions/...` in
/// the external ID from that shape, while explicit file roots make the ID
/// relative to `sessions/`. Unreadable or ambiguous roots similarly fall back
/// so the connector's existing behavior remains the source of truth. A home
/// with archived_sessions keeps its directory scope too: archive discovery
/// owns its distinct cutoff and identity policy. An empty expansion must not
/// turn an explicit selection into ScanContext's implicit default-home scan.
#[doc(hidden)]
#[must_use]
pub fn preflight_codex_explicit_file_roots(
    roots: &[ScanRoot],
    since_ts: Option<i64>,
) -> CodexScanPreflight {
    preflight_codex_explicit_file_roots_with_recovery(
        roots,
        since_ts,
        codex::sqlite_recovery_enabled(),
    )
}

fn preflight_codex_explicit_file_roots_with_recovery(
    roots: &[ScanRoot],
    since_ts: Option<i64>,
    sqlite_recovery: bool,
) -> CodexScanPreflight {
    let mut scan_roots = Vec::new();
    let mut explicit_file_roots = 0usize;
    let mut fallback_roots = 0usize;

    for root in roots {
        if root.path.is_file() {
            if is_codex_rollout_file(&root.path) {
                explicit_file_roots = explicit_file_roots.saturating_add(1);
            }
            scan_roots.push(root.clone());
            continue;
        }

        // Recovery reads only an explicitly selected Codex home. Narrowing
        // it to the rollouts that still exist would discard that selection.
        // File roots stay exact, even when recovery is opted in.
        if sqlite_recovery {
            fallback_roots = fallback_roots.saturating_add(1);
            scan_roots.push(root.clone());
            continue;
        }

        match codex_explicit_file_roots_for_root(root, since_ts) {
            Ok(expanded) if !expanded.is_empty() => {
                explicit_file_roots = explicit_file_roots.saturating_add(expanded.len());
                scan_roots.extend(expanded);
            }
            Ok(_) | Err(_) => {
                fallback_roots = fallback_roots.saturating_add(1);
                scan_roots.push(root.clone());
            }
        }
    }

    CodexScanPreflight {
        scan_roots,
        original_roots: roots.len(),
        explicit_file_roots,
        fallback_roots,
    }
}

fn codex_explicit_file_roots_for_root(
    root: &ScanRoot,
    since_ts: Option<i64>,
) -> io::Result<Vec<ScanRoot>> {
    if !is_under_codex_dir(&root.path) && root.path.join(".codex").exists() {
        return Err(io::Error::other(
            "parent codex roots keep directory scan to preserve external IDs",
        ));
    }

    // Full-home discovery includes archived_sessions, including old rollouts
    // moved there without an mtime change. Narrowing that home to active files
    // would drop the archive and its stable-ID/cutoff rules. Even an unreadable
    // or dangling archive entry must retain the authoritative directory path.
    match fs::symlink_metadata(root.path.join("archived_sessions")) {
        Ok(_) => {
            return Err(io::Error::other(
                "codex homes with archives keep directory discovery",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let sessions = codex_sessions_dir(&root.path);
    if sessions == root.path
        && root
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| name != "sessions")
    {
        return Err(io::Error::other(
            "roots without a sessions directory keep directory scan to preserve external IDs",
        ));
    }

    let files = collect_codex_rollout_files(&sessions, since_ts)?;

    Ok(files
        .into_iter()
        .map(|path| {
            let mut file_root = root.clone();
            file_root.path = path;
            file_root
        })
        .collect())
}

fn is_under_codex_dir(path: &Path) -> bool {
    path.ancestors().any(|ancestor| {
        ancestor
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == ".codex")
    })
}

fn codex_sessions_dir(home: &Path) -> PathBuf {
    let sessions = home.join("sessions");
    if sessions.exists() {
        sessions
    } else {
        home.to_path_buf()
    }
}

fn collect_codex_rollout_files(sessions: &Path, since_ts: Option<i64>) -> io::Result<Vec<PathBuf>> {
    if !sessions.exists() {
        return Ok(Vec::new());
    }

    let mut files = Vec::new();
    let mut pending_dirs = vec![sessions.to_path_buf()];
    while let Some(dir) = pending_dirs.pop() {
        let mut entries = fs::read_dir(&dir)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.path());
        for entry in entries {
            let file_type = entry.file_type()?;
            let path = entry.path();
            if file_type.is_dir() {
                pending_dirs.push(path);
            } else if file_type.is_file()
                && is_codex_rollout_file(&path)
                // Match FAD's directory discovery during compression: prefer
                // the plain representation before applying the time cutoff,
                // rather than ingesting two snapshots of the same session.
                && !(franken_agent_detection::connectors::codex::is_compressed_rollout(&path)
                    && path.with_extension("").is_file())
                && file_modified_since(&path, since_ts)
            {
                files.push(path);
            }
        }
    }

    files.sort();
    files.dedup();
    Ok(files)
}

fn is_codex_rollout_file(path: &Path) -> bool {
    // CASS unconditionally enables FAD's codex-zstd reader. Share its filename
    // recognition so compressed-only histories cannot disappear in preflight.
    if franken_agent_detection::connectors::codex::is_compressed_rollout(path) {
        return true;
    }
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    name.starts_with("rollout-")
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("jsonl") || ext.eq_ignore_ascii_case("json")
            })
}

// Connector re-export stubs — each module file re-exports from FAD.
pub mod aider;
pub mod alma;
pub mod amp;
pub mod antigravity;
pub mod chatgpt;
pub mod claude_code;
pub mod clawdbot;
pub mod cline;
pub mod codebuff;
pub mod codex;
pub mod continue_dev;
pub mod copilot;
pub mod copilot_cli;
pub mod craft_agent;
pub mod crush;
pub mod cursor;
pub mod devin;
pub mod dsh;
pub mod factory;
pub mod gemini;
pub mod goose;
pub mod grok;
pub mod hermes;
pub mod kimi;
pub mod maka;
pub mod mcode;
pub mod muse;
pub mod omp;
pub mod openclaw;
pub mod opencode;
pub mod openhands;
pub mod pi_agent;
pub mod qwen;
pub mod vibe;
pub mod windsurf;
pub mod zcode;

/// Whether `path` lies within the native store folder `store`, as spelled or
/// once both resolve. The default macOS volume ignores case, so components
/// compare without regard to ASCII case there. Reads no file contents.
pub(crate) fn path_within_store(path: &Path, store: &Path) -> bool {
    fn inside(path: &Path, store: &Path) -> bool {
        let mut parts = path.components();
        store.components().all(|want| {
            parts.next().is_some_and(|part| {
                if cfg!(target_os = "macos") {
                    part.as_os_str().eq_ignore_ascii_case(want.as_os_str())
                } else {
                    part == want
                }
            })
        })
    }
    inside(path, store)
        || dunce::canonicalize(path).is_ok_and(|path| {
            inside(&path, store)
                || dunce::canonicalize(store).is_ok_and(|store| inside(&path, &store))
        })
}

/// Constructor function used by the runtime connector registry.
pub type ConnectorFactory = fn() -> Box<dyn Connector + Send>;

/// Runtime factories that can retain the receiving archive's state directory.
pub(crate) type ArchiveConnectorFactory = Box<dyn Fn() -> Box<dyn Connector + Send> + Send + Sync>;

fn claude_connector_factory() -> Box<dyn Connector + Send> {
    Box::new(claude_code::ClaudeCodeConnector::new())
}

fn codex_connector_factory() -> Box<dyn Connector + Send> {
    Box::new(codex::CodexConnector::new())
}

fn codebuff_connector_factory() -> Box<dyn Connector + Send> {
    Box::new(codebuff::CodebuffConnector::new())
}

fn continue_connector_factory() -> Box<dyn Connector + Send> {
    Box::new(continue_dev::ContinueConnector::new())
}

fn devin_connector_factory() -> Box<dyn Connector + Send> {
    Box::new(devin::DevinConnector::new())
}

fn opencode_connector_factory() -> Box<dyn Connector + Send> {
    Box::new(opencode::OpenCodeConnector::new())
}

fn omp_connector_factory() -> Box<dyn Connector + Send> {
    Box::new(omp::OmpConnector::new())
}

fn pi_agent_connector_factory() -> Box<dyn Connector + Send> {
    Box::new(pi_agent::PiAgentConnector::new())
}

fn grok_bot_connector_factory() -> Box<dyn Connector + Send> {
    Box::new(grok::GrokBotConnector::new())
}

fn copilot_connector_factory() -> Box<dyn Connector + Send> {
    Box::new(copilot::CopilotConnector::new())
}

fn antigravity_connector_factory() -> Box<dyn Connector + Send> {
    Box::new(antigravity::AntigravityConnector::new())
}

fn hermes_connector_factory() -> Box<dyn Connector + Send> {
    Box::new(hermes::HermesConnector::new())
}

fn maka_connector_factory() -> Box<dyn Connector + Send> {
    Box::new(maka::MakaConnector::new())
}

/// Return connector factories with CASS-specific wrappers applied.
///
/// Codex passes through CASS's enrichment wrapper so modern `function_call`
/// arguments reach the production indexer. OMP passes through its profile
/// provenance adapter, and Pi Agent passes through the OMP identity boundary
/// that prevents broad explicit roots from indexing the same store twice.
/// OpenClaw passes through its native-store WAL and state-directory adapter.
/// Copilot passes through a detection widening that also recognises VS Code's
/// native chat stores, which the upstream scanner reads but never detected.
/// Codebuff delegates parsing to FAD while adding per-transcript checkpoints.
/// Continue applies source exclusions and ledger-first retries before parsing.
/// Devin selects the Windows roaming store while preserving explicit source scope.
/// Antigravity admits explicitly selected primary transcript files without
/// widening their scope beyond the owning conversation.
/// Hermes discovers each named profile and qualifies its session identities.
/// Maka scopes each session id by its workspace.
#[must_use]
pub fn get_connector_factories() -> Vec<(&'static str, ConnectorFactory)> {
    get_connector_registrations()
        .into_iter()
        .map(|registration| (registration.name, registration.factory))
        .collect()
}

/// Bind production connectors to their receiving archive while preserving the
/// discovery registry and independently injected test factories.
pub(crate) fn get_connector_factories_for_archive(
    data_dir: &Path,
) -> Vec<(&'static str, ArchiveConnectorFactory)> {
    get_connector_factories()
        .into_iter()
        .map(|(name, factory)| {
            let data_dir = data_dir.to_path_buf();
            let bound: ArchiveConnectorFactory = Box::new(move || {
                if name == "codex" {
                    Box::new(codex::CodexConnector::new().with_archive_data_dir(&data_dir))
                } else {
                    factory()
                }
            });
            (name, bound)
        })
        .collect()
}

/// Runtime factories and their explicit source-dependency capabilities.
pub(crate) fn get_connector_registrations() -> Vec<source_dependencies::ConnectorRegistration> {
    use source_dependencies::ConnectorRegistration;

    franken_agent_detection::get_connector_factories()
        .into_iter()
        .map(|(name, factory)| {
            let mut registration = match name {
                "claude" => {
                    ConnectorRegistration::new(name, claude_connector_factory)
                        .with_source_capability::<claude_code::ClaudeCodeConnector>("claude_code")
                }
                "codex" => ConnectorRegistration::new(name, codex_connector_factory)
                    .with_source_capability::<codex::CodexConnector>("codex"),
                "codebuff" => ConnectorRegistration::new(name, codebuff_connector_factory)
                    .with_source_capability::<codebuff::CodebuffConnector>("codebuff"),
                "continue" => ConnectorRegistration::new(name, continue_connector_factory),
                "devin" => ConnectorRegistration::new(name, devin_connector_factory),
                "opencode" => ConnectorRegistration::new(name, opencode_connector_factory),
                "omp" => ConnectorRegistration::new(name, omp_connector_factory)
                    .with_source_capability::<omp::OmpConnector>("omp"),
                "pi_agent" => ConnectorRegistration::new(name, pi_agent_connector_factory)
                    .with_source_capability::<pi_agent::PiAgentConnector>("pi_agent"),
                "grok_bot" => ConnectorRegistration::new(name, grok_bot_connector_factory),
                "copilot" => ConnectorRegistration::new(name, copilot_connector_factory),
                "antigravity" => ConnectorRegistration::new(name, antigravity_connector_factory),
                "hermes" => ConnectorRegistration::new(name, hermes_connector_factory),
                "maka" => ConnectorRegistration::new(name, maka_connector_factory),
                _ => ConnectorRegistration::new(name, factory),
            };
            registration.factory = openclaw::with_wal_freshness(name, registration.factory);
            registration
        })
        .collect()
}

/// The provider slug a registered connector's conversations carry, which the
/// raw mirror records as its manifest provider (and hashes into the manifest
/// id). It is the registry name except where the archive slug differs:
/// `claude` registers, its conversations are `claude_code`. An unregistered
/// name maps to itself.
pub(crate) fn archive_provider_slug(connector_name: &str) -> &str {
    get_connector_registrations()
        .into_iter()
        .find(|registration| registration.name == connector_name)
        .map_or(connector_name, |registration| registration.source_slug)
}

#[cfg(test)]
mod preflight_tests;

#[cfg(test)]
mod token_role_tests {
    use super::{TokenDataSource, extract_tokens_for_agent};
    use serde_json::json;

    /// Usage blocks in each provider's stored shape, on an assistant turn.
    fn samples() -> Vec<(&'static str, serde_json::Value)> {
        vec![
            (
                "amp",
                json!({"usage": {"model": "claude-sonnet-4-5", "inputTokens": 1200, "outputTokens": 340, "cacheReadInputTokens": 800}}),
            ),
            (
                "gemini",
                json!({"model": "gemini-2.5-pro", "tokens": {"input": 2100, "output": 410, "cached": 600, "thoughts": 90}}),
            ),
            (
                "qwen",
                json!({"model": "qwen3-coder-plus", "usageMetadata": {"promptTokenCount": 1500, "candidatesTokenCount": 220}}),
            ),
        ]
    }

    #[test]
    fn canonical_agent_role_reads_the_same_api_usage_as_the_wire_role() {
        for (slug, extra) in samples() {
            let wire = extract_tokens_for_agent(slug, &extra, "answer", "assistant");
            assert_eq!(
                wire.data_source,
                TokenDataSource::Api,
                "{slug}: sample must carry API usage"
            );
            let stored = extract_tokens_for_agent(slug, &extra, "answer", "agent");
            assert_eq!(stored.data_source, TokenDataSource::Api, "{slug}");
            assert_eq!(stored.input_tokens, wire.input_tokens, "{slug}");
            assert_eq!(stored.output_tokens, wire.output_tokens, "{slug}");
            assert_eq!(stored.cache_read_tokens, wire.cache_read_tokens, "{slug}");
            assert_eq!(stored.thinking_tokens, wire.thinking_tokens, "{slug}");
        }
    }

    #[test]
    fn user_and_tool_turns_still_carry_no_api_usage() {
        for (slug, extra) in samples() {
            for role in ["user", "tool"] {
                let usage = extract_tokens_for_agent(slug, &extra, "prompt", role);
                assert_ne!(usage.data_source, TokenDataSource::Api, "{slug} {role}");
            }
        }
    }
}

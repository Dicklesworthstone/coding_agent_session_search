//! The session connectors cass links (franken-agent-detection at cass's pinned revision) over files
//! the page supplies.
//!
//! Connectors read sessions from a filesystem, so the files are written into the module's WASI
//! filesystem (memory the page owns, mounted at `/scan`) as one home directory, and every registered
//! connector scans it with an explicit scan root: `ScanContext::with_roots` with a local
//! `ScanRoot`, the call cass makes when it re-parses staged copies of sources (lib.rs:59087) and,
//! with remote roots, when it scans mirrored machines. Explicit roots are needed here because a
//! wasm32 build has no home directory for default detection to start from.
//!
//! The root is the home itself for every connector except those that walk their root as their store:
//! Claude Code's explicit root is its `projects` directory (`projects_root_resolved`, claude_code.rs).
//!
//! One connector cannot run here: Codex's rollout reader duplicates its open file handle
//! (codex/reader.rs, `File::try_clone`), and WASI preview 1 has no `dup`. Its entry in the reply
//! carries that error, and its sessions are absent.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use franken_agent_detection::{NormalizedConversation, ScanContext, ScanRoot, get_connector_factories};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::ms;

/// Where the page's in-memory filesystem is mounted.
const MOUNT: &str = "/scan";

/// Connectors whose explicit root is their store rather than a home: (slug, path under the home).
const STORE_ROOTS: [(&str, &str); 1] = [("claude", ".claude/projects")];

static RUNS: AtomicU64 = AtomicU64::new(0);

#[derive(Deserialize)]
struct Input {
    files: Vec<FileIn>,
    /// Connector slugs to run (as `get_connector_factories` names them); all when absent.
    #[serde(default)]
    connectors: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct FileIn {
    /// Path under the home directory, e.g. `.codex/sessions/2026/11/30/rollout-....jsonl`.
    path: String,
    text: String,
}

fn safe_relative(path: &str) -> Result<PathBuf, String> {
    let relative = Path::new(path.trim_start_matches("~/"));
    if relative.as_os_str().is_empty() || !relative.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(format!("{path:?} is not a plain path under the home directory"));
    }
    Ok(relative.to_path_buf())
}

fn conversation_json(conversation: &NormalizedConversation, home: &Path) -> Value {
    let relative = |p: &Path| p.strip_prefix(home).unwrap_or(p).display().to_string();
    // A workspace a connector derived from the scanned home itself (Aider's history file, Gemini's
    // project-hash directory) is shown as `~`, not as the module's mount point.
    let workspace = |p: &Path| match p.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    };
    json!({
        "agent": conversation.agent_slug,
        "external_id": conversation.external_id,
        "title": conversation.title,
        "workspace": conversation.workspace.as_deref().map(workspace),
        "source_path": relative(&conversation.source_path),
        "started_at": conversation.started_at,
        "ended_at": conversation.ended_at,
        "messages": conversation.messages.iter().map(|m| json!({
            "idx": m.idx,
            "role": m.role,
            "author": m.author,
            "created_at": m.created_at,
            "text": m.content,
            "invocations": m.invocations.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

pub fn parse(input: &str) -> Result<Value, String> {
    let request: Input = serde_json::from_str(input).map_err(|e| e.to_string())?;
    let total_started = Instant::now();

    // A fresh home per call, so earlier calls' files never leak into this scan.
    let run = RUNS.fetch_add(1, Ordering::Relaxed);
    let base = PathBuf::from(MOUNT).join(run.to_string());
    let home = base.join("home");
    let data_dir = base.join("data");
    std::fs::create_dir_all(&data_dir).map_err(|e| format!("cannot create {}: {e}", data_dir.display()))?;
    let mut bytes = 0usize;
    for file in &request.files {
        let path = home.join(safe_relative(&file.path)?);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        std::fs::write(&path, &file.text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        bytes += file.text.len();
    }
    let write_ms = ms(total_started);

    let mut conversations = Vec::new();
    let mut connectors = Vec::new();
    for (slug, factory) in get_connector_factories() {
        if request.connectors.as_ref().is_some_and(|only| !only.iter().any(|s| s == slug)) {
            continue;
        }
        let root = STORE_ROOTS.iter().find(|(s, _)| *s == slug).map_or_else(|| home.clone(), |(_, sub)| home.join(sub));
        if !root.exists() {
            continue;
        }
        let started = Instant::now();
        let context = ScanContext::with_roots(data_dir.clone(), vec![ScanRoot::local(root)], None);
        let connector = factory();
        let mut entry = json!({ "slug": slug });
        match connector.scan(&context) {
            Ok(found) => {
                entry["conversations"] = json!(found.len());
                entry["messages"] = json!(found.iter().map(|c| c.messages.len()).sum::<usize>());
                conversations.extend(found.iter().map(|c| conversation_json(c, &home)));
            }
            Err(error) => entry["error"] = json!(format!("{error:#}")),
        }
        entry["ms"] = json!(ms(started));
        connectors.push(entry);
    }

    // The in-memory files are this call's scratch; failing to drop them only costs memory.
    let _ = std::fs::remove_dir_all(&base);

    Ok(json!({
        "files": request.files.len(),
        "bytes": bytes,
        "conversations": conversations,
        "connectors": connectors,
        "ms": { "write": write_ms, "total": ms(total_started) },
    }))
}

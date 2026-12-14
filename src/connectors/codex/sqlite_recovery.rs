//! Explicit recovery of Codex's projected SQLite history (GH #612).
//!
//! SQLite rows can survive an intentional deletion. Recovery is disabled by
//! default, requires confirmed absence of both rollout representations, and
//! labels every delivered conversation and message as partial.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use franken_agent_detection::connectors::codex::rollout_session_path;
use franken_agent_detection::{DiscoveredSourceRole, SourceCompletion, SourceScanHooks};
use serde_json::{Value, json};

use crate::franken_sync::compat::{OpenFlags, RowExt, open_with_flags};
use crate::franken_sync::{Connection, SqliteValue};

use super::path_policy::ScanExclusions;
use super::{
    DetectionResult, DiscoveredSourceFile, NormalizedConversation, NormalizedMessage, ScanContext,
    ScanRoot, reindex_messages,
};

const STATE_DB: &str = "state_5.sqlite";
const HISTORY_DB: &str = "thread_history_1.sqlite";
const PAGE_SIZE: i64 = 32;
const MAX_ITEM_BYTES: i64 = 1024 * 1024;
const MAX_THREAD_BYTES: usize = 100 * 1024 * 1024;
const MAX_THREAD_ITEMS: usize = 100_000;

pub(crate) fn enabled() -> bool {
    dotenvy::var("CASS_CODEX_SQLITE_RECOVERY").is_ok_and(|value| value.trim() == "1")
}

pub(super) fn detect(detection: &mut DetectionResult) {
    let home = dotenvy::var("CODEX_HOME")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".codex"));
    let exclusions = ScanExclusions::from_env();
    if [home.join(STATE_DB), home.join(HISTORY_DB)]
        .iter()
        .all(|path| path.is_file() && !exclusions.excludes(path))
    {
        detection.detected = true;
        detection
            .evidence
            .push("Codex SQLite history exists (partial recovery explicitly enabled)".to_owned());
        detection.root_paths.retain(|path| {
            path != &home.join("sessions") && path != &home.join("archived_sessions")
        });
        if !detection.root_paths.contains(&home) {
            detection.root_paths.push(home);
        }
    }
}

/// Shared databases contain excluded threads too. Never expose them to raw
/// mirroring; scan emits admitted logical per-thread boundaries instead.
pub(super) fn discover(_ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
    Ok(Vec::new())
}

fn homes(ctx: &ScanContext) -> Vec<ScanRoot> {
    let roots = if ctx.use_default_detection() {
        vec![ScanRoot::local(super::archives::default_home(ctx))]
    } else {
        ctx.scan_roots.clone()
    };
    let mut homes = Vec::new();
    for root in roots {
        // A mirror's absolute paths describe another machine. Absence here
        // cannot prove that the original rollout is absent there.
        if root.origin.is_remote() || root.path.is_file() {
            continue;
        }
        homes.push(root.clone());
        if !root
            .path
            .ancestors()
            .any(|path| path.file_name().is_some_and(|name| name == ".codex"))
        {
            homes.push(root.with_path(root.path.join(".codex")));
        }
    }
    homes
}

#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

fn stamp(path: &Path) -> Result<Option<FileStamp>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
    };
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "Codex SQLite recovery requires a regular source file: {}",
        path.display()
    );
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Ok(Some(FileStamp {
        len: metadata.len(),
        modified: metadata.modified()?,
        #[cfg(unix)]
        identity: (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ),
    }))
}

fn bundle_paths(home: &Path) -> Vec<PathBuf> {
    [STATE_DB, HISTORY_DB]
        .into_iter()
        .flat_map(|name| {
            ["", "-wal", "-shm", "-journal"]
                .into_iter()
                .map(move |suffix| home.join(format!("{name}{suffix}")))
        })
        .collect()
}

fn observe(paths: &[PathBuf]) -> Result<Vec<Option<FileStamp>>> {
    paths.iter().map(|path| stamp(path)).collect()
}

fn read_only(path: &Path) -> Result<Connection> {
    let path_text = path
        .to_str()
        .context("Codex SQLite recovery requires a Unicode database path")?;
    let connection = open_with_flags(path_text, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open Codex history read-only: {}", path.display()))?;
    // Hold read snapshots across pages, without migrations, journal changes,
    // checkpoint, WAL-index repair or CREATE-on-missing opens.
    connection.execute("BEGIN")?;
    Ok(connection)
}

/// Existing entries (including links and unreadable files) veto recovery.
/// NotADirectory, I/O failures and dangling ancestors do not prove absence.
fn definitely_missing(path: &Path, home: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    for ancestor in path.ancestors().skip(1) {
        // An explicitly selected home may itself be an alias. Nested links
        // are not traversed by ordinary discovery and cannot widen recovery.
        if ancestor == home {
            return fs::metadata(home).map(|metadata| metadata.is_dir());
        }
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) if !metadata.is_dir() || metadata.file_type().is_symlink() => {
                return Ok(false);
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

struct Thread {
    id: String,
    cwd: Option<String>,
    source: Option<String>,
    rollout_path: String,
}

struct Candidate {
    thread: Thread,
    home: PathBuf,
    plain: PathBuf,
    rollout_paths: Vec<PathBuf>,
    rollout_id: String,
    external_id: String,
    source: DiscoveredSourceFile,
}

impl Candidate {
    fn from_thread(
        ctx: &ScanContext,
        home: &ScanRoot,
        history: &Path,
        thread: Thread,
    ) -> Option<Self> {
        // IDs also form a logical path component. Refuse traversal rather
        // than replacing a provider's identity with an invented one.
        let mut components = Path::new(&thread.id).components();
        if thread.id.is_empty()
            || thread.id.len() > 255
            || !matches!(components.next(), Some(Component::Normal(_)))
            || components.next().is_some()
        {
            return None;
        }
        let original = Path::new(&thread.rollout_path);
        if original.as_os_str().is_empty()
            || original
                .components()
                .any(|part| part == Component::ParentDir)
        {
            return None;
        }
        let absolute_home = std::path::absolute(&home.path).ok()?;
        let canonical_home = fs::canonicalize(&home.path).ok()?;
        let absolute_path = if original.is_absolute() {
            original.to_path_buf()
        } else {
            absolute_home.join(original)
        };
        let relative = absolute_path
            .strip_prefix(&absolute_home)
            .or_else(|_| absolute_path.strip_prefix(&canonical_home))
            .ok()?;
        if !matches!(
            relative.components().next(),
            Some(Component::Normal(name)) if name == "sessions" || name == "archived_sessions"
        ) {
            return None;
        }
        // Keep ordinary discovery's spelling for source paths and archive
        // identity, even when SQLite records an absolute path for a relative
        // CODEX_HOME or for an explicitly selected root alias.
        let path = home.path.join(relative);
        let name = path.file_name()?.to_str()?;
        if !name.starts_with("rollout-") {
            return None;
        }
        let plain = if name.ends_with(".jsonl.zst") {
            path.with_extension("")
        } else if name.ends_with(".jsonl") {
            path
        } else {
            return None;
        };
        let rollout_paths = rollout_representations(&home.path, &plain)?;
        let stem = plain.file_stem()?.to_str()?;
        let rollout_id = stem
            .get(stem.len().saturating_sub(36)..)
            .filter(|id| valid_uuid(id))
            .unwrap_or(&thread.id)
            .to_owned();
        let external_id = rollout_identity(ctx, home, &plain)?;
        let source = DiscoveredSourceFile::new(
            "codex",
            home,
            history.join(&thread.id),
            DiscoveredSourceRole::PrimarySessionLog,
            false,
        );
        Some(Self {
            thread,
            home: home.path.clone(),
            plain,
            rollout_paths,
            rollout_id,
            external_id,
            source,
        })
    }

    fn eligible(&self, exclusions: &ScanExclusions) -> Result<bool> {
        if exclusions.excludes(&self.source.source_path) {
            return Ok(false);
        }
        for path in &self.rollout_paths {
            if exclusions.try_excludes_codex(path)? || !definitely_missing(path, &self.home)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Codex moves native rollouts between dated active directories and a flat
/// archive. A stale state-table path cannot override either representation,
/// including when the alternate collection is deliberately excluded.
fn rollout_representations(home: &Path, plain: &Path) -> Option<Vec<PathBuf>> {
    let mut originals = vec![
        plain.to_path_buf(),
        home.join("archived_sessions").join(plain.file_name()?),
    ];
    if let Some(relative) = super::archives::native_session_id(plain) {
        originals.push(home.join("sessions").join(relative).with_extension("jsonl"));
    } else if plain.starts_with(home.join("archived_sessions")) {
        // An unknown archived naming layout cannot establish where its
        // active counterpart would have lived. Keep this case unrecovered.
        return None;
    }
    let mut paths = Vec::with_capacity(6);
    for original in originals {
        if paths.contains(&original) {
            continue;
        }
        let mut compressed = original.as_os_str().to_os_string();
        compressed.push(".zst");
        paths.push(original);
        paths.push(PathBuf::from(compressed));
    }
    Some(paths)
}

/// Canonical restoration and discovery share the same managed rollout names.
/// A moved archive may supersede a recovery without granting a foreign home
/// or a merely matching UUID permission to replace its conversation.
pub(crate) fn matches_rollout(metadata: &Value, path: &Path) -> bool {
    if !super::is_sqlite_recovery(metadata) {
        return false;
    }
    let (Some(history), Some(plain)) = (
        metadata
            .pointer("/recovery/history_db")
            .and_then(Value::as_str),
        metadata
            .pointer("/recovery/rollout_path")
            .and_then(Value::as_str),
    ) else {
        return false;
    };
    let history = Path::new(history);
    let plain = Path::new(plain);
    let Some(home) = history.parent() else {
        return false;
    };
    let Ok(relative) = plain.strip_prefix(home) else {
        return false;
    };
    if history.file_name().is_none_or(|name| name != HISTORY_DB)
        || relative
            .components()
            .any(|part| part == Component::ParentDir)
        || !matches!(
            relative.components().next(),
            Some(Component::Normal(name)) if name == "sessions" || name == "archived_sessions"
        )
    {
        return false;
    }
    rollout_representations(home, plain).is_some_and(|paths| paths.iter().any(|p| p == path))
}

fn rollout_identity(ctx: &ScanContext, home: &ScanRoot, plain: &Path) -> Option<String> {
    // Match ordinary discovery, including a parent-of-.codex root. Native
    // thread IDs remain explicit metadata; the archive key must also survive
    // a later return of the real rollout.
    let root = super::discovery::source_roots(ctx)
        .into_iter()
        .find(|root| {
            let sessions = root.path.join("sessions");
            let selected = if sessions.is_dir() {
                &sessions
            } else {
                &root.path
            };
            plain.starts_with(selected)
        })
        .unwrap_or_else(|| home.clone());
    let source = DiscoveredSourceFile::new(
        "codex",
        &root,
        plain.to_path_buf(),
        DiscoveredSourceRole::PrimarySessionLog,
        true,
    );
    super::archives::session_id(ctx, &source).or_else(|| {
        plain
            .strip_prefix(root.path.join("sessions"))
            .or_else(|_| plain.strip_prefix(&root.path))
            .ok()
            .and_then(|relative| rollout_session_path(relative).to_str().map(str::to_owned))
    })
}

fn valid_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn thread_page(state: &Connection, after: Option<&str>) -> Result<Vec<Thread>> {
    let (sql, parameters) = match after {
        None => (
            "SELECT id, cwd, source, rollout_path FROM threads ORDER BY id LIMIT 32",
            Vec::new(),
        ),
        Some(id) => (
            "SELECT id, cwd, source, rollout_path FROM threads WHERE id > ?1 ORDER BY id LIMIT 32",
            vec![SqliteValue::Text(id.to_owned().into())],
        ),
    };
    state
        .query_with_params(sql, &parameters)?
        .into_iter()
        .map(|row| {
            Ok(Thread {
                id: row.get_typed(0)?,
                cwd: row.get_typed(1)?,
                source: row.get_typed(2)?,
                rollout_path: row.get_typed(3)?,
            })
        })
        .collect()
}

struct Item {
    rowid: i64,
    turn_id: String,
    item_id: String,
    ordinal: i64,
    timestamp: Option<i64>,
    json: Option<String>,
}

fn item_page(
    history: &Connection,
    thread_id: &str,
    after: Option<(i64, i64)>,
) -> Result<Vec<Item>> {
    let mut parameters = vec![
        SqliteValue::Text(thread_id.to_owned().into()),
        SqliteValue::Integer(MAX_ITEM_BYTES),
        SqliteValue::Integer(PAGE_SIZE),
    ];
    let query = if let Some((ordinal, rowid)) = after {
        parameters.push(SqliteValue::Integer(ordinal));
        parameters.push(SqliteValue::Integer(rowid));
        "SELECT rowid, turn_id, item_id, rollout_ordinal, created_at_ms, \
         CASE WHEN length(CAST(item_json AS BLOB)) <= ?2 THEN item_json ELSE NULL END \
         FROM thread_items WHERE thread_id = ?1 \
         AND (rollout_ordinal > ?4 OR (rollout_ordinal = ?4 AND rowid > ?5)) \
         ORDER BY rollout_ordinal, rowid LIMIT ?3"
    } else {
        "SELECT rowid, turn_id, item_id, rollout_ordinal, created_at_ms, \
         CASE WHEN length(CAST(item_json AS BLOB)) <= ?2 THEN item_json ELSE NULL END \
         FROM thread_items WHERE thread_id = ?1 ORDER BY rollout_ordinal, rowid LIMIT ?3"
    };
    history
        .query_with_params(query, &parameters)?
        .into_iter()
        .map(|row| {
            Ok(Item {
                rowid: row.get_typed(0)?,
                turn_id: row.get_typed(1)?,
                item_id: row.get_typed(2)?,
                ordinal: row.get_typed(3)?,
                timestamp: row.get_typed(4)?,
                json: row.get_typed(5)?,
            })
        })
        .collect()
}

fn project_item(
    candidate: &Candidate,
    item: &Item,
    raw: &str,
) -> Result<Option<NormalizedMessage>> {
    let payload: Value = serde_json::from_str(raw).context("decode Codex SQLite projected item")?;
    let kind = payload.get("type").and_then(Value::as_str);
    let (role, content) = match kind {
        Some("userMessage") => {
            let parts = payload
                .get("content")
                .and_then(Value::as_array)
                .context("Codex projected user message has no content array")?;
            let text = parts
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            ("user", text)
        }
        Some("agentMessage") => (
            "assistant",
            payload
                .get("text")
                .and_then(Value::as_str)
                .context("Codex projected agent message has no text")?
                .to_owned(),
        ),
        // Tools, reasoning and future payloads are not a complete rollout.
        // Never promote opaque JSON or local image paths into message text.
        _ => return Ok(None),
    };
    if content.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(NormalizedMessage {
        idx: 0,
        role: role.to_owned(),
        author: None,
        created_at: item.timestamp,
        content,
        extra: json!({
            "partial": true,
            "type": kind,
            "thread_id": candidate.thread.id,
            "turn_id": item.turn_id,
            "item_id": item.item_id,
            "rollout_ordinal": item.ordinal,
            "source_rowid": item.rowid,
        }),
        snippets: Vec::new(),
        invocations: Vec::new(),
    }))
}

fn conversation(
    history: &Connection,
    state_path: &Path,
    history_path: &Path,
    candidate: &Candidate,
    ctx: &ScanContext,
) -> Result<Option<NormalizedConversation>> {
    let mut after = None;
    let mut bytes = 0usize;
    let mut items = 0usize;
    let mut omitted = 0usize;
    let mut messages = Vec::new();
    loop {
        let page = item_page(history, &candidate.rollout_id, after)?;
        if page.is_empty() {
            break;
        }
        for item in page {
            after = Some((item.ordinal, item.rowid));
            items += 1;
            ensure!(
                items <= MAX_THREAD_ITEMS,
                "Codex SQLite recovery exceeds its per-thread item budget"
            );
            let raw = item
                .json
                .as_deref()
                .context("Codex SQLite item is NULL or exceeds the 1 MiB recovery limit")?;
            bytes = bytes.saturating_add(raw.len());
            ensure!(
                bytes <= MAX_THREAD_BYTES,
                "Codex SQLite recovery exceeds its 100 MiB per-thread byte budget"
            );
            if let Some(message) = project_item(candidate, &item, raw)? {
                messages.push(message);
            } else {
                omitted += 1;
            }
        }
        if let Some(tick) = &ctx.progress_tick {
            tick();
        }
    }
    if messages.is_empty() {
        return Ok(None);
    }
    reindex_messages(&mut messages);
    let title = messages
        .iter()
        .find(|message| message.role == "user")
        .or_else(|| messages.first())
        .map(|message| {
            format!(
                "[Partial SQLite recovery] {}",
                message.content.chars().take(100).collect::<String>()
            )
        });
    Ok(Some(NormalizedConversation {
        agent_slug: "codex".to_owned(),
        external_id: Some(candidate.external_id.clone()),
        title,
        workspace: candidate
            .thread
            .cwd
            .as_deref()
            .filter(|cwd| !cwd.is_empty())
            .map(PathBuf::from),
        source_path: candidate.source.source_path.clone(),
        started_at: messages
            .iter()
            .filter_map(|message| message.created_at)
            .min(),
        ended_at: messages
            .iter()
            .filter_map(|message| message.created_at)
            .max(),
        metadata: json!({
            "source": "codex_sqlite",
            "session_id": candidate.thread.id,
            "partial": true,
            "recovery": {
                "kind": "codex_sqlite",
                "thread_id": candidate.thread.id,
                "rollout_id": candidate.rollout_id,
                "rollout_path": candidate.plain,
                "state_db": state_path,
                "history_db": history_path,
                "thread_source": candidate.thread.source,
                "omitted_items": omitted,
            },
        }),
        messages,
    }))
}

pub(super) fn scan(
    ctx: &ScanContext,
    hooks: &mut SourceScanHooks<'_>,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    let exclusions = ScanExclusions::from_env();
    exclusions.validate_codex()?;
    let mut seen = HashSet::new();
    for home in homes(ctx) {
        if exclusions.excludes(&home.path) {
            continue;
        }
        let state_path = home.path.join(STATE_DB);
        let history_path = home.path.join(HISTORY_DB);
        let paths = bundle_paths(&home.path);
        if paths.iter().any(|path| exclusions.excludes(path)) {
            continue;
        }
        let before = observe(&paths)?;
        if before.first().is_none_or(Option::is_none) || before.get(4).is_none_or(Option::is_none) {
            continue;
        }
        let identity = fs::canonicalize(&history_path)?;
        if !seen.insert(identity) {
            continue;
        }
        let state = read_only(&state_path)?;
        let history = read_only(&history_path)?;
        let mut after = None;
        loop {
            let page = thread_page(&state, after.as_deref())
                .context("read Codex state threads for SQLite recovery")?;
            if page.is_empty() {
                break;
            }
            for thread in page {
                after = Some(thread.id.clone());
                let Some(candidate) = Candidate::from_thread(ctx, &home, &history_path, thread)
                else {
                    continue;
                };
                if !candidate.eligible(&exclusions)? || !hooks.should_scan(&candidate.source) {
                    continue;
                }
                let recovered =
                    conversation(&history, &state_path, &history_path, &candidate, ctx)?;
                ensure!(
                    observe(&paths)? == before,
                    "Codex SQLite source changed during recovery; retry the scan"
                );
                // Recheck after reading: a rollout appearing mid-scan wins.
                if !candidate.eligible(&exclusions)? {
                    continue;
                }
                let emitted = usize::from(recovered.is_some());
                if let Some(recovered) = recovered {
                    on_conversation(recovered)?;
                }
                // No fs metadata: the host flushes delivery but cannot mint
                // an unchanged-file receipt for this virtual source.
                hooks.complete(&SourceCompletion {
                    source: candidate.source,
                    required_sidecars: Vec::new(),
                    conversations_emitted: emitted,
                })?;
            }
            if let Some(tick) = &ctx.progress_tick {
                tick();
            }
        }
        state.close_without_checkpoint()?;
        history.close_without_checkpoint()?;
    }
    Ok(())
}

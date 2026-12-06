//! `cass forget --apply` must stop every search surface from returning the
//! forgotten conversations (bead coding_agent_session_search-2l1b0.50).
//!
//! Before the fix, forget deleted the canonical rows and rebuilt FTS and
//! analytics, but left the Quill lexical generation untouched. Quill documents
//! store message content, so a plain search kept returning the forgotten text
//! until some later `cass index` rebuilt the index.
//!
//! Forget does not rewrite semantic vectors; it drops the semantic embed
//! watermark. Explicit semantic search then fails closed
//! (`semantic-unavailable`) until `cass index --semantic` re-embeds from the
//! canonical rows; the surface test proves no surface leaks meanwhile and
//! that the catch-up restores semantic search.
//!
//! Each step logs one JSON line on stderr: step, command, exit code, elapsed.

use assert_cmd::Command;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Instant;
use tempfile::TempDir;
use walkdir::WalkDir;

mod util;
use util::cass_bin;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const FORGOTTEN_MARKER: &str = "forgetmarkeralpha";
const KEPT_MARKER: &str = "keepmarkerbeta";
const SIBLING_MARKER: &str = "siblingmarkerdelta";
const LATE_MARKER: &str = "latemarkergamma";
const FORGOTTEN_APPEND_MARKER: &str = "forgottenappendmarkerepsilon";
/// The forgotten rollout's session id, which appears in every rendering of it.
const FORGOTTEN_SESSION: &str = "forget-a";

const LEXICAL: &[&str] = &["--mode", "lexical"];
/// Every search surface a hash-tier archive serves without a model download.
const SURFACES: &[(&str, &[&str])] = &[
    ("lexical", LEXICAL),
    ("semantic", &["--mode", "semantic", "--model", "hash"]),
    (
        "semantic-fast-only",
        &["--mode", "semantic", "--model", "hash", "--fast-only"],
    ),
    ("hybrid", &["--mode", "hybrid", "--model", "hash"]),
];

struct Archive {
    home: TempDir,
    data_dir: PathBuf,
}

impl Archive {
    fn cmd(&self) -> Command {
        let mut cmd = Command::new(cass_bin());
        cmd.env("HOME", self.home.path())
            .env("CODEX_HOME", self.home.path().join(".codex"))
            .env("CLAUDE_CONFIG_DIR", self.home.path().join(".claude"))
            .env("XDG_DATA_HOME", self.home.path().join(".local/share"))
            .env("XDG_CONFIG_HOME", self.home.path().join(".config"))
            .env(
                "OPENCODE_SQLITE_DB",
                self.home.path().join(".local/share/opencode/opencode.db"),
            )
            .env(
                "CASS_DEVIN_DATA_ROOT",
                self.home.path().join(".local/share/devin/cli"),
            )
            .env_remove("CASS_EXCLUDE_PATHS")
            .env_remove("CASS_EXCLUDE_WORKSPACES")
            .env("CASS_DATA_DIR", &self.data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .current_dir(self.home.path());
        cmd
    }

    /// Run one step and log it; the caller judges the exit status.
    fn run_step(&self, step: &str, mut cmd: Command, args: &[&str]) -> TestResult<Output> {
        let started = Instant::now();
        let output = cmd.args(args).output()?;
        eprintln!(
            "{}",
            json!({
                "test": "cli_forget",
                "step": step,
                "command": args,
                "exit": output.status.code(),
                "elapsed_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                "stderr_tail": String::from_utf8_lossy(&output.stderr)
                    .lines()
                    .rev()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or_default(),
            })
        );
        Ok(output)
    }

    fn succeed(&self, step: &str, args: &[&str]) -> TestResult<Output> {
        let output = self.run_step(step, self.cmd(), args)?;
        if !output.status.success() {
            return Err(
                format!("{step} failed: {}", String::from_utf8_lossy(&output.stderr)).into(),
            );
        }
        Ok(output)
    }

    /// `(source_path, content)` of every hit for `query` on one surface.
    fn search_hits(&self, query: &str, surface: &[&str]) -> TestResult<Vec<(String, String)>> {
        self.search_hits_or_unavailable(query, surface)?
            .ok_or_else(|| format!("search {} is semantic-unavailable", surface.join(" ")).into())
    }

    /// Like `search_hits`, but `None` when the surface fails closed with
    /// exit 15 `semantic-unavailable`.
    fn search_hits_or_unavailable(
        &self,
        query: &str,
        surface: &[&str],
    ) -> TestResult<Option<Vec<(String, String)>>> {
        let mut args = vec!["search", query, "--robot", "--limit", "10"];
        args.extend_from_slice(surface);
        let step = format!("search {}", surface.join(" "));
        let output = self.run_step(&step, self.cmd(), &args)?;
        if output.status.code() == Some(15) {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let envelope: Value = serde_json::from_str(
                stderr
                    .lines()
                    .rev()
                    .find(|line| !line.trim().is_empty())
                    .ok_or("exit 15 without an error envelope")?,
            )?;
            if envelope["error"]["kind"] == "semantic-unavailable" {
                return Ok(None);
            }
        }
        if !output.status.success() {
            return Err(
                format!("{step} failed: {}", String::from_utf8_lossy(&output.stderr)).into(),
            );
        }
        let payload: Value = serde_json::from_slice(&output.stdout)?;
        let hits = payload["hits"]
            .as_array()
            .ok_or("search payload has no hits array")?;
        Ok(Some(
            hits.iter()
                .map(|hit| {
                    (
                        hit["source_path"].as_str().unwrap_or_default().to_string(),
                        hit["content"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect(),
        ))
    }

    fn search_hit_paths(&self, marker: &str) -> TestResult<Vec<String>> {
        Ok(self
            .search_hits(marker, LEXICAL)?
            .into_iter()
            .map(|(path, _)| path)
            .collect())
    }

    fn pack(&self, query: &str) -> TestResult<String> {
        let output = self.succeed("pack", &["pack", query, "--json"])?;
        Ok(String::from_utf8(output.stdout)?)
    }

    /// The forget report; `--apply` only when `apply`.
    fn forget(&self, source_glob: &str, apply: bool) -> TestResult<Value> {
        self.forget_selected(&["--source-glob", source_glob], apply)
    }

    fn forget_selected(&self, selectors: &[&str], apply: bool) -> TestResult<Value> {
        let mut args = vec!["forget", "--json"];
        args.extend_from_slice(selectors);
        if apply {
            args.push("--apply");
        }
        let step = if apply {
            "forget --apply"
        } else {
            "forget dry-run"
        };
        let output = self.succeed(step, &args)?;
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn index(&self, extra: &[&str]) -> TestResult {
        let mut args = vec!["index", "--json", "--no-progress-events"];
        args.extend_from_slice(extra);
        self.succeed(&format!("index {}", extra.join(" ")), &args)?;
        Ok(())
    }

    /// Whether `cass status` reports the semantic assets current for the
    /// canonical database. A hash-only archive has no quality tier, so the
    /// check is no lexical fallback and a fast tier matching the database.
    fn semantic_status_is_current(&self) -> TestResult<bool> {
        let output = self.succeed("status", &["status", "--json"])?;
        let status: Value = serde_json::from_slice(&output.stdout)?;
        let semantic = &status["semantic"];
        eprintln!(
            "{}",
            json!({
                "test": "cli_forget",
                "step": "status semantic",
                "status": semantic["status"],
                "fallback_mode": semantic["fallback_mode"],
                "fast_tier_current_db_matches": semantic["fast_tier"]["current_db_matches"],
                "summary": semantic["summary"],
            })
        );
        Ok(semantic["fallback_mode"].is_null()
            && semantic["fast_tier"]["current_db_matches"] == true)
    }
}

/// A real-format Codex rollout (the connector only reads `rollout-*.jsonl`).
fn write_codex_rollout(codex_home: &Path, name: &str, marker: &str) -> TestResult<PathBuf> {
    let dir = codex_home.join("sessions/2026/09/20");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("rollout-2026-09-20T10-00-00-{name}.jsonl"));
    let lines = [
        format!(
            r#"{{"timestamp":"2026-09-20T10:00:00.000Z","type":"session_meta","payload":{{"id":"{name}","cwd":"/work/forget-test","cli_version":"0.42.0"}}}}"#
        ),
        format!(
            r#"{{"timestamp":"2026-09-20T10:00:01.000Z","type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"please remember {marker} for later"}}]}}}}"#
        ),
        format!(
            r#"{{"timestamp":"2026-09-20T10:00:02.000Z","type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"text","text":"noted {marker} in the notes"}}]}}}}"#
        ),
    ];
    fs::write(&path, lines.join("\n") + "\n")?;
    Ok(path)
}

/// Two indexed rollouts; `index_args` extends `cass index --full`.
fn indexed_archive(index_args: &[&str]) -> TestResult<(Archive, PathBuf)> {
    let home = TempDir::new()?;
    let data_dir = home.path().join("cass-data");
    fs::create_dir_all(&data_dir)?;
    let codex_home = home.path().join(".codex");
    let forgotten = write_codex_rollout(&codex_home, FORGOTTEN_SESSION, FORGOTTEN_MARKER)?;
    write_codex_rollout(&codex_home, "keep-b", KEPT_MARKER)?;
    let archive = Archive { home, data_dir };
    let mut full = vec!["--full"];
    full.extend_from_slice(index_args);
    archive.index(&full)?;
    Ok((archive, forgotten))
}

fn write_workspace_rollout(
    archive: &Archive,
    name: &str,
    marker: &str,
    workspace: &str,
    timestamp: chrono::DateTime<chrono::Utc>,
) -> TestResult<PathBuf> {
    let dir = archive.home.path().join(".codex/sessions/2026/01/01");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("rollout-{name}.jsonl"));
    let events = [
        json!({
            "timestamp": timestamp.to_rfc3339(), "type": "session_meta",
            "payload": { "id": name, "cwd": workspace, "cli_version": "0.42.0" }
        }),
        json!({
            "timestamp": timestamp.to_rfc3339(), "type": "response_item",
            "payload": { "type": "message", "role": "user", "content": [
                { "type": "input_text", "text": format!("remember {marker}") }
            ] }
        }),
    ];
    let mut file = fs::File::create(&path)?;
    for event in events {
        writeln!(file, "{event}")?;
    }
    Ok(path)
}

fn workspace_archive() -> TestResult<Archive> {
    let home = TempDir::new()?;
    let data_dir = home.path().join("cass-data");
    fs::create_dir_all(&data_dir)?;
    let archive = Archive { home, data_dir };
    let now = chrono::Utc::now();
    write_workspace_rollout(
        &archive,
        "old-scratch",
        FORGOTTEN_MARKER,
        "/work/scratch/retired",
        now - chrono::Duration::days(180),
    )?;
    write_workspace_rollout(
        &archive,
        "old-kept",
        KEPT_MARKER,
        "/work/production",
        now - chrono::Duration::days(180),
    )?;
    write_workspace_rollout(
        &archive,
        "recent-scratch",
        LATE_MARKER,
        "/work/scratch/current",
        now,
    )?;
    archive.index(&["--full"])?;
    for marker in [FORGOTTEN_MARKER, KEPT_MARKER, LATE_MARKER] {
        assert!(
            !archive.search_hit_paths(marker)?.is_empty(),
            "fixture missing: {marker}"
        );
    }
    Ok(archive)
}

#[test]
fn forget_workspace_preview_then_apply_selects_recorded_workspace() -> TestResult {
    let archive = workspace_archive()?;
    let selectors = ["--workspace-glob", "/work/scratch/*"];
    let before = derived_assets(&archive.data_dir)?;
    let preview = archive.forget_selected(&selectors, false)?;
    assert_eq!(preview["conversations_matched"], 2);
    assert_eq!(preview["conversations_deleted"], 0);
    assert_eq!(preview["workspace_glob"], "/work/scratch/*");
    assert_eq!(before, derived_assets(&archive.data_dir)?);
    assert!(!archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    let applied = archive.forget_selected(&selectors, true)?;
    assert_eq!(applied["conversations_deleted"], 2);
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(archive.search_hit_paths(LATE_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    Ok(())
}

#[test]
fn forget_age_preview_then_apply_keeps_recent_messages() -> TestResult {
    let archive = workspace_archive()?;
    let selectors = ["--older-than", "90d"];
    let preview = archive.forget_selected(&selectors, false)?;
    assert_eq!(preview["conversations_matched"], 2);
    assert_eq!(preview["conversations_deleted"], 0);
    assert_eq!(preview["older_than"], "90d");
    assert!(preview["before_ms"].as_i64().is_some());
    assert!(!archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    let applied = archive.forget_selected(&selectors, true)?;
    assert_eq!(applied["conversations_deleted"], 2);
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(LATE_MARKER)?.is_empty());
    Ok(())
}

#[test]
fn forget_combines_source_workspace_and_age_selectors() -> TestResult {
    let archive = workspace_archive()?;
    let selectors = [
        "--source-glob",
        "**/rollout-old-*.jsonl",
        "--source-glob",
        "**/rollout-recent-*.jsonl",
        "--workspace-glob",
        "/work/scratch/*",
        "--older-than",
        "90d",
    ];
    let preview = archive.forget_selected(&selectors, false)?;
    assert_eq!(preview["conversations_matched"], 1);
    assert_eq!(
        archive.forget_selected(&selectors, true)?["conversations_deleted"],
        1
    );
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(LATE_MARKER)?.is_empty());
    archive.index(&["--full"])?;
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    Ok(())
}

#[test]
fn forget_source_path_treats_glob_metacharacters_literally() -> TestResult {
    let home = TempDir::new()?;
    let data_dir = home.path().join("cass-data");
    fs::create_dir_all(&data_dir)?;
    let codex_home = home.path().join(".codex");
    let literal = write_codex_rollout(&codex_home, "literal-[ab]", FORGOTTEN_MARKER)?;
    let neighbour = write_codex_rollout(&codex_home, "literal-a", KEPT_MARKER)?;
    let archive = Archive { home, data_dir };
    archive.index(&["--full"])?;
    let literal_str = literal.to_str().ok_or("non-utf8 fixture path")?;
    let neighbour_str = neighbour.to_str().ok_or("non-utf8 fixture path")?;
    let source_before = fs::read(&literal)?;

    // This spelling is an active glob and would select the unrelated file.
    // A source-path selector must instead select the literal bracketed name.
    assert_eq!(
        archive.forget(literal_str, false)?["conversations_matched"],
        1
    );
    assert!(
        archive
            .search_hit_paths(FORGOTTEN_MARKER)?
            .contains(&literal_str.to_owned())
    );
    assert!(
        archive
            .search_hit_paths(KEPT_MARKER)?
            .contains(&neighbour_str.to_owned())
    );
    let selectors = ["--source-path", literal_str, "--source-path", literal_str];
    let preview = archive.forget_selected(&selectors, false)?;
    assert_eq!(preview["conversations_matched"], 1);
    let applied = archive.forget_selected(&selectors, true)?;
    assert_eq!(applied["conversations_deleted"], 1);
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(
        archive
            .search_hit_paths(KEPT_MARKER)?
            .contains(&neighbour_str.to_owned())
    );
    assert_eq!(fs::read(&literal)?, source_before);
    archive.index(&["--full"])?;
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(
        archive
            .search_hit_paths(KEPT_MARKER)?
            .contains(&neighbour_str.to_owned())
    );
    Ok(())
}

fn insert_opencode_message(
    conn: &coding_agent_search::franken_sync::Connection,
    session: &str,
    message: &str,
    marker: &str,
    timestamp: i64,
) -> TestResult {
    use coding_agent_search::franken_sync::{compat::ConnectionExt, params};
    conn.execute_compat(
        "INSERT INTO message (id, session_id, time_created, time_updated, data)
         VALUES (?1, ?2, ?3, ?3, ?4)",
        params![
            message,
            session,
            timestamp,
            json!({ "role": "user" }).to_string()
        ],
    )?;
    conn.execute_compat(
        "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
         VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
        params![
            format!("part-{message}"),
            message,
            session,
            timestamp,
            json!({ "type": "text", "text": format!("remember {marker}") }).to_string()
        ],
    )?;
    conn.execute_compat(
        "UPDATE session SET time_updated = ?1 WHERE id = ?2",
        params![timestamp, session],
    )?;
    Ok(())
}

fn assert_shared_session_tombstone(archive: &Archive, source: &Path, provider: &str) -> TestResult {
    use coding_agent_search::storage::sqlite::{ForgottenConversationKey, FrankenStorage};

    let storage = FrankenStorage::open_readonly(&archive.data_dir.join("agent_search.db"))?;
    let keys = storage.forgotten_conversation_keys()?;
    assert_eq!(keys.len(), 1);
    assert!(keys.contains(&ForgottenConversationKey {
        source_id: "local".into(),
        agent_slug: provider.into(),
        source_path: source.join("ses-forgotten").to_string_lossy().into_owned(),
        external_id: "ses-forgotten".into(),
    }));
    assert!(
        storage.forgotten_source_stamps()?.is_empty(),
        "logical database/session paths need real session identities, not absent-file stamps"
    );
    storage.close_without_checkpoint()?;
    Ok(())
}

fn index_shared_with_raw_capture(archive: &Archive, extra: &[&str]) -> TestResult {
    let mut cmd = archive.cmd();
    cmd.env("CASS_RAW_MIRROR", "1")
        .env("CASS_RAW_MIRROR_AUTO_PRUNE", "0")
        .env("CASS_RAW_MIRROR_MIN_FREE_BYTES", "0")
        .env("CASS_RAW_MIRROR_MAX_BYTES", "67108864");
    let mut args = vec!["index", "--json", "--no-progress-events"];
    args.extend_from_slice(extra);
    let output = archive.run_step("index shared store with raw capture enabled", cmd, &args)?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// Capture identities for a physical database and its SQLite sidecars.
/// Existing manifests may gain links; only a new capture violates exclusion.
fn raw_source_manifest_ids(data_dir: &Path, source: &Path) -> TestResult<BTreeMap<String, String>> {
    let root = data_dir.join("raw-mirror/v1/manifests");
    let mut captures = BTreeMap::new();
    if !root.exists() {
        return Ok(captures);
    }
    let source = source.to_string_lossy();
    for entry in WalkDir::new(root) {
        let entry = entry?;
        if !entry.file_type().is_file()
            || entry
                .path()
                .extension()
                .is_none_or(|extension| extension != "json")
        {
            continue;
        }
        let manifest: Value = serde_json::from_slice(&fs::read(entry.path())?)?;
        let original_path = manifest["original_path"]
            .as_str()
            .ok_or("raw manifest has no original_path")?;
        if original_path == source.as_ref()
            || original_path
                .strip_prefix(source.as_ref())
                .is_some_and(|suffix| matches!(suffix, "-wal" | "-shm" | "-journal"))
        {
            let id = manifest["manifest_id"]
                .as_str()
                .ok_or("raw manifest has no manifest_id")?;
            captures.insert(id.to_string(), original_path.to_string());
        }
    }
    Ok(captures)
}

fn apply_shared_session_forget(
    archive: &Archive,
    source: &Path,
    provider: &str,
) -> TestResult<Vec<u8>> {
    assert!(!archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    assert!(
        raw_source_manifest_ids(&archive.data_dir, source)?
            .values()
            .any(|path| path.as_str() == source.to_string_lossy().as_ref()),
        "negative control: the physical shared database must have been raw-captured"
    );
    assert!(raw_mirror_holds(&archive.data_dir, FORGOTTEN_MARKER)?);
    assert!(raw_mirror_holds(&archive.data_dir, KEPT_MARKER)?);
    let source_before = fs::read(source)?;
    let assets_before = derived_assets(&archive.data_dir)?;
    let selectors = ["--workspace-glob", "/work/scratch/*"];
    let preview = archive.forget_selected(&selectors, false)?;
    assert_eq!(preview["conversations_matched"], 1);
    assert_eq!(preview["messages_matched"], 1);
    assert_eq!(preview["conversations_deleted"], 0);
    assert_eq!(preview["dry_run"], true);
    assert_eq!(fs::read(source)?, source_before);
    assert_eq!(derived_assets(&archive.data_dir)?, assets_before);
    assert_eq!(
        archive.forget_selected(&selectors, true)?["conversations_deleted"],
        1
    );
    assert_eq!(
        fs::read(source)?,
        source_before,
        "forget rewrote the source store"
    );
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    assert_shared_session_tombstone(archive, source, provider)?;
    Ok(source_before)
}

fn assert_shared_forget_survives_rescans(
    archive: &Archive,
    source: &Path,
    original_captures: &BTreeMap<String, String>,
) -> TestResult {
    let source_before = fs::read(source)?;
    for extra in [&[][..], &["--full"][..]] {
        index_shared_with_raw_capture(archive, extra)?;
        assert!(
            archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty(),
            "index {extra:?} resurrected a forgotten shared-store session"
        );
        assert!(
            archive
                .search_hit_paths(FORGOTTEN_APPEND_MARKER)?
                .is_empty(),
            "own-message changes must not clear a durable session identity"
        );
        assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
        assert!(
            !archive.search_hit_paths(LATE_MARKER)?.is_empty(),
            "index {extra:?} suppressed the retained sibling's new message"
        );
        assert_eq!(
            raw_source_manifest_ids(&archive.data_dir, source)?,
            *original_captures,
            "index {extra:?} recaptured a database containing a forgotten session"
        );
        for marker in [LATE_MARKER, FORGOTTEN_APPEND_MARKER] {
            assert!(
                !raw_mirror_holds(&archive.data_dir, marker)?,
                "index {extra:?} raw-captured changed shared-store bytes"
            );
        }
        assert_eq!(fs::read(source)?, source_before);
    }
    Ok(())
}

fn indexed_opencode_archive(home: TempDir) -> TestResult<(Archive, PathBuf)> {
    indexed_opencode_archive_with_sessions(
        home,
        &[
            ("ses-forgotten", "/work/scratch/retired", FORGOTTEN_MARKER),
            ("ses-kept", "/work/production", KEPT_MARKER),
        ],
    )
}

fn indexed_opencode_archive_with_sessions(
    home: TempDir,
    sessions: &[(&str, &str, &str)],
) -> TestResult<(Archive, PathBuf)> {
    use coding_agent_search::franken_sync::{Connection, compat::ConnectionExt, params};

    let data_dir = home.path().join("cass-data");
    let source = home.path().join(".local/share/opencode/opencode.db");
    fs::create_dir_all(source.parent().ok_or("source has no parent")?)?;
    let conn = Connection::open(source.to_string_lossy().as_ref())?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE session (
            id TEXT PRIMARY KEY, project_id TEXT NOT NULL, slug TEXT NOT NULL,
            directory TEXT NOT NULL, title TEXT NOT NULL, version TEXT NOT NULL,
            time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL
         );
         CREATE TABLE message (
            id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
            time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL
         );
         CREATE TABLE part (
            id TEXT PRIMARY KEY, message_id TEXT NOT NULL, session_id TEXT NOT NULL,
            time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL
         );",
    )?;
    let timestamp = chrono::Utc::now().timestamp_millis() - 86_400_000;
    for &(session, workspace, marker) in sessions {
        conn.execute_compat(
            "INSERT INTO session
             (id, project_id, slug, directory, title, version, time_created, time_updated)
             VALUES (?1, ?1, ?1, ?2, ?1, '1.14.46', ?3, ?3)",
            params![session, workspace, timestamp],
        )?;
        insert_opencode_message(&conn, session, &format!("msg-{session}"), marker, timestamp)?;
    }
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(conn);

    let archive = Archive { home, data_dir };
    index_shared_with_raw_capture(&archive, &["--full"])?;
    Ok((archive, source))
}

/// The real shared-store negative control from GH #537: a retained sibling
/// changes the database's file stamp, but must not resurrect the forgotten ID.
#[test]
fn forgotten_opencode_session_stays_out_when_sibling_changes() -> TestResult {
    use coding_agent_search::franken_sync::Connection;

    let (archive, source) = indexed_opencode_archive(TempDir::new()?)?;
    let source_before = apply_shared_session_forget(&archive, &source, "opencode")?;
    let original_captures = raw_source_manifest_ids(&archive.data_dir, &source)?;

    let conn = Connection::open(source.to_string_lossy().as_ref())?;
    insert_opencode_message(
        &conn,
        "ses-kept",
        "msg-kept-appended",
        LATE_MARKER,
        chrono::Utc::now().timestamp_millis() + 2_000,
    )?;
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(conn);

    assert_ne!(
        fs::read(&source)?,
        source_before,
        "sibling must actually change the store"
    );
    assert_shared_forget_survives_rescans(&archive, &source, &original_captures)?;

    let conn = Connection::open(source.to_string_lossy().as_ref())?;
    insert_opencode_message(
        &conn,
        "ses-forgotten",
        "msg-forgotten-appended",
        FORGOTTEN_APPEND_MARKER,
        chrono::Utc::now().timestamp_millis() + 2_000,
    )?;
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(conn);
    assert_shared_forget_survives_rescans(&archive, &source, &original_captures)?;
    assert_shared_session_tombstone(&archive, &source, "opencode")?;
    Ok(())
}

#[test]
fn a_batch_of_shared_session_paths_preserves_siblings_and_durable_identities() -> TestResult {
    use coding_agent_search::franken_sync::Connection;
    use coding_agent_search::storage::sqlite::{ForgottenConversationKey, FrankenStorage};

    let (archive, source) = indexed_opencode_archive_with_sessions(
        TempDir::new()?,
        &[
            ("ses-forgotten", "/work/selected", FORGOTTEN_MARKER),
            ("ses-forgotten-two", "/work/selected", SIBLING_MARKER),
            ("ses-kept", "/work/production", KEPT_MARKER),
        ],
    )?;
    let first = source.join("ses-forgotten");
    let second = source.join("ses-forgotten-two");
    let first_str = first.to_str().ok_or("non-utf8 logical source")?;
    let second_str = second.to_str().ok_or("non-utf8 logical source")?;
    for marker in [FORGOTTEN_MARKER, SIBLING_MARKER, KEPT_MARKER] {
        assert!(!archive.search_hit_paths(marker)?.is_empty());
    }
    let original = fs::read(&source)?;
    let selectors = [
        "--source-path",
        first_str,
        "--source-path",
        second_str,
        "--source-glob",
        "**/opencode.db/ses-forgotten*",
        "--source-path",
        first_str,
    ];
    let report = archive.forget_selected(&selectors, true)?;
    assert_eq!(report["conversations_deleted"], 2);
    assert_eq!(
        fs::read(&source)?,
        original,
        "batch rewrote the shared source store"
    );
    let captures = raw_source_manifest_ids(&archive.data_dir, &source)?;
    let storage = FrankenStorage::open_readonly(&archive.data_dir.join("agent_search.db"))?;
    let keys = storage.forgotten_conversation_keys()?;
    assert_eq!(keys.len(), 2);
    assert!(storage.forgotten_source_stamps()?.is_empty());
    for (path, session) in [
        (first_str, "ses-forgotten"),
        (second_str, "ses-forgotten-two"),
    ] {
        assert!(keys.contains(&ForgottenConversationKey {
            source_id: "local".into(),
            agent_slug: "opencode".into(),
            source_path: path.into(),
            external_id: session.into(),
        }));
    }
    drop(storage);

    let conn = Connection::open(source.to_string_lossy().as_ref())?;
    insert_opencode_message(
        &conn,
        "ses-kept",
        "msg-kept-new",
        LATE_MARKER,
        chrono::Utc::now().timestamp_millis() + 2_000,
    )?;
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(conn);
    assert_ne!(
        fs::read(&source)?,
        original,
        "the fixture must change its shared file stamp"
    );
    for extra in [&[][..], &["--full"][..]] {
        index_shared_with_raw_capture(&archive, extra)?;
        assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
        assert!(archive.search_hit_paths(SIBLING_MARKER)?.is_empty());
        assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
        assert!(!archive.search_hit_paths(LATE_MARKER)?.is_empty());
        let storage = FrankenStorage::open_readonly(&archive.data_dir.join("agent_search.db"))?;
        assert_eq!(storage.forgotten_conversation_keys()?, keys);
        assert_eq!(storage.total_conversation_count()?, 1);
        assert_eq!(
            raw_source_manifest_ids(&archive.data_dir, &source)?,
            captures,
            "rescanning the shared file must not capture forgotten raw content again"
        );
        assert!(!raw_mirror_holds(&archive.data_dir, LATE_MARKER)?);
    }
    Ok(())
}

#[test]
fn shared_session_reinclusion_requires_apply_and_preserves_other_exclusions() -> TestResult {
    let home = tempfile::Builder::new()
        .prefix("cass-reinclude-[literal]-")
        .tempdir()?;
    let (archive, source) = indexed_opencode_archive(home)?;
    let source_before = apply_shared_session_forget(&archive, &source, "opencode")?;
    assert_eq!(
        archive.forget_selected(&["--workspace-glob", "/work/production"], true)?["conversations_deleted"],
        1
    );
    let all = archive.forget_selected(&["--list"], false)?;
    assert_eq!(all["schema_version"], 1);
    assert_eq!(all["mode"], "list");
    assert_eq!(all["applied"], false);
    assert_eq!(all["exclusions_count"], 2);
    assert_eq!(all["legacy_sources_count"], 0);
    assert_eq!(
        all["exclusions"]
            .as_array()
            .ok_or("no exclusions array")?
            .len(),
        2
    );
    assert_eq!(all["legacy_sources"], json!([]));

    let logical_source = source.join("ses-forgotten");
    let logical_source = logical_source.to_str().ok_or("non-utf8 logical source")?;
    let selectors = [
        "--source-path",
        logical_source,
        "--source-id",
        "local",
        "--agent",
        "opencode",
        "--external-id",
        "ses-forgotten",
    ];
    let mut list = vec!["--list"];
    list.extend_from_slice(&selectors);
    let assets_before = derived_assets(&archive.data_dir)?;
    let selected = archive.forget_selected(&list, false)?;
    let sessions = selected["exclusions"]
        .as_array()
        .ok_or("no exclusions array")?;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["source_path"], logical_source);
    assert_eq!(sessions[0]["source_id"], "local");
    assert_eq!(sessions[0]["agent_slug"], "opencode");
    assert_eq!(sessions[0]["external_id"], "ses-forgotten");
    assert_eq!(sessions[0]["blocked_by_source_stamp"], false);
    assert!(sessions[0]["forgotten_at_ms"].is_i64());
    assert_eq!(
        selected["selector"],
        json!({
            "source_glob": null,
            "source_path": logical_source,
            "source_id": "local",
            "agent_slug": "opencode",
            "external_id": "ses-forgotten"
        })
    );
    assert_eq!(
        archive.forget_selected(&["--list", "--source-id", "remote-other"], false)?["exclusions"],
        json!([])
    );

    let mut reinclude = vec!["--reinclude"];
    reinclude.extend_from_slice(&selectors);
    let preview = archive.forget_selected(&reinclude, false)?;
    assert_eq!(preview["schema_version"], 1);
    assert_eq!(preview["mode"], "reinclude");
    assert_eq!(preview["applied"], false);
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["exclusions_matched"], 1);
    assert_eq!(preview["exclusions_removed"], 0);
    assert_eq!(preview["legacy_sources_removed"], 0);
    assert_eq!(preview["recommended_next_command"], "cass index");
    assert_eq!(derived_assets(&archive.data_dir)?, assets_before);
    assert_eq!(fs::read(&source)?, source_before);

    index_shared_with_raw_capture(&archive, &["--full"])?;
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    let original_captures = raw_source_manifest_ids(&archive.data_dir, &source)?;
    let applied = archive.forget_selected(&reinclude, true)?;
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["dry_run"], false);
    assert_eq!(applied["exclusions_matched"], 1);
    assert_eq!(applied["exclusions_removed"], 1);
    assert_eq!(applied["legacy_sources_removed"], 0);
    let remaining = archive.forget_selected(&["--list"], false)?;
    let remaining = remaining["exclusions"]
        .as_array()
        .ok_or("no exclusions array")?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["external_id"], "ses-kept");

    index_shared_with_raw_capture(&archive, &["--full"])?;
    assert!(!archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    assert_eq!(
        raw_source_manifest_ids(&archive.data_dir, &source)?,
        original_captures,
        "the remaining sibling exclusion must keep the shared raw container blocked"
    );
    assert_eq!(fs::read(&source)?, source_before);
    Ok(())
}

#[test]
fn reinclusion_recovers_unchanged_shared_session_with_incremental_index() -> TestResult {
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let (archive, source) = indexed_opencode_archive_with_sessions(
        TempDir::new()?,
        &[
            ("ses-forgotten", "/work/scratch/retired", FORGOTTEN_MARKER),
            ("ses-still-forgotten", "/work/scratch/other", SIBLING_MARKER),
            ("ses-kept", "/work/production", KEPT_MARKER),
        ],
    )?;
    let source_before = fs::read(&source)?;
    assert_eq!(
        archive.forget_selected(&["--workspace-glob", "/work/scratch/*"], true)?["conversations_deleted"],
        2
    );
    // Retain one canonical conversation, so an empty-archive fallback cannot
    // hide a stale connector cutoff. Record a successful suppressed-source pass.
    archive.index(&[])?;
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(archive.search_hit_paths(SIBLING_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    let logical_source = source.join("ses-forgotten");
    let selectors = [
        "--reinclude",
        "--source-path",
        logical_source.to_str().ok_or("non-UTF-8 fixture path")?,
        "--source-id",
        "local",
        "--agent",
        "opencode",
        "--external-id",
        "ses-forgotten",
    ];
    let db_path = archive.data_dir.join("agent_search.db");
    let database_before = fs::read(&db_path)?;
    let assets_before = derived_assets(&archive.data_dir)?;
    let preview = archive.forget_selected(&selectors, false)?;
    assert_eq!(preview["exclusions_matched"], 1);
    assert_eq!(preview["exclusions_removed"], 0);
    assert_eq!(preview["reindex_required"], false);
    assert_eq!(preview["conversations_restored"], 0);
    assert_eq!(fs::read(&db_path)?, database_before);
    assert_eq!(derived_assets(&archive.data_dir)?, assets_before);

    let applied = archive.forget_selected(&selectors, true)?;
    assert_eq!(applied["exclusions_removed"], 1);
    assert_eq!(applied["legacy_sources_removed"], 0);
    assert_eq!(applied["reindex_required"], true);
    assert_eq!(applied["conversations_restored"], 0);
    assert_eq!(
        applied["next_command_argv"],
        json!([
            "cass",
            "index",
            "--db",
            db_path,
            "--data-dir",
            archive.data_dir,
            "--json"
        ])
    );
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    archive.index(&[])?;
    assert!(!archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(archive.search_hit_paths(SIBLING_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    assert_eq!(fs::read(&source)?, source_before);
    let storage = FrankenStorage::open_readonly(&db_path)?;
    assert_eq!(storage.total_conversation_count()?, 2);
    assert_eq!(storage.forgotten_conversation_keys()?.len(), 1);
    storage.close_without_checkpoint()?;
    let no_op = archive.forget_selected(&selectors, true)?;
    assert_eq!(no_op["exclusions_removed"], 0);
    assert_eq!(no_op["source_observations_removed"], 0);
    assert_eq!(no_op["reindex_required"], false);
    assert_eq!(no_op["next_command_argv"], Value::Null);
    archive.index(&["--full"])?;
    assert!(archive.search_hit_paths(SIBLING_MARKER)?.is_empty());
    Ok(())
}

#[test]
fn reinclusion_recovers_unchanged_file_incrementally_and_honors_exclusions() -> TestResult {
    let (archive, source) = indexed_archive(&[])?;
    let source_path = source.to_str().ok_or("non-UTF-8 fixture path")?;
    let source_before = fs::read(&source)?;
    assert_eq!(
        archive.forget(source_path, true)?["conversations_deleted"],
        1
    );
    archive.index(&[])?;
    let selectors = ["--reinclude", "--source-path", source_path];
    let preview = archive.forget_selected(&selectors, false)?;
    assert_eq!(preview["legacy_sources_matched"], 1);
    assert_eq!(preview["legacy_sources_removed"], 0);
    let applied = archive.forget_selected(&selectors, true)?;
    assert_eq!(applied["legacy_sources_removed"], 1);
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());

    let mut excluded = archive.cmd();
    excluded.env("CASS_EXCLUDE_PATHS", &source);
    let output = archive.run_step(
        "reinclude respects active source exclusion",
        excluded,
        &["index", "--json", "--no-progress-events"],
    )?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    archive.index(&[])?;
    assert!(!archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    assert_eq!(fs::read(&source)?, source_before);
    Ok(())
}

#[test]
fn identity_reinclusion_refuses_an_overlapping_legacy_source_stamp() -> TestResult {
    use coding_agent_search::franken_sync::{compat::ConnectionExt, params};
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let (archive, source) = indexed_opencode_archive(TempDir::new()?)?;
    let source_before = apply_shared_session_forget(&archive, &source, "opencode")?;
    let logical_source = source.join("ses-forgotten");
    let logical_source = logical_source.to_str().ok_or("non-utf8 logical source")?;
    let storage = FrankenStorage::open(&archive.data_dir.join("agent_search.db"))?;
    storage.raw().execute_compat(
        "INSERT INTO forgotten_sources(source_path, size_bytes, mtime_ms, forgotten_at_ms)
         VALUES (?1, NULL, NULL, 1)",
        params![logical_source],
    )?;
    storage.close()?;

    let selectors = [
        "--reinclude",
        "--source-path",
        logical_source,
        "--external-id",
        "ses-forgotten",
    ];
    let preview = archive.forget_selected(&selectors, false)?;
    assert_eq!(preview["exclusions_matched"], 1);
    assert_eq!(preview["exclusions_removed"], 0);
    assert_eq!(preview["legacy_sources_matched"], 0);
    assert_eq!(preview["blocked_by_source_stamps"], json!([logical_source]));
    let before = archive.forget_selected(&["--list"], false)?;
    assert_eq!(before["exclusions"][0]["blocked_by_source_stamp"], true);
    let assets_before = derived_assets(&archive.data_dir)?;
    let mut args = vec!["forget", "--json", "--apply"];
    args.extend_from_slice(&selectors);
    let refused = archive.run_step(
        "identity release blocked by source stamp",
        archive.cmd(),
        &args,
    )?;
    assert_eq!(refused.status.code(), Some(5));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    let envelope: Value = serde_json::from_str(
        stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .ok_or("no exclusion refusal envelope on stderr")?,
    )?;
    assert_eq!(envelope["error"]["kind"], "forget-exclusions");
    let after = archive.forget_selected(&["--list"], false)?;
    assert_eq!(after["exclusions"], before["exclusions"]);
    assert_eq!(after["legacy_sources"], before["legacy_sources"]);
    assert_eq!(derived_assets(&archive.data_dir)?, assets_before);

    // A source-only request explicitly selects both exclusion mechanisms.
    let released =
        archive.forget_selected(&["--reinclude", "--source-path", logical_source], true)?;
    assert_eq!(released["exclusions_removed"], 1);
    assert_eq!(released["legacy_sources_removed"], 1);
    index_shared_with_raw_capture(&archive, &["--full"])?;
    assert!(!archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    assert_eq!(fs::read(&source)?, source_before);
    Ok(())
}

#[test]
fn exclusion_management_rejects_ambiguous_or_unsupported_selectors() -> TestResult {
    let home = TempDir::new()?;
    let data_dir = home.path().join("cass-data");
    let archive = Archive { home, data_dir };
    for args in [
        vec!["forget", "--list", "--apply", "--json"],
        vec!["forget", "--list", "--workspace-glob", "/work/*", "--json"],
        vec!["forget", "--list", "--older-than", "30d", "--json"],
        vec!["forget", "--reinclude", "--json"],
        vec![
            "forget",
            "--reinclude",
            "--workspace-glob",
            "/work/*",
            "--json",
        ],
        vec!["forget", "--reinclude", "--older-than", "30d", "--json"],
        vec![
            "forget",
            "--list",
            "--source-path",
            "/first.jsonl",
            "--source-path",
            "/second.jsonl",
            "--json",
        ],
        vec![
            "forget",
            "--reinclude",
            "--source-glob",
            "first*",
            "--source-glob",
            "second*",
            "--json",
        ],
        vec!["forget", "--source-id", "local", "--json"],
        vec!["forget", "--agent", "opencode", "--json"],
        vec!["forget", "--external-id", "session", "--json"],
        vec![
            "forget",
            "--list",
            "--source-path",
            "/transcript.jsonl",
            "--source-glob",
            "*",
            "--json",
        ],
    ] {
        let output = archive.run_step("reject invalid exclusion mode", archive.cmd(), &args)?;
        assert_eq!(
            output.status.code(),
            Some(2),
            "arguments must be rejected: {args:?}"
        );
    }
    Ok(())
}

fn insert_devin_message(
    conn: &coding_agent_search::franken_sync::Connection,
    session: &str,
    node: i64,
    parent: Option<i64>,
    marker: &str,
    timestamp_ms: i64,
) -> TestResult {
    use coding_agent_search::franken_sync::{compat::ConnectionExt, params};

    let timestamp = timestamp_ms / 1_000;
    conn.execute_compat(
        "INSERT INTO message_nodes (node_id, session_id, parent_node_id, chat_message, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            node,
            session,
            parent,
            json!({
                "message_id": format!("message-{node}"),
                "role": "user",
                "content": format!("remember {marker}"),
                "metadata": { "is_user_input": true }
            })
            .to_string(),
            timestamp
        ],
    )?;
    conn.execute_compat(
        "UPDATE sessions SET last_activity_at = ?1, main_chain_id = ?2 WHERE id = ?3",
        params![timestamp, node, session],
    )?;
    Ok(())
}

#[test]
fn forgotten_devin_session_stays_out_when_sibling_or_own_messages_change() -> TestResult {
    use coding_agent_search::franken_sync::{Connection, compat::ConnectionExt, params};

    let home = TempDir::new()?;
    let data_dir = home.path().join("cass-data");
    let source = home.path().join(".local/share/devin/cli/sessions.db");
    fs::create_dir_all(source.parent().ok_or("source has no parent")?)?;
    let conn = Connection::open(source.to_string_lossy().as_ref())?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE sessions (
            id TEXT PRIMARY KEY, title TEXT, working_directory TEXT,
            model TEXT, agent_mode TEXT, created_at INTEGER, last_activity_at INTEGER,
            main_chain_id INTEGER, hidden INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE message_nodes (
            node_id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, parent_node_id INTEGER,
            chat_message TEXT, created_at INTEGER
         );",
    )?;
    let timestamp_ms = chrono::Utc::now().timestamp_millis() - 86_400_000;
    for (session, workspace, node, marker) in [
        (
            "ses-forgotten",
            "/work/scratch/retired",
            1,
            FORGOTTEN_MARKER,
        ),
        ("ses-kept", "/work/production", 2, KEPT_MARKER),
    ] {
        conn.execute_compat(
            "INSERT INTO sessions
                 (id, title, working_directory, model, agent_mode, created_at, last_activity_at)
             VALUES (?1, ?1, ?2, 'swe-1', 'default', ?3, ?3)",
            params![session, workspace, timestamp_ms / 1_000],
        )?;
        insert_devin_message(&conn, session, node, None, marker, timestamp_ms)?;
    }
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(conn);

    let archive = Archive { home, data_dir };
    index_shared_with_raw_capture(&archive, &["--full"])?;
    let source_before = apply_shared_session_forget(&archive, &source, "devin")?;
    let original_captures = raw_source_manifest_ids(&archive.data_dir, &source)?;
    let conn = Connection::open(source.to_string_lossy().as_ref())?;
    insert_devin_message(
        &conn,
        "ses-kept",
        3,
        Some(2),
        LATE_MARKER,
        // Devin stores seconds. Clear the previous millisecond watermark
        // even when the commands run inside the same wall-clock second.
        chrono::Utc::now().timestamp_millis() + 2_000,
    )?;
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(conn);
    assert_ne!(
        fs::read(&source)?,
        source_before,
        "sibling must actually change the store"
    );
    assert_shared_forget_survives_rescans(&archive, &source, &original_captures)?;

    let conn = Connection::open(source.to_string_lossy().as_ref())?;
    insert_devin_message(
        &conn,
        "ses-forgotten",
        4,
        Some(1),
        FORGOTTEN_APPEND_MARKER,
        chrono::Utc::now().timestamp_millis() + 2_000,
    )?;
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(conn);
    assert_shared_forget_survives_rescans(&archive, &source, &original_captures)?;
    assert_shared_session_tombstone(&archive, &source, "devin")?;
    Ok(())
}

#[test]
fn workspace_exclusion_advances_scan_and_removal_revisits_unchanged_source() -> TestResult {
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let home = TempDir::new()?;
    let data_dir = home.path().join("cass-data");
    let archive = Archive { home, data_dir };
    let source = write_workspace_rollout(
        &archive,
        "excluded-workspace",
        FORGOTTEN_MARKER,
        "/work/scratch/retired",
        chrono::Utc::now() - chrono::Duration::days(180),
    )?;
    // A finished rollout. Since stable-prefix admission (f9d7a0a80), one
    // written within the active-session recent-write window (120 s by
    // default) keeps its trailing record pending, which leaves the scan
    // incomplete and rightly withholds the watermark this test checks.
    fs::File::open(&source)?
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7_200))?;
    let source_before = fs::read(&source)?;
    let mut previous_scan = None;
    for (iteration, extra) in [&["--full"][..], &[][..]].into_iter().enumerate() {
        let mut cmd = archive.cmd();
        cmd.env("CASS_EXCLUDE_WORKSPACES", "/work/scratch/*");
        let mut args = vec!["index", "--json", "--no-progress-events"];
        args.extend_from_slice(extra);
        let output = archive.run_step("index with workspace exclusion", cmd, &args)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout)?;
        if iteration > 0 {
            assert_eq!(report["indexing_stats"]["total_conversations"], 0);
        }
        let storage = FrankenStorage::open_readonly(&archive.data_dir.join("agent_search.db"))?;
        assert_eq!(storage.total_conversation_count()?, 0);
        let states = storage.connector_scan_states(&["codex"])?;
        let scan = states["codex"]
            .last_scan_ts
            .ok_or("excluded source withheld scan watermark")?;
        if let Some(previous) = previous_scan {
            assert!(scan >= previous, "scan watermark moved backwards");
        }
        previous_scan = Some(scan);
        assert!(!storage.source_ingest_ledger_entries()?.is_empty());
        storage.close_without_checkpoint()?;
    }

    // No source mutation: clearing the policy itself must invalidate the
    // saved completion and make the previously excluded session searchable.
    assert_eq!(fs::read(&source)?, source_before);
    archive.index(&[])?;
    assert!(!archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    Ok(())
}

/// Every file under the data dir except the canonical database family, by
/// relative path: the derived assets a dry run must leave byte-identical.
fn derived_assets(data_dir: &Path) -> TestResult<BTreeMap<PathBuf, Vec<u8>>> {
    let mut files = BTreeMap::new();
    for entry in WalkDir::new(data_dir) {
        let entry = entry?;
        if !entry.file_type().is_file() || entry.file_name().to_string_lossy().contains(".db") {
            continue;
        }
        files.insert(
            entry.path().strip_prefix(data_dir)?.to_path_buf(),
            fs::read(entry.path())?,
        );
    }
    Ok(files)
}

/// The published lexical and vector generations, excluding maintenance logs
/// that may legitimately record an applied no-op.
fn published_search_assets(data_dir: &Path) -> TestResult<BTreeMap<PathBuf, Vec<u8>>> {
    Ok(derived_assets(data_dir)?
        .into_iter()
        .filter(|(path, _)| path.starts_with("index") || path.starts_with("vector_index"))
        .collect())
}

fn lexical_publish_backups(data_dir: &Path) -> TestResult<BTreeSet<PathBuf>> {
    let root = data_dir.join("index/.lexical-publish-backups");
    let mut backups = BTreeSet::new();
    if root.is_dir() {
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                backups.insert(entry.path());
            }
        }
    }
    Ok(backups)
}

/// Include complete exclusion records and rollups (including timestamps), so
/// equality proves that a no-op did not rewrite durable or derived SQL state.
fn forget_state(archive: &Archive) -> TestResult<BTreeMap<String, Vec<String>>> {
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let storage = FrankenStorage::open_readonly(&archive.data_dir.join("agent_search.db"))?;
    let mut snapshot = BTreeMap::new();
    for table in [
        "conversations",
        "messages",
        "forgotten_sources",
        "forgotten_conversations",
        "daily_stats",
        "token_daily_stats",
        "message_metrics",
        "usage_daily",
        "usage_hourly",
        "usage_models_daily",
    ] {
        let mut rows: Vec<_> = storage
            .raw()
            .query(&format!("SELECT * FROM {table}"))?
            .into_iter()
            .map(|row| format!("{:?}", row.values()))
            .collect();
        rows.sort();
        snapshot.insert(table.to_string(), rows);
    }
    let mut meta: Vec<_> = storage
        .raw()
        .query(
            "SELECT key, value FROM meta WHERE key LIKE 'last_embedded_message_id%'
             OR key = 'forget_derived_rebuild_pending'",
        )?
        .into_iter()
        .map(|row| format!("{:?}", row.values()))
        .collect();
    meta.sort();
    snapshot.insert("meta".to_string(), meta);
    Ok(snapshot)
}

fn assert_archive_counts(archive: &Archive, conversations: usize, messages: usize) -> TestResult {
    use coding_agent_search::franken_sync::compat::RowExt;
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let storage = FrankenStorage::open_readonly(&archive.data_dir.join("agent_search.db"))?;
    assert_eq!(storage.total_conversation_count()?, conversations);
    assert_eq!(storage.total_message_count()?, messages);
    for sql in [
        "SELECT COALESCE(SUM(message_count), 0) FROM daily_stats WHERE agent_slug = 'all' AND source_id = 'all'",
        "SELECT COALESCE(SUM(message_count), 0) FROM usage_daily",
        "SELECT COALESCE(SUM(message_count), 0) FROM usage_hourly",
        "SELECT COALESCE(SUM(message_count), 0) FROM usage_models_daily",
        "SELECT COUNT(*) FROM message_metrics",
    ] {
        let rows = storage.raw().query(sql)?;
        assert_eq!(rows[0].get_typed::<i64>(0)?, messages as i64, "{sql}");
    }
    Ok(())
}

#[test]
fn batch_forget_unions_exact_and_overlapping_selectors_once_across_all_surfaces() -> TestResult {
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let home = TempDir::new()?;
    let data_dir = home.path().join("cass-data");
    fs::create_dir_all(&data_dir)?;
    let codex_home = home.path().join(".codex");
    let first = write_codex_rollout(&codex_home, FORGOTTEN_SESSION, FORGOTTEN_MARKER)?;
    let second = write_codex_rollout(&codex_home, "forget-c", SIBLING_MARKER)?;
    write_codex_rollout(&codex_home, "keep-b", KEPT_MARKER)?;
    let archive = Archive { home, data_dir };
    archive.index(&["--full", "--semantic", "--embedder", "hash"])?;
    // Routine indexing defers analytics. Populate the derived surfaces through
    // their public repair command before testing the batch's erasure behavior.
    let rebuilt = archive.succeed(
        "prepare analytics before the selector-union probe",
        &["analytics", "rebuild", "--track", "a", "--json"],
    )?;
    let rebuilt: Value = serde_json::from_slice(&rebuilt.stdout)?;
    assert_eq!(rebuilt["data"]["track_a"]["message_metrics_rows"], 6);
    assert_archive_counts(&archive, 3, 6)?;
    let first_str = first.to_str().ok_or("non-utf8 fixture path")?;
    let second_str = second.to_str().ok_or("non-utf8 fixture path")?;
    let selectors = [
        "--source-path",
        first_str,
        "--source-path",
        first_str,
        "--source-path",
        second_str,
        "--source-glob",
        "**/rollout-*-forget-*.jsonl",
        "--source-glob",
        first_str,
    ];
    let sources = [(first_str, FORGOTTEN_MARKER), (second_str, SIBLING_MARKER)];
    let originals = [fs::read(&first)?, fs::read(&second)?];
    let mut kept_before = BTreeMap::new();
    for (surface, args) in SURFACES {
        for (path, marker) in sources {
            assert!(
                archive
                    .search_hits(marker, args)?
                    .iter()
                    .any(|(hit, _)| hit == path),
                "{surface}: selected fixture missing before forget"
            );
        }
        let kept: BTreeSet<_> = archive
            .search_hits(KEPT_MARKER, args)?
            .into_iter()
            .filter(|(path, _)| path != first_str && path != second_str)
            .collect();
        assert!(!kept.is_empty(), "{surface}: unrelated fixture missing");
        kept_before.insert(*surface, kept);
    }
    let assets_before = derived_assets(&archive.data_dir)?;
    let state_before = forget_state(&archive)?;
    let preview = archive.forget_selected(&selectors, false)?;
    assert_eq!(preview["conversations_matched"], 2);
    assert_eq!(preview["messages_matched"], 4);
    assert_eq!(preview["conversations_deleted"], 0);
    assert_eq!(preview["derived_rebuilt"], false);
    assert_eq!(derived_assets(&archive.data_dir)?, assets_before);
    assert_eq!(forget_state(&archive)?, state_before);

    let backups_before = lexical_publish_backups(&archive.data_dir)?;
    let mut batch = archive.cmd();
    // Retaining all generations makes each real publish independently
    // countable, rather than trusting only the command's report flag.
    batch.env("CASS_LEXICAL_PUBLISH_BACKUP_RETENTION", "64");
    let mut args = vec!["forget", "--apply", "--json"];
    args.extend_from_slice(&selectors);
    let output = archive.run_step("one derived rebuild for the selector union", batch, &args)?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let applied: Value = serde_json::from_slice(&output.stdout)?;
    let backups_after = lexical_publish_backups(&archive.data_dir)?;
    assert!(backups_before.is_subset(&backups_after));
    assert_eq!(
        backups_after.difference(&backups_before).count(),
        1,
        "the whole batch must publish exactly one replacement lexical generation"
    );
    assert_eq!(applied["conversations_matched"], 2);
    assert_eq!(applied["conversations_deleted"], 2);
    assert_eq!(applied["messages_matched"], 4);
    assert_eq!(applied["derived_rebuilt"], true);
    assert_eq!(applied["delete_batches_committed"], 1);
    assert_eq!(applied["max_delete_batch_conversations"], 2);
    assert_eq!(applied["fallback_fts"]["status"], "rebuilt");
    assert_eq!(applied["rebuild_profile"]["name"], "bounded");
    assert_archive_counts(&archive, 1, 2)?;
    for (surface, args) in SURFACES {
        for (path, marker) in sources {
            match archive.search_hits_or_unavailable(marker, args)? {
                Some(hits) => assert!(
                    hits.iter()
                        .all(|(hit, text)| hit != path && !text.contains(marker)),
                    "{surface}: forgotten content survived the batch"
                ),
                None => assert!(surface.starts_with("semantic")),
            }
        }
        if !surface.starts_with("semantic") {
            assert_eq!(
                archive
                    .search_hits(KEPT_MARKER, args)?
                    .into_iter()
                    .collect::<BTreeSet<_>>(),
                kept_before[surface],
                "{surface}: unrelated hits changed"
            );
        }
    }
    for (marker, session) in [
        (FORGOTTEN_MARKER, FORGOTTEN_SESSION),
        (SIBLING_MARKER, "forget-c"),
    ] {
        assert!(
            !archive.pack(marker)?.contains(session),
            "pack retained {session}"
        );
    }
    let storage = FrankenStorage::open_readonly(&archive.data_dir.join("agent_search.db"))?;
    let stamps = storage.forgotten_source_stamps()?;
    assert_eq!(
        stamps.len(),
        2,
        "overlapping selectors must not duplicate exclusions"
    );
    assert!(stamps.contains_key(first_str));
    assert!(stamps.contains_key(second_str));
    assert!(!storage.forget_derived_rebuild_pending()?);
    drop(storage);
    assert_eq!(fs::read(&first)?, originals[0]);
    assert_eq!(fs::read(&second)?, originals[1]);

    archive.index(&["--full", "--semantic", "--embedder", "hash"])?;
    assert_archive_counts(&archive, 1, 2)?;
    assert!(archive.semantic_status_is_current()?);
    for (surface, args) in SURFACES {
        for (path, marker) in sources {
            assert!(
                archive
                    .search_hits(marker, args)?
                    .iter()
                    .all(|(hit, text)| hit != path && !text.contains(marker)),
                "{surface}: a full rescan resurrected forgotten content"
            );
        }
        assert_eq!(
            archive
                .search_hits(KEPT_MARKER, args)?
                .into_iter()
                .collect::<BTreeSet<_>>(),
            kept_before[surface],
            "{surface}: unrelated hits changed after semantic catch-up"
        );
    }
    Ok(())
}

#[test]
fn a_zero_match_batch_leaves_exclusions_analytics_and_published_assets_unchanged() -> TestResult {
    let (archive, forgotten) = indexed_archive(&["--semantic", "--embedder", "hash"])?;
    let source = forgotten.to_str().ok_or("non-utf8 fixture path")?;
    archive.forget_selected(&["--source-path", source], true)?;
    archive.index(&["--semantic", "--embedder", "hash"])?;
    let missing = archive.home.path().join("never-created.jsonl");
    let missing = missing.to_str().ok_or("non-utf8 missing source path")?;
    assert!(archive.semantic_status_is_current()?);
    let before = forget_state(&archive)?;
    assert!(
        !before["forgotten_sources"].is_empty(),
        "no-op must preserve an existing tombstone"
    );
    let assets = published_search_assets(&archive.data_dir)?;
    assert!(!assets.is_empty());
    let mut no_rebuild = archive.cmd();
    no_rebuild.env("CASS_TEST_FORGET_LEXICAL_REBUILD_FAILURE", "1");
    let output = archive.run_step(
        "no-match batch with rebuild failpoint",
        no_rebuild,
        &[
            "forget",
            "--source-path",
            source,
            "--source-path",
            source,
            "--source-path",
            missing,
            "--source-glob",
            "**/never-indexed-*.jsonl",
            "--apply",
            "--json",
        ],
    )?;
    assert!(
        output.status.success(),
        "a true no-op attempted lexical rebuilding: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report["conversations_matched"], 0);
    assert_eq!(report["conversations_deleted"], 0);
    assert_eq!(report["derived_rebuilt"], false);
    assert_eq!(forget_state(&archive)?, before);
    assert_eq!(published_search_assets(&archive.data_dir)?, assets);
    assert!(archive.semantic_status_is_current()?);
    for (_, args) in SURFACES {
        assert!(!archive.search_hits(KEPT_MARKER, args)?.is_empty());
    }
    Ok(())
}

#[test]
fn an_invalid_later_batch_selector_cannot_partially_forget() -> TestResult {
    let (archive, forgotten) = indexed_archive(&[])?;
    let source = forgotten.to_str().ok_or("non-utf8 fixture path")?;
    let before = forget_state(&archive)?;
    let assets = published_search_assets(&archive.data_dir)?;
    for invalid in [["--source-glob", "["], ["--source-path", "   "]] {
        let output = archive.run_step(
            "invalid later batch selector",
            archive.cmd(),
            &[
                "forget",
                "--source-path",
                source,
                invalid[0],
                invalid[1],
                "--apply",
                "--json",
            ],
        )?;
        assert_eq!(
            output.status.code(),
            Some(2),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(forget_state(&archive)?, before);
        assert_eq!(published_search_assets(&archive.data_dir)?, assets);
        assert!(!archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    }
    // Exact paths must not silently trim to a different stored filename.
    let with_space = format!("{source} ");
    assert_eq!(
        archive.forget_selected(&["--source-path", &with_space], false)?["conversations_matched"],
        0
    );
    Ok(())
}

#[test]
fn forget_retires_oversized_fts_and_retries_without_recreating_it() -> TestResult {
    use coding_agent_search::franken_sync::compat::RowExt;
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let (archive, forgotten) = indexed_archive(&[])?;
    let database = archive.data_dir.join("agent_search.db");
    let source = forgotten.to_str().ok_or("non-utf8 fixture path")?;
    // Seed a real populated shadow, then lower the production viability
    // threshold only in the child. The unpatched forget recreates this shadow
    // regardless of that threshold, reproducing #565 without a 65 GiB fixture.
    let storage = FrankenStorage::open(&database)?;
    storage.rebuild_fts()?;
    assert_eq!(
        storage
            .raw()
            .query("SELECT COUNT(*) FROM fts_messages_docsize")?[0]
            .get_typed::<i64>(0)?,
        4,
        "negative control: the optional shadow must contain the complete fixture"
    );
    storage.close_without_checkpoint()?;
    let fts_snapshot = || -> TestResult<BTreeMap<String, Vec<String>>> {
        let storage = FrankenStorage::open_readonly(&database)?;
        let mut snapshot = BTreeMap::new();
        for table in [
            "fts_messages_data",
            "fts_messages_docsize",
            "fts_messages_idx",
            "fts_messages_config",
        ] {
            let mut rows: Vec<_> = storage
                .raw()
                .query(&format!("SELECT * FROM {table}"))?
                .into_iter()
                .map(|row| format!("{:?}", row.values()))
                .collect();
            rows.sort();
            snapshot.insert(table.to_string(), rows);
        }
        storage.close_without_checkpoint()?;
        Ok(snapshot)
    };
    let before = fts_snapshot()?;
    for (label, args) in [
        (
            "bounded forget preview must not retire FTS",
            vec!["forget", "--source-path", source, "--json"],
        ),
        (
            "bounded no-match apply must not retire FTS",
            vec![
                "forget",
                "--source-path",
                "/absent/never-indexed.jsonl",
                "--apply",
                "--json",
            ],
        ),
    ] {
        let mut command = archive.cmd();
        command.env("CASS_FTS_SHADOW_MAX_MESSAGES", "1");
        let output = archive.run_step(label, command, &args)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(report["derived_rebuilt"], false);
        assert!(report["fallback_fts"].is_null());
        assert!(report["rebuild_profile"].is_null());
        assert_eq!(fts_snapshot()?, before, "{label}");
    }

    let mut failing = archive.cmd();
    failing
        .env("CASS_FTS_SHADOW_MAX_MESSAGES", "1")
        .env("CASS_TEST_FORGET_LEXICAL_REBUILD_FAILURE", "1");
    let args = ["forget", "--source-path", source, "--apply", "--json"];
    let output = archive.run_step(
        "bounded forget interrupted before lexical publication",
        failing,
        &args,
    )?;
    assert_eq!(output.status.code(), Some(5));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let error: Value =
        serde_json::from_str(stderr.lines().last().ok_or("missing error envelope")?)?;
    assert_eq!(error["error"]["kind"], "lexical-rebuild");
    for phase in [
        "fallback-fts-preflight",
        "canonical-delete",
        "fallback-fts",
        "analytics",
        "daily-stats",
        "token-daily-stats",
        "lexical-index",
    ] {
        assert!(
            stderr.contains(&format!("forget: {phase}")),
            "missing phase {phase}: {stderr}"
        );
    }
    let storage = FrankenStorage::open_readonly(&database)?;
    assert_eq!(storage.total_conversation_count()?, 1);
    assert!(storage.forget_derived_rebuild_pending()?);
    assert!(storage.raw().query("SELECT name FROM sqlite_master WHERE name = 'fts_messages' OR name LIKE 'fts_messages_%'")?.is_empty());
    assert_eq!(
        storage
            .raw()
            .query("SELECT value FROM meta WHERE key = 'fts_shadow_not_viable'")?
            .len(),
        1
    );
    storage.close_without_checkpoint()?;

    // A zero-match retry must finish the derived repair with the same bound.
    let mut retry = archive.cmd();
    retry.env("CASS_FTS_SHADOW_MAX_MESSAGES", "1");
    let output = archive.run_step(
        "finish bounded forget after all matches were deleted",
        retry,
        &args,
    )?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report["conversations_deleted"], 0);
    assert_eq!(report["derived_rebuilt"], true);
    assert_eq!(report["fallback_fts"]["status"], "retired");
    assert_eq!(report["fallback_fts"]["corpus_messages"], 2);
    assert_eq!(report["fallback_fts"]["bound_messages"], 1);
    assert_eq!(report["rebuild_profile"]["name"], "bounded");
    let storage = FrankenStorage::open_readonly(&database)?;
    assert!(!storage.forget_derived_rebuild_pending()?);
    assert!(
        storage
            .raw()
            .query("SELECT name FROM sqlite_master WHERE name = 'fts_messages'")?
            .is_empty()
    );
    storage.close_without_checkpoint()?;
    assert_archive_counts(&archive, 1, 2)?;
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    assert!(forgotten.is_file(), "source transcripts are retained");
    Ok(())
}

#[test]
fn forget_retry_upgrades_a_legacy_sql_only_repair_marker() -> TestResult {
    use coding_agent_search::search::privacy;
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let (archive, _) = indexed_archive(&[])?;
    let database = archive.data_dir.join("agent_search.db");
    let storage = FrankenStorage::open(&database)?;
    storage.raw().execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES('forget_derived_rebuild_pending', '1')",
    )?;
    storage.close_without_checkpoint()?;
    assert!(!privacy::state_path_for_database(&database).exists());
    let report =
        archive.forget_selected(&["--source-path", "/absent/legacy-forget.jsonl"], true)?;
    assert_eq!(report["conversations_deleted"], 0);
    assert_eq!(report["derived_rebuilt"], true);
    assert_eq!(report["rebuild_profile"]["name"], "bounded");
    let storage = FrankenStorage::open_readonly(&database)?;
    assert!(!storage.forget_derived_rebuild_pending()?);
    storage.close_without_checkpoint()?;
    assert!(!privacy::repair_pending(&database)?);
    assert_archive_counts(&archive, 2, 4)?;
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    Ok(())
}

#[test]
fn forget_apply_removes_forgotten_text_from_lexical_search() -> TestResult {
    let (archive, forgotten) = indexed_archive(&[])?;
    let forgotten_str = forgotten.to_str().ok_or("non-utf8 fixture path")?;

    // Negative control: the marker is searchable before forget, so an empty
    // result afterwards is caused by forget and not by a broken fixture.
    let before = archive.search_hit_paths(FORGOTTEN_MARKER)?;
    if !before.iter().any(|path| path == forgotten_str) {
        return Err(format!("fixture not indexed; hits before forget: {before:?}").into());
    }

    // A dry run changes nothing: the canonical rows still match and every
    // derived asset is byte-identical.
    let assets_before = derived_assets(&archive.data_dir)?;
    let dry_run = archive.forget(forgotten_str, false)?;
    if dry_run["conversations_matched"] != 1 || dry_run["conversations_deleted"] != 0 {
        return Err(format!("unexpected dry-run report: {dry_run}").into());
    }
    let assets_after = derived_assets(&archive.data_dir)?;
    if assets_before != assets_after {
        let changed: Vec<_> = assets_before
            .keys()
            .chain(assets_after.keys())
            .filter(|path| assets_before.get(*path) != assets_after.get(*path))
            .collect();
        return Err(format!("a forget dry run changed derived assets: {changed:?}").into());
    }
    if archive.forget(forgotten_str, false)?["conversations_matched"] != 1 {
        return Err("a forget dry run deleted canonical rows".into());
    }
    if archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty() {
        return Err("a forget dry run must not change search results".into());
    }

    let report = archive.forget(forgotten_str, true)?;
    if report["conversations_deleted"] != 1 {
        return Err(format!("expected one deleted conversation: {report}").into());
    }

    let after = archive.search_hit_paths(FORGOTTEN_MARKER)?;
    if !after.is_empty() {
        return Err(format!("forgotten text is still searchable: {after:?}").into());
    }
    let kept = archive.search_hit_paths(KEPT_MARKER)?;
    if kept.is_empty() {
        return Err("forget removed an unrelated conversation from search".into());
    }

    // Forget removes indexed copies. The raw mirror keeps its verbatim
    // capture of the source; the README forget row's recipe removes it: move
    // the source away (a rescan captures an existing source again), then
    // prune its captures. A later index run must not bring it back.
    if !raw_mirror_holds(&archive.data_dir, FORGOTTEN_MARKER)? {
        return Err("the raw mirror never captured the forgotten source".into());
    }
    fs::rename(&forgotten, archive.home.path().join("moved-away.jsonl"))?;
    archive.succeed(
        "mirror prune",
        &[
            "mirror",
            "prune",
            "--older-than",
            "0s",
            "--safety-hold-down",
            "0s",
            "--source-path",
            forgotten_str,
            "--apply",
            "--json",
        ],
    )?;
    archive.index(&[])?;
    if raw_mirror_holds(&archive.data_dir, FORGOTTEN_MARKER)? {
        return Err("the raw mirror still holds the forgotten source after the prune".into());
    }
    if !raw_mirror_holds(&archive.data_dir, KEPT_MARKER)? {
        return Err("a source-path mirror prune removed an unrelated capture".into());
    }
    Ok(())
}

/// Whether any raw-mirror file under `data_dir` contains `marker`.
fn raw_mirror_holds(data_dir: &Path, marker: &str) -> TestResult<bool> {
    let root = data_dir.join("raw-mirror");
    if !root.exists() {
        return Ok(false);
    }
    for entry in WalkDir::new(root) {
        let entry = entry?;
        if entry.file_type().is_file()
            && fs::read(entry.path())?
                .windows(marker.len())
                .any(|window| window == marker.as_bytes())
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[test]
fn forget_apply_removes_forgotten_conversations_from_every_search_surface() -> TestResult {
    let (archive, forgotten) = indexed_archive(&["--semantic", "--embedder", "hash"])?;
    let forgotten_str = forgotten.to_str().ok_or("non-utf8 fixture path")?;
    assert_forget_clears_every_search_surface(
        &archive,
        &forgotten,
        &["--source-glob", forgotten_str],
    )
}

#[test]
fn workspace_and_age_forget_remove_conversations_from_every_search_surface() -> TestResult {
    for selectors in [
        ["--workspace-glob", "/work/scratch/*"],
        ["--older-than", "90d"],
    ] {
        let home = TempDir::new()?;
        let data_dir = home.path().join("cass-data");
        fs::create_dir_all(&data_dir)?;
        let archive = Archive { home, data_dir };
        let now = chrono::Utc::now();
        let forgotten = write_workspace_rollout(
            &archive,
            FORGOTTEN_SESSION,
            FORGOTTEN_MARKER,
            "/work/scratch/retired",
            now - chrono::Duration::days(180),
        )?;
        write_workspace_rollout(&archive, "keep-b", KEPT_MARKER, "/work/production", now)?;
        archive.index(&["--full", "--semantic", "--embedder", "hash"])?;
        assert_forget_clears_every_search_surface(&archive, &forgotten, &selectors)?;
    }
    Ok(())
}

fn assert_forget_clears_every_search_surface(
    archive: &Archive,
    forgotten: &Path,
    selectors: &[&str],
) -> TestResult {
    let forgotten_str = forgotten.to_str().ok_or("non-utf8 fixture path")?;

    // Negative controls: every surface returns the conversation before forget.
    for (surface, args) in SURFACES {
        let hits = archive.search_hits(FORGOTTEN_MARKER, args)?;
        if !hits.iter().any(|(path, _)| path == forgotten_str) {
            return Err(format!("{surface}: fixture not found before forget: {hits:?}").into());
        }
    }
    if !archive.pack(FORGOTTEN_MARKER)?.contains(FORGOTTEN_SESSION) {
        return Err("pack: fixture not found before forget".into());
    }

    let source_before = fs::read(forgotten)?;
    let assets_before = derived_assets(&archive.data_dir)?;
    let preview = archive.forget_selected(selectors, false)?;
    assert_eq!(preview["conversations_matched"], 1);
    assert_eq!(preview["conversations_deleted"], 0);
    assert_eq!(preview["dry_run"], true);
    assert_eq!(fs::read(forgotten)?, source_before);
    assert_eq!(derived_assets(&archive.data_dir)?, assets_before);

    let report = archive.forget_selected(selectors, true)?;
    if report["conversations_deleted"] != 1 {
        return Err(format!("expected one deleted conversation: {report}").into());
    }
    assert_eq!(
        fs::read(forgotten)?,
        source_before,
        "forget rewrote the source transcript"
    );

    // The semantic assets predate the deletion, so explicit semantic search
    // fails closed (exit 15) until the semantic catch-up below; every surface
    // that answers must answer without the forgotten conversation.
    let assert_forgotten_absent = |surface: &str, hits: &[(String, String)]| -> TestResult {
        match hits
            .iter()
            .find(|(path, content)| path == forgotten_str || content.contains(FORGOTTEN_MARKER))
        {
            Some(hit) => Err(format!("{surface}: forgotten conversation returned: {hit:?}").into()),
            None => Ok(()),
        }
    };
    for (surface, args) in SURFACES {
        match archive.search_hits_or_unavailable(FORGOTTEN_MARKER, args)? {
            Some(hits) => assert_forgotten_absent(surface, &hits)?,
            None if surface.starts_with("semantic") => {}
            None => return Err(format!("{surface}: unavailable after forget").into()),
        }
    }
    for surface_args in [LEXICAL, &["--mode", "hybrid", "--model", "hash"][..]] {
        if archive.search_hits(KEPT_MARKER, surface_args)?.is_empty() {
            return Err(
                format!("{surface_args:?}: forget removed the unrelated conversation").into(),
            );
        }
    }
    if archive.pack(FORGOTTEN_MARKER)?.contains(FORGOTTEN_SESSION) {
        return Err("pack still carries the forgotten conversation".into());
    }
    if archive.semantic_status_is_current()? {
        return Err("status calls the pre-forget semantic assets current".into());
    }

    // 2l1b0.78: the command the semantic error names restores every surface,
    // still without the forgotten conversation. Before the fix it took the
    // watermark skip and left semantic search unavailable forever.
    archive.index(&["--semantic", "--embedder", "hash"])?;
    for (surface, args) in SURFACES {
        assert_forgotten_absent(surface, &archive.search_hits(FORGOTTEN_MARKER, args)?)?;
        if archive.search_hits(KEPT_MARKER, args)?.is_empty() {
            return Err(format!("{surface}: the catch-up lost the unrelated conversation").into());
        }
    }
    if !archive.semantic_status_is_current()? {
        return Err("status still reports stale semantic assets after the catch-up".into());
    }

    // A conversation ingested after the forget is found on every surface, and
    // the rescan it triggers neither re-ingests the forgotten source (2l1b0.50
    // tombstones) nor lets its messages, which may reuse the freed top ids,
    // hide behind a surviving semantic watermark (2l1b0.78).
    let codex_home = archive.home.path().join(".codex");
    let late = write_codex_rollout(&codex_home, "late-c", LATE_MARKER)?;
    let late_str = late.to_str().ok_or("non-utf8 fixture path")?;
    archive.index(&["--semantic", "--embedder", "hash"])?;
    for (surface, args) in SURFACES {
        let hits = archive.search_hits(LATE_MARKER, args)?;
        if !hits.iter().any(|(path, _)| path == late_str) {
            return Err(
                format!("{surface}: a post-forget conversation is missing: {hits:?}").into(),
            );
        }
        assert_forgotten_absent(surface, &hits)?;
        assert_forgotten_absent(surface, &archive.search_hits(FORGOTTEN_MARKER, args)?)?;
    }
    Ok(())
}

#[test]
fn a_failed_lexical_purge_is_a_typed_error_and_the_next_index_completes_it() -> TestResult {
    use coding_agent_search::franken_sync::compat::RowExt;
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let (archive, forgotten) = indexed_archive(&[])?;
    let forgotten_str = forgotten.to_str().ok_or("non-utf8 fixture path")?;

    let mut failing = archive.cmd();
    failing.env("CASS_TEST_FORGET_LEXICAL_REBUILD_FAILURE", "1");
    let output = archive.run_step(
        "forget --apply (injected lexical failure)",
        failing,
        &[
            "forget",
            "--source-glob",
            forgotten_str,
            "--apply",
            "--json",
        ],
    )?;
    if output.status.code() != Some(5) {
        return Err(format!("a failed purge must exit 5, got {:?}", output.status.code()).into());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let envelope: Value = serde_json::from_str(
        stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .ok_or("no error envelope on stderr")?,
    )?;
    if envelope["error"]["kind"] != "lexical-rebuild" {
        return Err(format!("expected kind lexical-rebuild: {envelope}").into());
    }

    // The canonical deletion stands.
    if archive.forget(forgotten_str, false)?["conversations_matched"] != 0 {
        return Err("the canonical rows must stay deleted after a failed purge".into());
    }

    // Simulate interruption during a bounded derived reset, as well as the
    // stale lexical generation. Ordinary incremental indexing defers these
    // tables, so reader admission must depend on the complete forget repair.
    let database = archive.data_dir.join("agent_search.db");
    let storage = FrankenStorage::open(&database)?;
    assert!(storage.forget_derived_rebuild_pending()?);
    let mut derived_counts = BTreeMap::new();
    for table in [
        "message_metrics",
        "token_usage",
        "daily_stats",
        "token_daily_stats",
    ] {
        let count = storage
            .raw()
            .query(&format!("SELECT COUNT(*) FROM {table}"))?[0]
            .get_typed::<i64>(0)?;
        derived_counts.insert(table, count);
        storage.raw().execute(&format!("DELETE FROM {table}"))?;
    }
    assert!(derived_counts["message_metrics"] > 0);
    assert!(derived_counts["daily_stats"] > 0);
    storage.close_without_checkpoint()?;

    // A plain incremental index repairs already committed deletions before
    // its ordinary startup paths, including the durable reader fence.
    archive.index(&[])?;
    let repaired = FrankenStorage::open_readonly(&database)?;
    assert!(!repaired.forget_derived_rebuild_pending()?);
    for (table, count) in derived_counts {
        assert_eq!(
            repaired
                .raw()
                .query(&format!("SELECT COUNT(*) FROM {table}"))?[0]
                .get_typed::<i64>(0)?,
            count,
            "index recovery must completely rebuild {table}"
        );
    }
    repaired.close_without_checkpoint()?;
    let after = archive.search_hit_paths(FORGOTTEN_MARKER)?;
    if !after.is_empty() {
        return Err(format!("the next index left the forgotten text searchable: {after:?}").into());
    }
    if archive.search_hit_paths(KEPT_MARKER)?.is_empty() {
        return Err("the repairing index lost the unrelated conversation".into());
    }
    let status = archive.succeed("status", &["status", "--json"])?;
    let status: Value = serde_json::from_slice(&status.stdout)?;
    if status["index"]["stale"] != false {
        return Err(format!(
            "lexical index still stale after the repair: {}",
            status["index"]
        )
        .into());
    }
    Ok(())
}

#[test]
fn a_failed_lexical_purge_is_repaired_by_retrying_the_same_forget() -> TestResult {
    use coding_agent_search::search::privacy::PrivacyError;
    use coding_agent_search::search::query::{
        FieldMask, SearchClient, SearchClientOptions, SearchFilters,
    };
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let (archive, forgotten) = indexed_archive(&[])?;
    let second = write_codex_rollout(
        &archive.home.path().join(".codex"),
        "forget-c",
        SIBLING_MARKER,
    )?;
    archive.index(&[])?;
    let forgotten_str = forgotten.to_str().ok_or("non-utf8 fixture path")?;
    let second_str = second.to_str().ok_or("non-utf8 fixture path")?;
    let original = fs::read(&forgotten)?;
    let second_original = fs::read(&second)?;
    let selectors = [
        "--source-path",
        forgotten_str,
        "--source-path",
        second_str,
        "--source-glob",
        forgotten_str,
        "--source-path",
        second_str,
    ];
    assert!(
        archive
            .search_hit_paths(FORGOTTEN_MARKER)?
            .iter()
            .any(|path| path == forgotten_str),
        "negative control: the forgotten session must be searchable"
    );
    assert!(!archive.search_hit_paths(SIBLING_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());

    let index_path = coding_agent_search::search::tantivy::index_dir(&archive.data_dir)?;
    let database = archive.data_dir.join("agent_search.db");
    let mut readers = Vec::new();
    for reload in [false, true] {
        for with_database in [false, true] {
            let client = SearchClient::open_with_options(
                &index_path,
                with_database.then_some(database.as_path()),
                SearchClientOptions {
                    enable_reload: reload,
                    enable_warm: false,
                    strict_read_only: true,
                },
            )?
            .ok_or("negative control: no lexical reader")?;
            for _ in 0..2 {
                let hits = client.search(
                    FORGOTTEN_MARKER,
                    SearchFilters::default(),
                    1,
                    0,
                    FieldMask::FULL,
                )?;
                assert_eq!(hits.len(), 1);
                assert!(hits[0].content.contains(FORGOTTEN_MARKER));
            }
            assert!(
                client.cache_stats().cache_hits > 0,
                "cache control must run"
            );
            let kept = client
                .search(
                    KEPT_MARKER,
                    SearchFilters::default(),
                    10,
                    0,
                    FieldMask::FULL,
                )?
                .into_iter()
                .map(|hit| {
                    (
                        hit.source_path,
                        hit.conversation_id,
                        hit.line_number,
                        hit.content,
                    )
                })
                .collect::<Vec<_>>();
            readers.push((reload, with_database, client, kept));
        }
    }

    // A fresh process must retry the derived rebuild even after the first
    // attempt deleted every canonical match. Keeping the failpoint enabled
    // for a second attempt proves this is a repair, not a successful no-op.
    for attempt in 1..=2 {
        let mut failing = archive.cmd();
        failing.env("CASS_TEST_FORGET_LEXICAL_REBUILD_FAILURE", "1");
        let mut args = vec!["forget", "--apply", "--json"];
        args.extend_from_slice(&selectors);
        let output = archive.run_step(
            &format!("forget --apply (injected lexical failure, attempt {attempt})"),
            failing,
            &args,
        )?;
        assert_eq!(
            output.status.code(),
            Some(5),
            "attempt {attempt} must reach lexical rebuilding: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        let envelope: Value = serde_json::from_str(
            stderr
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .ok_or("no error envelope on stderr")?,
        )?;
        assert_eq!(envelope["error"]["kind"], "lexical-rebuild");
        assert_eq!(
            archive.forget_selected(&selectors, false)?["conversations_matched"],
            0,
            "canonical deletion must survive each failed rebuild"
        );
        let storage = FrankenStorage::open_readonly(&archive.data_dir.join("agent_search.db"))?;
        assert_eq!(storage.total_conversation_count()?, 1);
        assert_eq!(storage.forgotten_source_stamps()?.len(), 2);
        assert!(
            storage.forget_derived_rebuild_pending()?,
            "a failed batch must remain repairable"
        );
        for (reload, with_database, client, _) in &readers {
            let outcomes = [
                client.search(
                    FORGOTTEN_MARKER,
                    SearchFilters::default(),
                    1,
                    0,
                    FieldMask::FULL,
                ),
                client.search("", SearchFilters::default(), 0, 0, FieldMask::FULL),
                client
                    .search_with_fallback(
                        "absentprivacycanary",
                        SearchFilters::default(),
                        0,
                        0,
                        3,
                        FieldMask::FULL,
                    )
                    .map(|result| result.hits),
                client.browse_by_date(SearchFilters::default(), 0, 0, true, FieldMask::FULL),
            ];
            for outcome in outcomes {
                let error = outcome.expect_err("pending forget must fence every lexical read");
                assert!(
                    matches!(
                        error.downcast_ref::<PrivacyError>(),
                        Some(PrivacyError::RepairPending { .. })
                    ),
                    "reload={reload} with_database={with_database}: {error:#}"
                );
            }
        }
    }

    let repaired = archive.forget_selected(&selectors, true)?;
    assert_eq!(repaired["conversations_matched"], 0);
    assert_eq!(repaired["conversations_deleted"], 0);
    assert_eq!(repaired["applied"], true);
    assert_eq!(
        repaired["derived_rebuilt"], true,
        "zero matches must not skip a pending repair"
    );
    let storage = FrankenStorage::open_readonly(&archive.data_dir.join("agent_search.db"))?;
    assert!(!storage.forget_derived_rebuild_pending()?);
    drop(storage);

    // Check freshness before any search can run its own recovery path.
    let status = archive.succeed("status after forget retry", &["status", "--json"])?;
    let status: Value = serde_json::from_slice(&status.stdout)?;
    assert_eq!(status["index"]["stale"], false);
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(archive.search_hit_paths(SIBLING_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());

    for (reload, with_database, client, kept_before) in &readers {
        let outcome = client.search(
            FORGOTTEN_MARKER,
            SearchFilters::default(),
            1,
            0,
            FieldMask::FULL,
        );
        if *reload {
            assert!(
                outcome?.is_empty(),
                "reopening must retire cached forgotten text"
            );
            let kept = client
                .search(
                    KEPT_MARKER,
                    SearchFilters::default(),
                    10,
                    0,
                    FieldMask::FULL,
                )?
                .into_iter()
                .map(|hit| {
                    (
                        hit.source_path,
                        hit.conversation_id,
                        hit.line_number,
                        hit.content,
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(
                kept, *kept_before,
                "retained message identity must survive repair"
            );
        } else {
            let error = outcome.expect_err("repair must not renew a pinned reader's old epoch");
            assert!(
                matches!(
                    error.downcast_ref::<PrivacyError>(),
                    Some(PrivacyError::SnapshotInvalidated { .. })
                ),
                "with_database={with_database}: {error:#}"
            );
        }
    }

    archive.index(&["--full"])?;
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(archive.search_hit_paths(SIBLING_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    assert_eq!(fs::read(&forgotten)?, original);
    assert_eq!(fs::read(&second)?, second_original);
    Ok(())
}

#[test]
fn gh565_forget_retries_with_retired_fallback_and_publishes_lexical_index() -> TestResult {
    use coding_agent_search::franken_sync::compat::RowExt;
    use coding_agent_search::search::privacy;
    use coding_agent_search::storage::sqlite::FrankenStorage;

    // Leave a real native WAL generation with SHM from its predecessor. Only
    // the derived SHM is replaced after its owner closes; the database inode,
    // current WAL and engine certificate companions remain in place. This
    // deliberately stale-index fixture does not claim to reproduce a kill.
    #[cfg(unix)]
    fn stale_wal_index(database: &Path) -> TestResult {
        use coding_agent_search::franken_sync::Connection;

        let sidecar = |suffix: &str| {
            let mut name = database.as_os_str().to_os_string();
            name.push(suffix);
            PathBuf::from(name)
        };
        let writer = Connection::open_existing_schema_only(
            database.to_str().ok_or("non-utf8 database path")?,
        )?;
        writer.execute("PRAGMA journal_mode=WAL")?;
        writer.execute("PRAGMA wal_autocheckpoint=0")?;
        writer.execute(
            "INSERT OR REPLACE INTO meta(key,value) VALUES('gh565_wal_fixture','old')",
        )?;
        let old = fs::read(sidecar("-shm"))?;
        let checkpoint = writer.query("PRAGMA wal_checkpoint(TRUNCATE)")?;
        assert_eq!(checkpoint[0].get_typed::<i64>(0)?, 0);
        writer.execute("UPDATE meta SET value='new' WHERE key='gh565_wal_fixture'")?;
        let current = fs::read(sidecar("-shm"))?;
        assert!(old.len() >= 40 && current.len() >= 40);
        assert_ne!(
            &old[32..40],
            &current[32..40],
            "fixture needs two WAL generations"
        );
        writer.close_without_checkpoint()?;
        assert!(fs::metadata(sidecar("-wal"))?.len() > 32);
        fs::write(sidecar("-shm"), old)?;
        Ok(())
    }

    let home = TempDir::new()?;
    let data_dir = home.path().join("cass-data");
    fs::create_dir_all(&data_dir)?;
    let codex_home = home.path().join(".codex");
    let forgotten = write_codex_rollout(&codex_home, FORGOTTEN_SESSION, FORGOTTEN_MARKER)?;
    write_codex_rollout(&codex_home, "keep-b", KEPT_MARKER)?;
    let archive = Archive { home, data_dir };
    let mut seed = archive.cmd();
    seed.env_remove("CASS_DEFER_ANALYTICS_UPDATES")
        .env("CASS_INLINE_ANALYTICS_UPDATES", "1");
    let seeded = archive.run_step(
        "seed forget recovery archive with complete token ledger",
        seed,
        &["index", "--full", "--json", "--no-progress-events"],
    )?;
    assert!(
        seeded.status.success(),
        "{}",
        String::from_utf8_lossy(&seeded.stderr)
    );
    let forgotten_str = forgotten.to_str().ok_or("non-utf8 fixture path")?;
    let original_source = fs::read(&forgotten)?;
    let path = archive.data_dir.join("agent_search.db");
    assert!(!archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());

    let storage = FrankenStorage::open(&path)?;
    storage.rebuild_fts()?;
    assert_eq!(
        storage
            .raw()
            .query("SELECT COUNT(*) FROM fts_messages_docsize")?[0]
            .get_typed::<i64>(0)?,
        4,
        "negative control: retirement must start with a populated FTS shadow"
    );
    let kept_id = storage
        .raw()
        // Codex conversations are identified by their rollout path relative
        // to the sessions directory, not by the session_meta id.
        .query(
            "SELECT id FROM conversations \
             WHERE external_id = '2026/09/20/rollout-2026-09-20T10-00-00-keep-b'",
        )?[0]
        .get_typed::<i64>(0)?;
    let retained_rows = |storage: &FrankenStorage| -> TestResult<BTreeMap<String, Vec<String>>> {
        let mut snapshot = BTreeMap::new();
        for (table, key) in [
            ("conversations", "id"),
            ("messages", "conversation_id"),
            ("token_usage", "conversation_id"),
        ] {
            let mut rows: Vec<_> = storage
                .raw()
                .query(&format!("SELECT * FROM {table} WHERE {key} = {kept_id}"))?
                .into_iter()
                .map(|row| format!("{:?}", row.values()))
                .collect();
            rows.sort();
            snapshot.insert(table.to_string(), rows);
        }
        Ok(snapshot)
    };
    let kept_before = retained_rows(&storage)?;
    assert_eq!(kept_before["conversations"].len(), 1);
    assert_eq!(kept_before["messages"].len(), 2);
    assert_eq!(kept_before["token_usage"].len(), 2);
    storage.close_without_checkpoint()?;

    let bundle = || -> TestResult<BTreeMap<PathBuf, (Vec<u8>, std::time::SystemTime)>> {
        let mut snapshot = BTreeMap::new();
        for suffix in ["", "-wal", "-shm"] {
            let file = archive.data_dir.join(format!("agent_search.db{suffix}"));
            match fs::read(&file) {
                Ok(bytes) => {
                    let modified = fs::metadata(&file)?.modified()?;
                    snapshot.insert(file, (bytes, modified));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(snapshot)
    };
    #[cfg(unix)]
    let install_stale_index = |label: &str| -> TestResult {
        use coding_agent_search::franken_sync::{
            FrankenError,
            compat::{OpenFlags, open_with_flags},
        };

        stale_wal_index(&path)?;
        let before = bundle()?;
        let error = open_with_flags(
            path.to_str().ok_or("non-utf8 database path")?,
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect_err("negative control: strict admission must refuse this real stale SHM");
        assert!(
            matches!(&error, FrankenError::BusyRecovery),
            "{label}: {error:?}"
        );
        assert_eq!(
            bundle()?,
            before,
            "strict refusal must leave the bundle untouched"
        );
        Ok(())
    };

    let args = [
        "forget",
        "--source-path",
        forgotten_str,
        "--apply",
        "--json",
    ];
    let mut pending_state: Option<BTreeMap<String, Vec<String>>> = None;
    for attempt in 0..2 {
        if attempt == 1 {
            #[cfg(unix)]
            install_stale_index("gh565-failed-retry")?;
        }
        // Do not open an ordinary readonly storage handle between the stale
        // SHM control and this command: it would heal the condition we test.
        let mut failing = archive.cmd();
        failing
            .env("CASS_FTS_SHADOW_MAX_MESSAGES", "1")
            .env("CASS_TEST_FORGET_LEXICAL_REBUILD_FAILURE", "1");
        let failed = archive.run_step(
            &format!("forget with lexical failure, attempt {attempt}"),
            failing,
            &args,
        )?;
        assert_eq!(failed.status.code(), Some(5));
        assert!(failed.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&failed.stderr);
        let envelope: Value = serde_json::from_str(
            stderr
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .ok_or("missing forget failure envelope")?,
        )?;
        assert_eq!(
            envelope["error"]["kind"],
            "lexical-rebuild",
            "same-selector retry must pass WAL admission and attempt pending repair: {stderr}"
        );

        let storage = FrankenStorage::open_readonly(&path)?;
        assert_eq!(storage.total_conversation_count()?, 1);
        assert_eq!(storage.total_message_count()?, 2);
        assert_eq!(retained_rows(&storage)?, kept_before);
        assert!(storage.forget_derived_rebuild_pending()?);
        assert_eq!(
            storage
                .raw()
                .query(
                    "SELECT value FROM meta WHERE key = 'forget_derived_rebuild_pending'"
                )?
                .len(),
            1,
            "SQL repair marker must survive each failed publication"
        );
        assert!(
            storage
                .raw()
                .query(
                    "SELECT name FROM sqlite_master WHERE name = 'fts_messages' OR name LIKE 'fts_messages_%'"
                )?
                .is_empty(),
            "failed repair must not recreate the retired fallback"
        );
        storage.close_without_checkpoint()?;
        assert!(privacy::repair_pending(&path)?);
        let state = forget_state(&archive)?;
        assert_eq!(state["forgotten_sources"].len(), 1);
        assert!(state["forgotten_conversations"].is_empty());
        if let Some(before) = &pending_state {
            for table in ["forgotten_sources", "forgotten_conversations"] {
                assert_eq!(state[table], before[table], "retry changed {table}");
            }
        } else {
            // Preview on a healthy pending archive must never perform repair.
            // The stale fixture's strict engine refusal is checked separately,
            // without spending the CLI's 30-second admission retry budget.
            let before_bundle = bundle()?;
            let before_assets = derived_assets(&archive.data_dir)?;
            let fence = privacy::state_path_for_database(&path);
            let before_fence = fs::read(&fence)?;
            let preview = archive.forget_selected(&["--source-path", forgotten_str], false)?;
            assert_eq!(preview["conversations_matched"], 0);
            assert_eq!(preview["conversations_deleted"], 0);
            assert_eq!(preview["derived_rebuilt"], false);
            assert_eq!(bundle()?, before_bundle);
            assert_eq!(derived_assets(&archive.data_dir)?, before_assets);
            assert_eq!(fs::read(&fence)?, before_fence);
            assert_eq!(forget_state(&archive)?, state);
            pending_state = Some(state);
        }

        let blocked = archive.run_step(
            "pending stale-index recovery fences lexical search",
            archive.cmd(),
            &["search", FORGOTTEN_MARKER, "--mode", "lexical", "--robot"],
        )?;
        assert_eq!(blocked.status.code(), Some(9));
        assert!(
            blocked.stdout.is_empty(),
            "pending reader must emit no content"
        );
        let stderr = String::from_utf8_lossy(&blocked.stderr);
        let error: Value = serde_json::from_str(
            stderr
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .ok_or("missing pending-reader error envelope")?,
        )?;
        assert_eq!(error["error"]["kind"], "forget-repair-pending");
    }

    #[cfg(unix)]
    install_stale_index("gh565-successful-retry")?;
    let mut retry = archive.cmd();
    retry.env("CASS_FTS_SHADOW_MAX_MESSAGES", "1");
    let repaired = archive.run_step("retry forget with retired fallback", retry, &args)?;
    assert!(
        repaired.status.success(),
        "{}",
        String::from_utf8_lossy(&repaired.stderr)
    );
    let report: Value = serde_json::from_slice(&repaired.stdout)?;
    assert_eq!(report["conversations_matched"], 0);
    assert_eq!(report["conversations_deleted"], 0);
    assert_eq!(report["derived_rebuilt"], true);
    assert_eq!(report["fallback_fts"]["status"], "retired");
    assert_eq!(report["fallback_fts"]["corpus_messages"], 2);
    assert_eq!(report["fallback_fts"]["bound_messages"], 1);
    assert_eq!(report["rebuild_profile"]["name"], "bounded");
    let storage = FrankenStorage::open_readonly(&path)?;
    assert_eq!(retained_rows(&storage)?, kept_before);
    assert!(!storage.forget_derived_rebuild_pending()?);
    assert!(
        storage
            .raw()
            .query("SELECT value FROM meta WHERE key = 'forget_derived_rebuild_pending'")?
            .is_empty()
    );
    assert!(
        storage
            .raw()
            .query("SELECT name FROM sqlite_master WHERE name = 'fts_messages' OR name LIKE 'fts_messages_%'")?
            .is_empty(),
        "a retry must not recreate the retired fallback"
    );
    storage.close_without_checkpoint()?;
    assert!(!privacy::repair_pending(&path)?);
    assert_archive_counts(&archive, 1, 2)?;
    let repaired_state = forget_state(&archive)?;
    let pending_state = pending_state.ok_or("missing interrupted-forget snapshot")?;
    for table in ["forgotten_sources", "forgotten_conversations"] {
        assert_eq!(repaired_state[table], pending_state[table]);
    }
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    assert_eq!(fs::read(&forgotten)?, original_source);

    // The original transcript remains on disk: a real full rescan must honor
    // the same durable tombstone, including after stale WAL-index recovery.
    archive.index(&["--full"])?;
    assert_archive_counts(&archive, 1, 2)?;
    assert!(archive.search_hit_paths(FORGOTTEN_MARKER)?.is_empty());
    assert!(!archive.search_hit_paths(KEPT_MARKER)?.is_empty());
    let rescanned = forget_state(&archive)?;
    for table in ["forgotten_sources", "forgotten_conversations"] {
        assert_eq!(rescanned[table], pending_state[table]);
    }
    assert_eq!(fs::read(&forgotten)?, original_source);
    Ok(())
}

#[test]
fn a_forgotten_source_stays_forgotten_until_the_file_changes() -> TestResult {
    let (archive, forgotten) = indexed_archive(&[])?;
    let forgotten_str = forgotten.to_str().ok_or("non-utf8 fixture path")?;
    archive.forget(forgotten_str, true)?;

    // Neither an incremental nor a full index re-ingests an unchanged source.
    for extra in [&[][..], &["--full"][..]] {
        archive.index(extra)?;
        let hits = archive.search_hit_paths(FORGOTTEN_MARKER)?;
        if !hits.is_empty() {
            return Err(
                format!("index {extra:?} re-ingested an unchanged source: {hits:?}").into(),
            );
        }
    }

    // A new sibling session makes the connector rescan the directory and
    // re-read the forgotten, unchanged source. Before forget tombstones the
    // rescan ingested it as a new conversation again (2l1b0.50).
    let codex_home = archive.home.path().join(".codex");
    let sibling = write_codex_rollout(&codex_home, "sibling-d", SIBLING_MARKER)?;
    let sibling_str = sibling.to_str().ok_or("non-utf8 fixture path")?;
    archive.index(&[])?;
    let hits = archive.search_hit_paths(FORGOTTEN_MARKER)?;
    if !hits.is_empty() {
        return Err(format!("a sibling rescan re-ingested a forgotten source: {hits:?}").into());
    }
    if !archive
        .search_hit_paths(SIBLING_MARKER)?
        .iter()
        .any(|path| path == sibling_str)
    {
        return Err("the new sibling session was not indexed".into());
    }

    // A source that changes after forget is ingested again, whole: forget
    // removes indexed copies, it does not exclude the file (README forget row).
    let mut file = fs::OpenOptions::new().append(true).open(&forgotten)?;
    writeln!(
        file,
        r#"{{"timestamp":"2026-09-20T10:00:03.000Z","type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"one more turn"}}]}}}}"#
    )?;
    drop(file);
    archive.index(&[])?;
    let hits = archive.search_hit_paths(FORGOTTEN_MARKER)?;
    if !hits.iter().any(|path| path == forgotten_str) {
        return Err(format!("a changed source was not re-ingested: {hits:?}").into());
    }
    Ok(())
}

/// `cass dedup --apply` deletes canonical rows too (2l1b0.78). The plain
/// index run it leads to must restore every surface, keep the canonical row,
/// and drop the collapsed twin.
#[test]
fn every_search_surface_recovers_after_dedup_apply() -> TestResult {
    use coding_agent_search::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use coding_agent_search::storage::sqlite::FrankenStorage;

    const CANONICAL_MARKER: &str = "dedupcanonicalepsilon";
    const TWIN_MARKER: &str = "deduptwinzeta";

    let (archive, _) = indexed_archive(&["--semantic", "--embedder", "hash"])?;

    // The pre-fix duplicate shape (gh #302): a bare canonical row and its
    // `projects/`-prefixed twin for one source path. Current ingest no longer
    // writes twins, so they are seeded through the storage API. Distinct
    // markers tell the two rows apart in search results.
    let source_path = archive
        .home
        .path()
        .join(".claude/projects/-proj/twin.jsonl");
    let conversation = |external_id: &str, marker: &str| Conversation {
        id: None,
        agent_slug: "claude_code".into(),
        workspace: Some(PathBuf::from("/work/dedup-test")),
        external_id: Some(external_id.to_string()),
        title: Some(format!("dedup {marker}")),
        source_path: source_path.clone(),
        started_at: Some(1_790_000_000_000),
        ended_at: Some(1_790_000_000_100),
        approx_tokens: None,
        metadata_json: Value::Null,
        messages: vec![Message {
            id: None,
            idx: 0,
            role: MessageRole::User,
            author: Some("user".into()),
            created_at: Some(1_790_000_000_010),
            content: format!("please look at {marker} again"),
            extra_json: Value::Null,
            snippets: Vec::new(),
        }],
        source_id: "local".into(),
        origin_host: None,
    };
    let storage = FrankenStorage::open(&archive.data_dir.join("agent_search.db"))?;
    let agent_id = storage.ensure_agent(&Agent {
        id: None,
        slug: "claude_code".into(),
        name: "Claude Code".into(),
        version: None,
        kind: AgentKind::Cli,
    })?;
    storage.insert_conversation_tree(
        agent_id,
        None,
        &conversation("-proj/twin.jsonl", CANONICAL_MARKER),
    )?;
    storage.insert_conversation_tree(
        agent_id,
        None,
        &conversation("projects/-proj/twin.jsonl", TWIN_MARKER),
    )?;
    drop(storage);
    archive.index(&["--full", "--semantic", "--embedder", "hash"])?;

    let marker_hits = |marker: &str, args: &[&str]| -> TestResult<bool> {
        Ok(archive
            .search_hits(marker, args)?
            .iter()
            .any(|(_, content)| content.contains(marker)))
    };
    // Negative control: every surface returns both rows before the dedup.
    for (surface, args) in SURFACES {
        for marker in [CANONICAL_MARKER, TWIN_MARKER] {
            if !marker_hits(marker, args)? {
                return Err(format!("{surface}: {marker} not found before dedup").into());
            }
        }
    }

    let output = archive.succeed("dedup --apply", &["dedup", "--apply", "--json"])?;
    let report: Value = serde_json::from_slice(&output.stdout)?;
    if report["conversations_collapsed"] != 1 {
        return Err(format!("expected one collapsed twin: {report}").into());
    }
    if archive.semantic_status_is_current()? {
        return Err("status calls the pre-dedup semantic assets current".into());
    }

    archive.index(&["--semantic", "--embedder", "hash"])?;
    for (surface, args) in SURFACES {
        if marker_hits(TWIN_MARKER, args)? {
            return Err(format!("{surface}: the collapsed twin is still returned").into());
        }
        if !marker_hits(CANONICAL_MARKER, args)? {
            return Err(format!("{surface}: the canonical row was lost").into());
        }
        if archive.search_hits(KEPT_MARKER, args)?.is_empty() {
            return Err(format!("{surface}: an unrelated conversation was lost").into());
        }
    }
    if !archive.semantic_status_is_current()? {
        return Err("status still reports stale semantic assets after the index run".into());
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn serve_aliases_refuse_interrupted_forget_and_recover_after_repair() -> TestResult {
    use coding_agent_search::search::privacy;
    use coding_agent_search::storage::sqlite::FrankenStorage;
    use std::os::unix::fs::symlink;

    let (archive, forgotten) = indexed_archive(&[])?;
    let forgotten_str = forgotten.to_str().ok_or("non-utf8 fixture path")?;
    let database = archive.data_dir.join("agent_search.db");
    let database_alias = archive.home.path().join("database-alias.db");
    symlink(&database, &database_alias)?;
    let original_source = fs::read(&forgotten)?;
    let index_path = coding_agent_search::search::tantivy::index_dir(&archive.data_dir)?;
    let detached = archive.home.path().join("detached-index");
    let copy_index = || -> TestResult {
        for entry in WalkDir::new(&index_path) {
            let entry = entry?;
            let destination = detached.join(entry.path().strip_prefix(&index_path)?);
            if entry.file_type().is_dir() {
                fs::create_dir_all(&destination)?;
            } else if entry.file_type().is_file() {
                fs::copy(entry.path(), &destination)?;
            } else {
                return Err(format!("unexpected fixture index entry: {:?}", entry.path()).into());
            }
        }
        Ok(())
    };
    copy_index()?;
    // A database-free reader can reach detached assets through an index
    // symlink beside the archive's fence instead of through --db.
    let index_alias = archive.data_dir.join("index/explicit-alias");
    symlink(&detached, &index_alias)?;
    let detached_arg = detached.to_str().ok_or("non-utf8 index path")?;
    let alias_arg = database_alias.to_str().ok_or("non-utf8 alias path")?;
    let index_alias_arg = index_alias.to_str().ok_or("non-utf8 index alias")?;
    let serve = |query: &str, with_database: bool| {
        let mut args = vec![
            "serve",
            "--query",
            query,
            "--index",
            if with_database {
                detached_arg
            } else {
                index_alias_arg
            },
        ];
        if with_database {
            args.extend(["--db", alias_arg]);
        }
        archive.run_step(
            if with_database {
                "one-shot serve through explicit database alias"
            } else {
                "database-free one-shot serve through index alias"
            },
            archive.cmd(),
            &args,
        )
    };
    let identities = |reply: &Value| -> TestResult<BTreeSet<(String, i64, u64)>> {
        reply["result"]["hits"]
            .as_array()
            .ok_or("missing hits")?
            .iter()
            .map(|hit| -> TestResult<_> {
                Ok((
                    hit["source_path"]
                        .as_str()
                        .ok_or("missing source path")?
                        .to_owned(),
                    hit["conversation_id"]
                        .as_i64()
                        .ok_or("missing conversation id")?,
                    hit["message_index"]
                        .as_u64()
                        .ok_or("missing message index")?,
                ))
            })
            .collect()
    };
    let mut kept_before = BTreeMap::new();
    for with_database in [true, false] {
        let before = serve(FORGOTTEN_MARKER, with_database)?;
        assert!(
            before.status.success(),
            "{}",
            String::from_utf8_lossy(&before.stderr)
        );
        let before: Value = serde_json::from_slice(&before.stdout)?;
        assert_eq!(before["ok"], true);
        assert!(
            before["result"]["hits"]
                .as_array()
                .ok_or("missing hits")?
                .iter()
                .any(|hit| hit["source_path"] == forgotten_str)
        );
        let kept = serve(KEPT_MARKER, with_database)?;
        assert!(
            kept.status.success(),
            "{}",
            String::from_utf8_lossy(&kept.stderr)
        );
        let kept: Value = serde_json::from_slice(&kept.stdout)?;
        assert_eq!(kept["ok"], true);
        let retained = identities(&kept)?;
        assert!(!retained.is_empty());
        kept_before.insert(with_database, retained);
    }

    let mut failing = archive.cmd();
    failing.env("CASS_TEST_FORGET_LEXICAL_REBUILD_FAILURE", "1");
    let failure = archive.run_step(
        "forget commits canonical deletion before injected lexical failure",
        failing,
        &[
            "forget",
            "--source-path",
            forgotten_str,
            "--apply",
            "--json",
        ],
    )?;
    assert_eq!(failure.status.code(), Some(5));
    let storage = FrankenStorage::open_readonly(&database)?;
    assert_eq!(storage.total_conversation_count()?, 1);
    assert_eq!(storage.total_message_count()?, 2);
    assert!(storage.forget_derived_rebuild_pending()?);
    drop(storage);
    let database_bytes = fs::read(&database)?;
    let fence_path = privacy::state_path_for_database(&database);
    let fence_bytes = fs::read(&fence_path)?;

    for with_database in [true, false] {
        let blocked = serve(FORGOTTEN_MARKER, with_database)?;
        assert!(!blocked.status.success(), "with_database={with_database}");
        assert!(blocked.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&blocked.stderr);
        let blocked: Value = serde_json::from_str(
            stderr
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .ok_or("missing refusal")?,
        )?;
        assert_eq!(blocked["ok"], false);
        assert_eq!(blocked["error"]["kind"], "forget-repair-pending");
        assert!(blocked.get("result").is_none());
        assert!(!stderr.contains(FORGOTTEN_MARKER));
        assert_eq!(fs::read(&database)?, database_bytes);
        assert_eq!(fs::read(&fence_path)?, fence_bytes);
        assert!(!privacy::state_path_for_database(&database_alias).exists());
    }

    let repaired = archive.forget(forgotten_str, true)?;
    assert_eq!(repaired["conversations_matched"], 0);
    assert_eq!(repaired["conversations_deleted"], 0);
    assert_eq!(repaired["derived_rebuilt"], true);
    // This explicit index is caller-owned: publish the repaired generation
    // into the detached copy before admitting a fresh one-shot reader.
    copy_index()?;
    for with_database in [true, false] {
        for query in [FORGOTTEN_MARKER, KEPT_MARKER] {
            let output = serve(query, with_database)?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let reply: Value = serde_json::from_slice(&output.stdout)?;
            assert_eq!(reply["ok"], true);
            if query == FORGOTTEN_MARKER {
                assert_eq!(reply["result"]["count"], 0);
                assert!(identities(&reply)?.is_empty());
            } else {
                assert_eq!(identities(&reply)?, kept_before[&with_database]);
            }
        }
    }
    assert_eq!(fs::read(&forgotten)?, original_source);
    Ok(())
}

/// The TUI and `cass serve --stdio` keep one lexical reader open across many
/// searches. A forget run while one is open must not leave the forgotten text
/// reachable through it: the TUI's reloading client drops it on its next
/// search, and a serve session refuses its invalidated snapshot before reload
/// (docs/SEARCH_SERVICE.md), then serves only retained content after reload.
#[test]
fn search_readers_open_across_a_forget_stop_returning_forgotten_text() -> TestResult {
    use coding_agent_search::search::query::{
        FieldMask, SearchClient, SearchClientOptions, SearchFilters,
    };
    use std::io::{BufRead, BufReader};
    use std::process::{Command as StdCommand, Stdio};

    let (archive, forgotten) = indexed_archive(&[])?;
    let forgotten_str = forgotten.to_str().ok_or("non-utf8 fixture path")?;

    // The TUI's client (src/ui/app.rs open_search_service): reload on search,
    // hits hydrated against the canonical database.
    let index_path = coding_agent_search::search::tantivy::index_dir(&archive.data_dir)?;
    let db_path = archive.data_dir.join("agent_search.db");
    let client = SearchClient::open_with_options(
        &index_path,
        Some(&db_path),
        SearchClientOptions {
            enable_reload: true,
            enable_warm: true,
            strict_read_only: false,
        },
    )?
    .ok_or("the TUI client found no lexical index")?;
    let client_hits = |query: &str| -> TestResult<Vec<String>> {
        let hits: Vec<String> = client
            .search(query, SearchFilters::default(), 10, 0, FieldMask::FULL)?
            .into_iter()
            .map(|hit| hit.source_path)
            .collect();
        eprintln!(
            "{}",
            json!({"test": "cli_forget", "step": "tui client search", "query": query, "hits": hits})
        );
        Ok(hits)
    };

    let mut serve = StdCommand::new(cass_bin())
        .args(["serve", "--stdio", "--data-dir"])
        .arg(&archive.data_dir)
        .env("HOME", archive.home.path())
        .env("CASS_AUTO_REFRESH", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut serve_in = serve.stdin.take().ok_or("no serve stdin")?;
    let mut serve_out = BufReader::new(serve.stdout.take().ok_or("no serve stdout")?);
    let mut next_id = 0_u64;
    let mut serve_request =
        |op: &str, query: Option<&str>, privacy_invalidated: bool| -> TestResult<Vec<String>> {
            next_id += 1;
            let mut request = json!({"op": op, "id": next_id});
            if let Some(query) = query {
                request["query"] = json!(query);
                request["limit"] = json!(10);
            }
            writeln!(serve_in, "{request}")?;
            serve_in.flush()?;
            let mut line = String::new();
            serve_out.read_line(&mut line)?;
            let reply: Value = serde_json::from_str(&line)?;
            if privacy_invalidated {
                assert_eq!(reply["id"], next_id);
                assert_eq!(reply["ok"], false, "{reply}");
                assert_eq!(reply["error"]["kind"], "privacy-snapshot-invalidated");
                assert!(reply.get("result").is_none(), "{reply}");
                assert!(!line.contains(FORGOTTEN_MARKER));
                return Ok(Vec::new());
            }
            if reply["ok"] != true {
                return Err(format!("serve {request} failed: {reply}").into());
            }
            let hits: Vec<String> = reply["result"]["hits"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|hit| hit["source_path"].as_str().unwrap_or_default().to_string())
                .collect();
            eprintln!(
                "{}",
                json!({"test": "cli_forget", "step": "serve", "request": request, "hits": hits})
            );
            Ok(hits)
        };

    // Negative control: both readers find the marker before the forget.
    if !client_hits(FORGOTTEN_MARKER)?
        .iter()
        .any(|path| path == forgotten_str)
    {
        return Err("control: the TUI client did not find the marker before forget".into());
    }
    if !serve_request("search", Some(FORGOTTEN_MARKER), false)?
        .iter()
        .any(|path| path == forgotten_str)
    {
        return Err("control: the serve session did not find the marker before forget".into());
    }

    if archive.forget(forgotten_str, true)?["conversations_deleted"] != 1 {
        return Err("forget did not delete the fixture conversation".into());
    }
    // SearchClient rate-limits reloads to one per 300 ms.
    std::thread::sleep(std::time::Duration::from_millis(400));

    let after = client_hits(FORGOTTEN_MARKER)?;
    if !after.is_empty() {
        return Err(format!("the open TUI client still returns forgotten text: {after:?}").into());
    }
    if client_hits(KEPT_MARKER)?.is_empty() {
        return Err("the open TUI client lost the unrelated conversation".into());
    }

    // Privacy revocation supersedes the pinned snapshot even without reload.
    serve_request("search", Some(FORGOTTEN_MARKER), true)?;
    serve_request("reload", None, false)?;
    let after = serve_request("search", Some(FORGOTTEN_MARKER), false)?;
    if !after.is_empty() {
        return Err(format!("a reloaded serve session returns forgotten text: {after:?}").into());
    }
    if serve_request("search", Some(KEPT_MARKER), false)?.is_empty() {
        return Err("the reloaded serve session lost the unrelated conversation".into());
    }
    serve_request("shutdown", None, false)?;
    if !serve.wait()?.success() {
        return Err("cass serve did not shut down cleanly".into());
    }
    Ok(())
}

/// mxr52: before mx520 every connector scanned every remote mirror container,
/// so a synced Factory session was also archived as a Claude conversation.
/// `cass dedup` reports such rows and, with `--apply`, removes only those
/// whose file is also archived under the store's owning agent; a
/// misattributed only copy is reported and kept.
#[test]
fn dedup_removes_misattributed_remote_mirror_duplicates_only() -> TestResult {
    use coding_agent_search::franken_sync::compat::RowExt;
    use coding_agent_search::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use coding_agent_search::sources::provenance::{Source, SourceKind};
    use coding_agent_search::sources::sync::path_to_safe_dirname;
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let (archive, _) = indexed_archive(&[])?;
    let mirror = archive.data_dir.join("remotes/laptop/mirror");
    let factory_container = mirror.join(path_to_safe_dirname("~/.factory/sessions"));
    let pi_container = mirror.join(path_to_safe_dirname("~/.pi/agent/sessions"));
    fs::create_dir_all(&factory_container)?;
    fs::create_dir_all(&pi_container)?;

    let storage = FrankenStorage::open(&archive.data_dir.join("agent_search.db"))?;
    storage.upsert_source(&Source {
        id: "laptop".into(),
        kind: SourceKind::Ssh,
        host_label: Some("user@laptop".into()),
        machine_id: None,
        platform: Some("linux".into()),
        config_json: Some(json!({"paths": ["~/.factory/sessions", "~/.pi/agent/sessions"]})),
        created_at: None,
        updated_at: None,
    })?;
    let seed = |slug: &str, path: &Path, external_id: &str| -> TestResult<i64> {
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: slug.into(),
            name: slug.into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let conversation = Conversation {
            id: None,
            agent_slug: slug.into(),
            workspace: None,
            external_id: Some(external_id.into()),
            title: Some(external_id.into()),
            source_path: path.to_path_buf(),
            started_at: Some(1_790_000_000_000),
            ended_at: Some(1_790_000_000_100),
            approx_tokens: None,
            metadata_json: Value::Null,
            messages: vec![Message {
                id: None,
                idx: 0,
                role: MessageRole::User,
                author: None,
                created_at: Some(1_790_000_000_010),
                content: format!("mirror row {external_id}"),
                extra_json: Value::Null,
                snippets: Vec::new(),
            }],
            source_id: "laptop".into(),
            origin_host: Some("user@laptop".into()),
        };
        Ok(storage
            .insert_conversation_tree(agent_id, None, &conversation)?
            .conversation_id)
    };
    let factory_file = factory_container.join("sessions/-proj/fac.jsonl");
    let factory_row = seed("factory", &factory_file, "fac")?;
    let claude_duplicate = seed("claude_code", &factory_file, "sessions/-proj/fac.jsonl")?;
    let claude_only_copy = seed(
        "claude_code",
        &pi_container.join("sessions/--proj--/pi.jsonl"),
        "sessions/--proj--/pi.jsonl",
    )?;
    drop(storage);

    let report = |args: &[&str]| -> TestResult<Value> {
        let output = archive.succeed("dedup", args)?;
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let dry = report(&["dedup", "--json"])?;
    let section = &dry["misattributed_mirror"];
    if section["conversations_removed"] != 1 || section["unmatched"] != 1 {
        return Err(format!("unexpected dry run: {dry}").into());
    }
    let rows: Vec<(i64, Option<i64>)> = section["rows"]
        .as_array()
        .ok_or("rows missing")?
        .iter()
        .map(|row| {
            (
                row["conversation_id"].as_i64().unwrap_or(-1),
                row["owner_conversation_id"].as_i64(),
            )
        })
        .collect();
    if rows
        != [
            (claude_duplicate, Some(factory_row)),
            (claude_only_copy, None),
        ]
    {
        return Err(format!("unexpected rows: {dry}").into());
    }

    let applied = report(&["dedup", "--apply", "--json"])?;
    if applied["misattributed_mirror"]["conversations_removed"] != 1 {
        return Err(format!("unexpected apply: {applied}").into());
    }
    let storage = FrankenStorage::open_readonly(&archive.data_dir.join("agent_search.db"))?;
    let laptop_rows: Vec<i64> = storage
        .raw()
        .query("SELECT id FROM conversations WHERE source_id = 'laptop' ORDER BY id")?
        .into_iter()
        .map(|row| row.get_typed::<i64>(0))
        .collect::<Result<_, _>>()?;
    drop(storage);
    if laptop_rows != [factory_row, claude_only_copy] {
        return Err(format!("expected only the duplicate removed: {laptop_rows:?}").into());
    }

    let again = report(&["dedup", "--apply", "--json"])?;
    if again["misattributed_mirror"]["conversations_removed"] != 0
        || again["misattributed_mirror"]["unmatched"] != 1
    {
        return Err(format!("dedup is not idempotent: {again}").into());
    }
    Ok(())
}

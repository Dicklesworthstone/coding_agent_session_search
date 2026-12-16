//! GH #612: explicit recovery of partial Codex history from its SQLite stores.
//! Fixtures use upstream schemas and the real FrankenSQLite bridge.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use anyhow::{Context, Result};
use coding_agent_search::connectors::{
    Connector, DiscoveredSourceFile, NormalizedConversation, ScanContext, ScanRoot,
    codex::CodexConnector,
};
use coding_agent_search::franken_sync::Connection;
use coding_agent_search::franken_sync::compat::ConnectionExt;
use coding_agent_search::franken_sync::params;
use franken_agent_detection::{SourceCompletion, SourceScanHooks};
use serde_json::{Value, json};
use tempfile::TempDir;

const A: &str = "019b76da-a800-7000-8000-000000000001";
const B: &str = "019b76da-a800-7000-8000-000000000002";
const AT: i64 = 1_767_225_600_000;
const CHILD_HOME: &str = "CASS_CODEX_SQLITE_TEST_HOME";
const CHILD_EXPECTED: &str = "CASS_CODEX_SQLITE_TEST_EXPECTED";
const CHILD_COMPARE_ROLLOUT_IDS: &str = "CASS_CODEX_SQLITE_TEST_COMPARE_ROLLOUT_IDS";

struct Fixture {
    root: TempDir,
    home: PathBuf,
    state: PathBuf,
    history: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let root = TempDir::new()?;
        let home = root.path().join(".codex");
        fs::create_dir_all(&home)?;
        let state = home.join("state_5.sqlite");
        let history = home.join("thread_history_1.sqlite");
        let conn = Connection::open(state.to_string_lossy().as_ref())?;
        // The issue's four-column state table has no optional timestamps.
        conn.execute_batch(
            "PRAGMA journal_mode=DELETE;
             CREATE TABLE threads (
               id TEXT PRIMARY KEY, cwd TEXT, source TEXT, rollout_path TEXT);",
        )?;
        conn.close()?;
        let conn = Connection::open(history.to_string_lossy().as_ref())?;
        // Codex's original migration predates item_type. Recovery must also
        // work without thread_turns, as in the issue's minimal reproduction.
        conn.execute_batch(
            "PRAGMA journal_mode=DELETE;
             CREATE TABLE thread_items (
               thread_id TEXT NOT NULL, turn_id TEXT NOT NULL,
               item_id TEXT NOT NULL, rollout_ordinal INTEGER NOT NULL,
               created_at_ms INTEGER NOT NULL, item_json TEXT NOT NULL,
               PRIMARY KEY (thread_id, turn_id, item_id));
             CREATE UNIQUE INDEX idx_thread_items_page
               ON thread_items(thread_id, rollout_ordinal);",
        )?;
        conn.close()?;
        Ok(Self {
            root,
            home,
            state,
            history,
        })
    }

    fn rollout(&self, rollout_id: &str) -> PathBuf {
        self.home
            .join("sessions/2026/01/01")
            .join(format!("rollout-2026-01-01T00-00-00-{rollout_id}.jsonl"))
    }

    fn thread(&self, thread_id: &str, rollout_id: &str) -> Result<PathBuf> {
        let path = self.rollout(rollout_id);
        let conn = Connection::open(self.state.to_string_lossy().as_ref())?;
        conn.execute_compat(
            "INSERT INTO threads (id,cwd,source,rollout_path) VALUES (?,?,?,?)",
            params![thread_id, "/demo", "cli", path.to_string_lossy().as_ref()],
        )?;
        conn.close()?;
        Ok(path)
    }

    fn set_rollout(&self, thread_id: &str, path: &Path) -> Result<()> {
        let conn = Connection::open(self.state.to_string_lossy().as_ref())?;
        conn.execute_compat(
            "UPDATE threads SET rollout_path = ? WHERE id = ?",
            params![path.to_string_lossy().as_ref(), thread_id],
        )?;
        conn.close()?;
        Ok(())
    }

    fn items(&self, rollout_id: &str, items: &[(i64, i64, Value)]) -> Result<()> {
        let conn = Connection::open(self.history.to_string_lossy().as_ref())?;
        for (ordinal, timestamp, item) in items {
            insert_item(&conn, rollout_id, *ordinal, *timestamp, item)?;
        }
        conn.close()?;
        Ok(())
    }

    fn seed(&self, id: &str, text: &str) -> Result<PathBuf> {
        let path = self.thread(id, id)?;
        self.items(id, &[(1, AT, user_item("prompt", text))])?;
        Ok(path)
    }

    fn context(&self) -> ScanContext {
        self.context_for(self.home.clone())
    }

    fn context_for(&self, path: PathBuf) -> ScanContext {
        ScanContext::with_roots(
            self.root.path().join("archive"),
            vec![ScanRoot::local(path)],
            None,
        )
    }

    fn run_env(
        &self,
        opt_in: Option<&str>,
        exclusion: Option<&Path>,
        expected: &[&str],
    ) -> Result<()> {
        self.run_env_with_home(&self.home, opt_in, exclusion, expected, false)
    }

    fn run_env_with_home(
        &self,
        configured_home: &Path,
        opt_in: Option<&str>,
        exclusion: Option<&Path>,
        expected: &[&str],
        compare_rollout_ids: bool,
    ) -> Result<()> {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["--exact", "codex_sqlite_recovery_env_child", "--nocapture"])
            .current_dir(self.root.path())
            .env(CHILD_HOME, &self.home)
            .env(CHILD_EXPECTED, serde_json::to_string(expected)?)
            .env(
                CHILD_COMPARE_ROLLOUT_IDS,
                if compare_rollout_ids { "1" } else { "0" },
            )
            .env("CODEX_HOME", configured_home)
            .env_remove("CODEX_SQLITE_HOME")
            .env_remove("CASS_CODEX_SQLITE_RECOVERY")
            .env(
                "CASS_EXCLUDE_PATHS",
                exclusion.unwrap_or_else(|| Path::new("")),
            )
            .env("RUST_MIN_STACK", "134217728");
        if let Some(value) = opt_in {
            command.env("CASS_CODEX_SQLITE_RECOVERY", value);
        }
        let output = command
            .output()
            .context("run isolated recovery regression")?;
        anyhow::ensure!(
            output.status.success(),
            "home={configured_home:?}, opt_in={opt_in:?}, exclusion={exclusion:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        Ok(())
    }
}

fn insert_item(
    conn: &Connection,
    rollout_id: &str,
    ordinal: i64,
    timestamp: i64,
    item: &Value,
) -> Result<()> {
    let item_id = item["id"].as_str().context("fixture item ID")?;
    conn.execute_compat(
        "INSERT INTO thread_items
           (thread_id,turn_id,item_id,rollout_ordinal,created_at_ms,item_json)
         VALUES (?,?,?,?,?,?)",
        params![
            rollout_id,
            "turn-1",
            item_id,
            ordinal,
            timestamp,
            item.to_string()
        ],
    )?;
    Ok(())
}

fn user_item(id: &str, text: &str) -> Value {
    json!({"type":"userMessage","id":id,"content":[{"type":"text","text":text}]})
}

fn canonical_id(rollout_id: &str) -> String {
    Path::new("2026")
        .join("01")
        .join("01")
        .join(format!("rollout-2026-01-01T00-00-00-{rollout_id}"))
        .to_string_lossy()
        .into_owned()
}

fn write_rollout(path: &Path, id: &str, compressed: bool) -> Result<()> {
    fs::create_dir_all(path.parent().context("rollout parent")?)?;
    let records = [
        json!({"timestamp":"2026-01-01T00:00:00Z","type":"session_meta",
            "payload":{"id":id,"cwd":"/demo","source":"cli",
                "timestamp":"2026-01-01T00:00:00Z"}}),
        json!({"timestamp":"2026-01-01T00:00:00Z","type":"response_item",
            "payload":{"type":"message","role":"user",
                "content":[{"type":"input_text","text":"rolloutauthority"}]}}),
    ];
    let body = format!("{}\n{}\n", records[0], records[1]);
    if compressed {
        fs::write(path, zstd::stream::encode_all(body.as_bytes(), 1)?)?;
    } else {
        fs::write(path, body)?;
    }
    Ok(())
}

fn recovered(conversation: &NormalizedConversation) -> bool {
    conversation.metadata["recovery"]["kind"] == "codex_sqlite"
}

fn bundle(home: &Path) -> Result<BTreeMap<PathBuf, (Vec<u8>, SystemTime)>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(home)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            files.insert(
                entry.path(),
                (fs::read(entry.path())?, entry.metadata()?.modified()?),
            );
        }
    }
    Ok(files)
}

#[test]
fn codex_sqlite_recovery_env_child() -> Result<()> {
    let Some(home) = std::env::var_os(CHILD_HOME) else {
        return Ok(());
    };
    let home = PathBuf::from(home);
    let configured_home =
        PathBuf::from(std::env::var_os("CODEX_HOME").context("fixture CODEX_HOME")?);
    let expected: Vec<String> = serde_json::from_str(&dotenvy::var(CHILD_EXPECTED)?)?;
    let connector = CodexConnector::new();
    if dotenvy::var("CASS_CODEX_SQLITE_RECOVERY").ok().as_deref() == Some("1")
        && !expected.is_empty()
    {
        let detection = connector.detect();
        assert!(detection.detected, "SQLite-only homes must be detectable");
        let canonical_home = fs::canonicalize(&home)?;
        assert!(
            detection
                .root_paths
                .iter()
                .any(|path| { fs::canonicalize(path).is_ok_and(|path| path == canonical_home) })
        );
    }
    let archive = home.parent().context("fixture parent")?.join("archive");
    let contexts = [
        ScanContext::local_default(archive.clone(), None),
        ScanContext::with_roots(archive, vec![ScanRoot::local(configured_home)], None),
    ];
    let mut recovered_ids = Vec::new();
    for ctx in &contexts {
        let conversations = connector.scan(ctx)?;
        let mut actual: Vec<_> = conversations
            .iter()
            .map(|conversation| {
                assert!(recovered(conversation));
                conversation.metadata["session_id"]
                    .as_str()
                    .expect("preserved native thread ID")
                    .to_owned()
            })
            .collect();
        let mut expected = expected.clone();
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected);
        let mut ids = conversations
            .iter()
            .map(|conversation| {
                conversation
                    .external_id
                    .clone()
                    .context("canonical recovery ID")
            })
            .collect::<Result<Vec<_>>>()?;
        ids.sort();
        recovered_ids.push(ids);
    }
    if dotenvy::var(CHILD_COMPARE_ROLLOUT_IDS).ok().as_deref() == Some("1") {
        for id in &expected {
            let path = home
                .join("sessions/2026/01/01")
                .join(format!("rollout-2026-01-01T00-00-00-{id}.jsonl"));
            write_rollout(&path, id, false)?;
        }
        for (ctx, expected_ids) in contexts.iter().zip(recovered_ids) {
            let conversations = CodexConnector::new()
                .with_sqlite_recovery(false)
                .scan(ctx)?;
            assert!(
                conversations
                    .iter()
                    .all(|conversation| !recovered(conversation))
            );
            let mut ids = conversations
                .iter()
                .map(|conversation| {
                    conversation
                        .external_id
                        .clone()
                        .context("canonical rollout ID")
                })
                .collect::<Result<Vec<_>>>()?;
            ids.sort();
            assert_eq!(
                ids, expected_ids,
                "recovery must retain the ordinary scan identity"
            );
        }
    }
    Ok(())
}

#[test]
fn codex_sqlite_recovery_requires_opt_in_and_detects_database_only_homes() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed(A, "cedarhistory")?;
    assert!(!fixture.home.join("sessions").exists());
    fixture.run_env(None, None, &[])?;
    fixture.run_env(Some("0"), None, &[])?;
    fixture.run_env(Some("1"), None, &[A])?;
    Ok(())
}

#[test]
fn codex_sqlite_recovery_accepts_relative_homes_with_absolute_state_paths() -> Result<()> {
    let fixture = Fixture::new()?;
    let rollout = fixture.seed(A, "relativehomehistory")?;
    assert!(rollout.is_absolute());
    // The child checks default CODEX_HOME and an explicit relative ScanRoot,
    // then restores the rollout to compare each ordinary scan's identity.
    fixture.run_env_with_home(Path::new(".codex"), Some("1"), None, &[A], true)?;
    Ok(())
}

#[test]
fn codex_sqlite_recovery_preserves_identity_provenance_and_physical_order() -> Result<()> {
    let fixture = Fixture::new()?;
    let rollout = fixture.thread(A, A)?;
    // Insertion order, IDs and timestamps disagree with rollout order.
    fixture.items(
        A,
        &[
            (
                9,
                AT - 50,
                json!({"type":"agentMessage","id":"a-answer",
                "text":"cedaranswer 東京","phase":"final_answer"}),
            ),
            (
                2,
                AT + 20,
                json!({"type":"userMessage","id":"z-prompt","content":[
                    {"type":"text","text":"cedarhistory"},
                    {"type":"image","imageUrl":"opaque-image-not-searchable"}
                ]}),
            ),
        ],
    )?;
    let ctx = fixture.context();
    assert!(
        CodexConnector::new()
            .with_sqlite_recovery(false)
            .scan(&ctx)?
            .is_empty()
    );
    let connector = CodexConnector::new().with_sqlite_recovery(true);
    let conversations = connector.scan(&ctx)?;
    assert_eq!(conversations.len(), 1);
    let conversation = &conversations[0];
    assert_eq!(conversation.agent_slug, "codex");
    assert_eq!(
        conversation.external_id.as_deref(),
        Some(canonical_id(A).as_str())
    );
    assert!(
        conversation
            .title
            .as_deref()
            .is_some_and(|title| { title.starts_with("[Partial SQLite recovery]") })
    );
    assert_eq!(conversation.source_path, fixture.history.join(A));
    assert_eq!(conversation.workspace.as_deref(), Some(Path::new("/demo")));
    assert_eq!(conversation.metadata["partial"], true);
    assert_eq!(conversation.metadata["session_id"], A);
    assert_eq!(conversation.metadata["recovery"]["kind"], "codex_sqlite");
    assert_eq!(conversation.metadata["recovery"]["thread_id"], A);
    assert_eq!(conversation.metadata["recovery"]["rollout_id"], A);
    assert_eq!(
        conversation.metadata["recovery"]["rollout_path"],
        rollout.to_string_lossy().as_ref()
    );
    assert_eq!(conversation.messages.len(), 2);
    let prompt = &conversation.messages[0];
    let answer = &conversation.messages[1];
    assert_eq!(prompt.role, "user");
    assert_eq!(prompt.content, "cedarhistory");
    assert_eq!(prompt.created_at, Some(AT + 20));
    assert_eq!(prompt.extra["partial"], true);
    assert_eq!(prompt.extra["thread_id"], A);
    assert_eq!(prompt.extra["turn_id"], "turn-1");
    assert_eq!(prompt.extra["item_id"], "z-prompt");
    assert_eq!(prompt.extra["rollout_ordinal"], 2);
    assert_eq!(prompt.extra["type"], "userMessage");
    assert_eq!(answer.role, "assistant");
    assert_eq!(answer.content, "cedaranswer 東京");
    assert_eq!(answer.created_at, Some(AT - 50));
    assert_eq!(answer.extra["item_id"], "a-answer");
    assert_eq!(answer.extra["rollout_ordinal"], 9);
    assert_eq!(answer.extra["type"], "agentMessage");
    let repeated = connector.scan(&ctx)?;
    assert_eq!(
        serde_json::to_value(&repeated)?,
        serde_json::to_value(&conversations)?
    );
    let mut streamed = Vec::new();
    connector.scan_with_callback(&ctx, &mut |conversation| {
        streamed.push(conversation);
        Ok(())
    })?;
    assert_eq!(
        serde_json::to_value(streamed)?,
        serde_json::to_value(conversations)?
    );
    Ok(())
}

#[test]
fn codex_sqlite_recovery_uses_current_rollout_and_retains_logical_thread_id() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.thread(A, B)?;
    fixture.items(A, &[(1, AT, user_item("old", "revertedhistory"))])?;
    fixture.items(B, &[(8, AT + 1, user_item("current", "currenthistory"))])?;
    let conversations = CodexConnector::new()
        .with_sqlite_recovery(true)
        .scan(&fixture.context())?;
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].external_id.as_deref(),
        Some(canonical_id(B).as_str())
    );
    assert_eq!(conversations[0].metadata["session_id"], A);
    assert_eq!(conversations[0].metadata["recovery"]["thread_id"], A);
    assert_eq!(conversations[0].metadata["recovery"]["rollout_id"], B);
    assert_eq!(conversations[0].messages.len(), 1);
    assert_eq!(conversations[0].messages[0].content, "currenthistory");
    Ok(())
}

#[test]
fn codex_sqlite_recovery_never_mutates_source_databases_or_sidecars() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed(A, "readonlyhistory")?;
    let before = bundle(&fixture.home)?;
    let conversations = CodexConnector::new()
        .with_sqlite_recovery(true)
        .scan(&fixture.context())?;
    assert_eq!(conversations.len(), 1);
    assert_eq!(bundle(&fixture.home)?, before);
    assert!(!fixture.rollout(A).exists());
    Ok(())
}

#[test]
fn codex_sqlite_recovery_reads_committed_wal_without_checkpointing() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.thread(A, A)?;
    let writer = Connection::open(fixture.history.to_string_lossy().as_ref())?;
    writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")?;
    insert_item(&writer, A, 1, AT, &user_item("wal", "walhistory"))?;
    writer.close_without_checkpoint()?;
    let wal = PathBuf::from(format!("{}-wal", fixture.history.display()));
    assert!(
        fs::metadata(&wal)?.len() > 0,
        "fixture requires committed WAL frames"
    );
    let before = bundle(&fixture.home)?;
    let conversations = CodexConnector::new()
        .with_sqlite_recovery(true)
        .scan(&fixture.context())?;
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].messages[0].content, "walhistory");
    assert_eq!(bundle(&fixture.home)?, before);
    Ok(())
}

#[test]
fn codex_sqlite_recovery_defers_to_plain_and_compressed_rollouts() -> Result<()> {
    for compressed in [false, true] {
        let fixture = Fixture::new()?;
        let plain = fixture.seed(A, "stalesqlitehistory")?;
        let path = if compressed {
            plain.with_extension("jsonl.zst")
        } else {
            plain
        };
        write_rollout(&path, A, compressed)?;
        let conversations = CodexConnector::new()
            .with_sqlite_recovery(true)
            .scan(&fixture.context())?;
        assert_eq!(conversations.len(), 1, "compressed={compressed}");
        assert!(!recovered(&conversations[0]));
        let text: Vec<_> = conversations[0]
            .messages
            .iter()
            .map(|message| message.content.as_str())
            .collect();
        assert_eq!(text, ["rolloutauthority"]);
    }
    Ok(())
}

#[test]
fn codex_sqlite_recovery_defers_to_relocated_active_and_archived_rollouts() -> Result<()> {
    for stale_archived in [false, true] {
        for compressed in [false, true] {
            let fixture = Fixture::new()?;
            let active = fixture.seed(A, "stalesqlitehistory")?;
            let archived = fixture
                .home
                .join("archived_sessions")
                .join(active.file_name().context("rollout filename")?);
            let actual_plain = if stale_archived {
                fixture.set_rollout(A, &archived)?;
                active
            } else {
                archived
            };
            let actual = if compressed {
                actual_plain.with_extension("jsonl.zst")
            } else {
                actual_plain
            };
            write_rollout(&actual, A, compressed)?;
            let ctx = fixture.context();
            let ordinary = CodexConnector::new()
                .with_sqlite_recovery(false)
                .scan(&ctx)?;
            assert_eq!(ordinary.len(), 1, "ordinary relocated rollout");
            let conversations = CodexConnector::new()
                .with_sqlite_recovery(true)
                .scan(&ctx)?;
            assert_eq!(
                conversations.len(),
                1,
                "stale_archived={stale_archived}, compressed={compressed}"
            );
            assert!(!recovered(&conversations[0]));
            assert_eq!(conversations[0].external_id, ordinary[0].external_id);
            assert_eq!(conversations[0].source_path, actual);
            assert_eq!(conversations[0].messages.len(), 1);
            assert_eq!(conversations[0].messages[0].content, "rolloutauthority");
        }
    }
    Ok(())
}

#[test]
fn codex_sqlite_recovery_respects_excluded_relocated_rollouts() -> Result<()> {
    for stale_archived in [false, true] {
        for compressed in [false, true] {
            let fixture = Fixture::new()?;
            let active = fixture.seed(A, "excludedrelocatedhistory")?;
            let archived = fixture
                .home
                .join("archived_sessions")
                .join(active.file_name().context("rollout filename")?);
            let actual_plain = if stale_archived {
                fixture.set_rollout(A, &archived)?;
                active
            } else {
                archived
            };
            let actual = if compressed {
                actual_plain.with_extension("jsonl.zst")
            } else {
                actual_plain
            };
            write_rollout(&actual, A, compressed)?;
            fixture.run_env(Some("1"), Some(&actual), &[])?;
            fs::remove_file(&actual)?;
            // An exclusion still applies after its physical file is removed.
            fixture.run_env(Some("1"), Some(&actual), &[])?;
        }
    }
    Ok(())
}

#[test]
fn codex_sqlite_recovery_does_not_replace_present_but_invalid_rollouts() -> Result<()> {
    for compressed in [false, true] {
        let fixture = Fixture::new()?;
        let plain = fixture.seed(A, "mustnotrescue")?;
        let path = if compressed {
            plain.with_extension("jsonl.zst")
        } else {
            plain
        };
        fs::create_dir_all(path.parent().context("rollout parent")?)?;
        fs::write(&path, b"neither rollout JSON nor a zstd frame\n")?;
        let mut delivered = Vec::new();
        // Rejection or skipping by the primary parser is not confirmed absence.
        let _result = CodexConnector::new()
            .with_sqlite_recovery(true)
            .scan_with_callback(&fixture.context(), &mut |conversation| {
                delivered.push(conversation);
                Ok(())
            });
        assert!(
            delivered
                .iter()
                .all(|conversation| !recovered(conversation))
        );
        assert!(delivered.iter().all(|conversation| {
            conversation
                .messages
                .iter()
                .all(|message| !message.content.contains("mustnotrescue"))
        }));
    }
    Ok(())
}

#[test]
#[cfg(unix)]
fn codex_sqlite_recovery_does_not_treat_dangling_rollout_links_as_absence() -> Result<()> {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new()?;
    let path = fixture.seed(A, "mustnotrescue")?;
    fs::create_dir_all(path.parent().context("rollout parent")?)?;
    symlink(fixture.root.path().join("missing-target"), &path)?;
    let mut delivered = Vec::new();
    let _result = CodexConnector::new()
        .with_sqlite_recovery(true)
        .scan_with_callback(&fixture.context(), &mut |conversation| {
            delivered.push(conversation);
            Ok(())
        });
    assert!(
        delivered
            .iter()
            .all(|conversation| !recovered(conversation))
    );
    Ok(())
}

#[test]
#[cfg(unix)]
fn codex_sqlite_recovery_rejects_nested_directory_links_with_existing_descendants() -> Result<()> {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new()?;
    let original = fixture.seed(A, "nestedlinkhistory")?;
    let outside = fixture.root.path().join("outside");
    fs::create_dir_all(outside.join("existing"))?;
    fs::create_dir_all(fixture.home.join("sessions"))?;
    let link = fixture.home.join("sessions/link");
    symlink(&outside, &link)?;
    let redirected = link
        .join("existing")
        .join(original.file_name().context("rollout filename")?);
    fixture.set_rollout(A, &redirected)?;
    // The nearest existing parent looks like a normal directory. Recovery
    // must inspect the earlier link rather than treating that as absence.
    assert!(fs::symlink_metadata(redirected.parent().context("redirected parent")?)?.is_dir());
    assert!(!redirected.exists());
    let before = bundle(&fixture.home)?;
    let conversations = CodexConnector::new()
        .with_sqlite_recovery(true)
        .scan(&fixture.context())?;
    assert!(conversations.is_empty());
    assert_eq!(bundle(&fixture.home)?, before);
    Ok(())
}

#[test]
fn codex_sqlite_recovery_does_not_widen_explicit_session_or_file_roots() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = fixture.seed(A, "outofscopehistory")?;
    for root in [
        fixture.home.join("sessions"),
        fixture.home.join("sessions/2026/01/01"),
        path,
        fixture.history.clone(),
        fixture.state.clone(),
    ] {
        let conversations = CodexConnector::new()
            .with_sqlite_recovery(true)
            .scan(&fixture.context_for(root.clone()))?;
        assert!(
            conversations.is_empty(),
            "scope widened: {}",
            root.display()
        );
    }
    Ok(())
}

#[test]
fn codex_sqlite_recovery_honors_admission_veto_and_failed_delivery() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed(A, "admissionhistory")?;
    let connector = CodexConnector::new().with_sqlite_recovery(true);
    let ctx = fixture.context();
    let expected_source = fixture.history.join(A);
    // Raw discovery must not capture a whole DB containing excluded threads.
    assert!(connector.discover_source_files(&ctx)?.is_empty());
    let mut visited = 0;
    let mut admit = |source: &DiscoveredSourceFile| {
        assert_eq!(source.source_path, expected_source);
        visited += 1;
        false
    };
    let mut vetoed_completions = 0;
    let mut vetoed_deliveries = 0;
    let mut complete = |_: &SourceCompletion| {
        vetoed_completions += 1;
        Ok(())
    };
    connector.scan_with_source_boundaries(
        &ctx,
        &mut SourceScanHooks {
            should_scan_source: Some(&mut admit),
            on_source_complete: Some(&mut complete),
        },
        &mut |_| {
            vetoed_deliveries += 1;
            Ok(())
        },
    )?;
    assert_eq!(visited, 1);
    assert_eq!(vetoed_completions, 0, "vetoed source cannot complete");
    assert_eq!(vetoed_deliveries, 0, "vetoed source cannot emit");
    let mut completed = 0;
    let mut complete = |_: &SourceCompletion| {
        completed += 1;
        Ok(())
    };
    let error = connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut complete),
            },
            &mut |_| anyhow::bail!("recovery sink failed"),
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("recovery sink failed"));
    assert_eq!(completed, 0, "failed delivery cannot advance completion");
    Ok(())
}

#[test]
fn codex_sqlite_recovery_stops_after_a_rollout_callback_failure() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = fixture.seed(A, "stalesqlitehistory")?;
    fixture.seed(B, "recoverymustwait")?;
    write_rollout(&path, A, false)?;
    let mut delivered = 0;
    let error = CodexConnector::new()
        .with_sqlite_recovery(true)
        .scan_with_callback(&fixture.context(), &mut |conversation| {
            assert!(!recovered(&conversation));
            delivered += 1;
            anyhow::bail!("rollout sink failed")
        })
        .unwrap_err();
    assert_eq!(delivered, 1);
    assert!(format!("{error:#}").contains("rollout sink failed"));
    Ok(())
}

#[test]
fn codex_sqlite_recovery_reports_present_but_incompatible_schemas() -> Result<()> {
    for history in [false, true] {
        let fixture = Fixture::new()?;
        fixture.seed(A, "schemavalidation")?;
        let (path, table, sql) = if history {
            (
                &fixture.history,
                "thread_items",
                "ALTER TABLE thread_items RENAME TO unrelated",
            )
        } else {
            (
                &fixture.state,
                "threads",
                "ALTER TABLE threads RENAME TO unrelated",
            )
        };
        let conn = Connection::open(path.to_string_lossy().as_ref())?;
        conn.execute(sql)?;
        conn.close()?;
        let before = bundle(&fixture.home)?;
        let error = CodexConnector::new()
            .with_sqlite_recovery(true)
            .scan(&fixture.context())
            .unwrap_err();
        assert!(
            format!("{error:#}").contains(table),
            "actionable schema error: {error:#}"
        );
        assert_eq!(bundle(&fixture.home)?, before);
    }
    Ok(())
}

#[test]
fn codex_sqlite_recovery_does_not_sweep_orphan_projection_rows() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed(A, "knownthread")?;
    fixture.items(B, &[(1, AT, user_item("orphan", "orphanedhistory"))])?;
    let conversations = CodexConnector::new()
        .with_sqlite_recovery(true)
        .scan(&fixture.context())?;
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].external_id.as_deref(),
        Some(canonical_id(A).as_str())
    );
    assert_eq!(conversations[0].metadata["session_id"], A);
    assert_eq!(conversations[0].messages[0].content, "knownthread");
    Ok(())
}

#[test]
fn codex_sqlite_recovery_respects_excluded_absent_rollouts_and_databases() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = fixture.seed(A, "privatehistory")?;
    fixture.seed(B, "publichistory")?;
    for excluded in [&path, &path.with_extension("jsonl.zst")] {
        fixture.run_env(Some("1"), Some(excluded), &[B])?;
    }
    for excluded in [
        &fixture.state,
        &fixture.history,
        &fixture.home.join("sessions"),
    ] {
        fixture.run_env(Some("1"), Some(excluded), &[])?;
    }
    Ok(())
}

#[test]
fn codex_sqlite_recovery_pages_through_all_threads() -> Result<()> {
    let fixture = Fixture::new()?;
    let state = Connection::open(fixture.state.to_string_lossy().as_ref())?;
    let history = Connection::open(fixture.history.to_string_lossy().as_ref())?;
    let mut expected = Vec::new();
    // Deliberately disagree with id ordering and cross two 32-row boundaries.
    for number in (1..=67).rev() {
        let id = format!("019b76da-a800-7000-8000-{number:012}");
        state.execute_compat(
            "INSERT INTO threads (id,cwd,source,rollout_path) VALUES (?,?,?,?)",
            params![
                id.as_str(),
                "/demo",
                "cli",
                fixture.rollout(&id).to_string_lossy().as_ref()
            ],
        )?;
        insert_item(&history, &id, 1, AT, &user_item("prompt", &id))?;
        expected.push(id);
    }
    state.close()?;
    history.close()?;
    expected.sort();
    let conversations = CodexConnector::new()
        .with_sqlite_recovery(true)
        .scan(&fixture.context())?;
    let actual: Vec<_> = conversations
        .iter()
        .map(|conversation| {
            let id = conversation.metadata["session_id"]
                .as_str()
                .expect("preserved native thread ID")
                .to_owned();
            assert_eq!(
                conversation.external_id.as_deref(),
                Some(canonical_id(&id).as_str())
            );
            assert_eq!(conversation.messages.len(), 1);
            assert_eq!(conversation.messages[0].content, id);
            id
        })
        .collect();
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn codex_sqlite_recovery_keeps_equal_ordinals_across_item_pages() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.thread(A, A)?;
    let conn = Connection::open(fixture.history.to_string_lossy().as_ref())?;
    // The issue's minimal table does not declare the production ordinal
    // uniqueness index. A repeated ordinal must not lose the next page.
    conn.execute("DROP INDEX idx_thread_items_page")?;
    let mut expected = Vec::new();
    for number in 0..70 {
        let text = format!("equalordinalitem{number}");
        let id = format!("item-{:03}", 69 - number);
        insert_item(&conn, A, 7, AT - number, &user_item(&id, &text))?;
        expected.push(text);
    }
    conn.close()?;
    let conversations = CodexConnector::new()
        .with_sqlite_recovery(true)
        .scan(&fixture.context())?;
    assert_eq!(conversations.len(), 1);
    let actual: Vec<_> = conversations[0]
        .messages
        .iter()
        .map(|message| {
            assert_eq!(message.extra["rollout_ordinal"], 7);
            message.content.clone()
        })
        .collect();
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn codex_sqlite_recovery_rechecks_rollout_precedence_after_source_admission() -> Result<()> {
    for compressed in [false, true] {
        let fixture = Fixture::new()?;
        let plain = fixture.seed(A, "mustnotovertakerollout")?;
        let path = if compressed {
            plain.with_extension("jsonl.zst")
        } else {
            plain
        };
        let mut admitted = 0;
        let mut complete_count = 0;
        let mut recovery_deliveries = 0;
        let mut admit = |_: &DiscoveredSourceFile| {
            admitted += 1;
            write_rollout(&path, A, compressed).expect("materialize authoritative rollout");
            true
        };
        let mut complete = |_: &SourceCompletion| {
            complete_count += 1;
            Ok(())
        };
        let connector = CodexConnector::new().with_sqlite_recovery(true);
        connector.scan_with_source_boundaries(
            &fixture.context(),
            &mut SourceScanHooks {
                should_scan_source: Some(&mut admit),
                on_source_complete: Some(&mut complete),
            },
            &mut |_| {
                recovery_deliveries += 1;
                Ok(())
            },
        )?;
        assert_eq!(admitted, 1);
        assert_eq!(complete_count, 0);
        assert_eq!(recovery_deliveries, 0, "new rollout must suppress recovery");
        let next = connector.scan(&fixture.context())?;
        assert_eq!(next.len(), 1);
        assert!(!recovered(&next[0]));
        assert_eq!(next[0].messages[0].content, "rolloutauthority");
    }
    Ok(())
}

#[test]
fn codex_sqlite_recovery_does_not_publish_empty_or_opaque_threads() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.thread(A, A)?;
    fixture.thread(B, B)?;
    fixture.items(
        B,
        &[
            (1, AT, user_item("blank", " \n\t ")),
            (2, AT, json!({"type":"agentMessage","id":"empty","text":""})),
            (
                3,
                AT,
                json!({"type":"userMessage","id":"image","content":[
                    {"type":"localImage","path":"private-image-path"}
                ]}),
            ),
            (
                4,
                AT,
                json!({"type":"futurePayload","id":"opaque","text":"opaque-secret"}),
            ),
        ],
    )?;
    let connector = CodexConnector::new().with_sqlite_recovery(true);
    assert!(connector.scan(&fixture.context())?.is_empty());
    let mut completions = Vec::new();
    let mut empty_deliveries = 0;
    let mut complete = |done: &SourceCompletion| {
        assert_eq!(done.conversations_emitted, 0);
        completions.push(done.source.source_path.clone());
        Ok(())
    };
    connector.scan_with_source_boundaries(
        &fixture.context(),
        &mut SourceScanHooks {
            should_scan_source: None,
            on_source_complete: Some(&mut complete),
        },
        &mut |_| {
            empty_deliveries += 1;
            Ok(())
        },
    )?;
    assert_eq!(
        empty_deliveries, 0,
        "empty or opaque thread cannot create a conversation"
    );
    assert_eq!(
        completions,
        [fixture.history.join(A), fixture.history.join(B)]
    );
    Ok(())
}

#[test]
fn codex_sqlite_recovery_reports_unusable_source_metadata_without_delivery() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed(A, "metadatamustbeverified")?;
    let connector = CodexConnector::new().with_sqlite_recovery(true);
    let valid = connector.scan(&fixture.context())?;
    anyhow::ensure!(
        matches!(valid.as_slice(), [only] if recovered(only)),
        "the intact fixture must deliver a recovered conversation"
    );

    // Reopening the fixture to seed it can leave a WAL even after close.
    // Preserve that file outside this private home before testing a directory
    // at the same path. The failure must come from the scan, not create_dir.
    let invalid_sidecar = fixture.home.join("thread_history_1.sqlite-wal");
    if invalid_sidecar.try_exists()? {
        fs::rename(
            &invalid_sidecar,
            fixture.root.path().join("saved-history-wal"),
        )?;
    }
    fs::create_dir(&invalid_sidecar)?;
    let before = bundle(&fixture.home)?;
    let mut delivered = 0;
    let error = connector
        .scan_with_callback(&fixture.context(), &mut |_| {
            delivered += 1;
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, 0);
    assert!(format!("{error:#}").contains("thread_history_1.sqlite-wal"));
    assert!(invalid_sidecar.is_dir());
    assert_eq!(bundle(&fixture.home)?, before);
    Ok(())
}

#[test]
fn codex_sqlite_recovery_reads_stock_sqlite_sources_without_modifying_them() -> Result<()> {
    let root = TempDir::new()?;
    let home = root.path().join(".codex");
    fs::create_dir_all(&home)?;
    // Construct external-app databases with CPython's stock SQLite, without
    // admitting them through a FrankenSQLite writer before the recovery read.
    let script = r#"
import json, sqlite3, sys
from pathlib import Path
home, uid = Path(sys.argv[1]), sys.argv[2]
state = sqlite3.connect(home / 'state_5.sqlite')
state.execute('CREATE TABLE threads(id TEXT PRIMARY KEY, cwd TEXT, source TEXT, rollout_path TEXT)')
state.execute('INSERT INTO threads VALUES(?,?,?,?)',
              (uid, '/demo', 'cli', f'sessions/2026/01/01/rollout-2026-01-01T00-00-00-{uid}.jsonl'))
state.commit()
state.close()
history = sqlite3.connect(home / 'thread_history_1.sqlite')
history.execute('CREATE TABLE thread_items(thread_id TEXT, turn_id TEXT, item_id TEXT, '
                'rollout_ordinal INTEGER, created_at_ms INTEGER, item_json TEXT)')
items = [dict(type='userMessage', id='prompt', content=[dict(type='text', text='stocksqlitehistory')]),
         dict(type='agentMessage', id='answer', text='stocksqliteanswer')]
for ordinal, item in enumerate(items, 1):
    history.execute('INSERT INTO thread_items VALUES(?,?,?,?,?,?)',
                    (uid, 'turn-1', item['id'], ordinal, 1767225600000, json.dumps(item)))
history.commit()
history.close()
"#;
    let script_path = root.path().join("create_codex_sqlite_fixture.py");
    fs::write(&script_path, script)?;
    let output = match Command::new("python3")
        .arg(&script_path)
        .arg(&home)
        .arg(A)
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("SKIP stock SQLite interoperability: python3 is unavailable");
            return Ok(());
        }
        Err(error) => return Err(error).context("create stock SQLite fixture"),
    };
    anyhow::ensure!(
        output.status.success(),
        "stock SQLite fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let before = bundle(&home)?;
    let context = ScanContext::with_roots(
        root.path().join("archive"),
        vec![ScanRoot::local(home.clone())],
        None,
    );
    let conversations = CodexConnector::new()
        .with_sqlite_recovery(true)
        .scan(&context)?;
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].external_id.as_deref(),
        Some(canonical_id(A).as_str())
    );
    assert_eq!(conversations[0].metadata["session_id"], A);
    let content: Vec<_> = conversations[0]
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(content, ["stocksqlitehistory", "stocksqliteanswer"]);
    assert_eq!(bundle(&home)?, before);
    Ok(())
}

/// The recovery opens FrankenSQLite on the connector's scan thread. This repo's
/// cargo config gives everything cargo launches a 128 MiB RUST_MIN_STACK, which
/// hid the bug: without it, a debug `cass index --full` with the opt-in
/// overflowed that thread's default stack and aborted (exit 134) in both scan
/// modes, leaving the recovered thread unsearchable.
#[test]
fn codex_sqlite_recovery_indexes_through_the_cli_without_a_raised_stack() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.seed(A, "cedarhistory")?;
    let root = fixture.root.path();
    for streaming in ["1", "0"] {
        let data = root.join(format!("archive-streaming-{streaming}"));
        let run = |args: &[&str]| -> Result<std::process::Output> {
            let mut command = assert_cmd::Command::new(assert_cmd::cargo::cargo_bin!("cass"));
            // No inherited RUST_MIN_STACK: the shipped binary never has one.
            command.env_clear();
            for key in ["PATH", "SystemRoot", "WINDIR"] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            command
                .current_dir(root)
                .env("HOME", root)
                .env("USERPROFILE", root)
                .env("XDG_CONFIG_HOME", root.join(".config"))
                .env("XDG_DATA_HOME", root.join(".local/share"))
                .env("XDG_CACHE_HOME", root.join(".cache"))
                .env("APPDATA", root.join("AppData/Roaming"))
                .env("LOCALAPPDATA", root.join("AppData/Local"))
                .env("CODEX_HOME", &fixture.home)
                .env("CASS_CODEX_SQLITE_RECOVERY", "1")
                .env("CASS_STREAMING_INDEX", streaming)
                .env("CASS_IGNORE_SOURCES_CONFIG", "1")
                .env("CASS_AUTO_REFRESH", "0")
                .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
                .env("NO_COLOR", "1")
                .args(args)
                .arg("--data-dir")
                .arg(&data)
                .timeout(std::time::Duration::from_secs(240));
            Ok(command.output()?)
        };
        let index = run(&["index", "--full", "--json"])?;
        anyhow::ensure!(
            index.status.success(),
            "streaming={streaming}: index {:?}\nstderr:\n{}",
            index.status,
            String::from_utf8_lossy(&index.stderr),
        );
        let search = run(&[
            "search",
            "cedarhistory",
            "--mode",
            "lexical",
            "--json",
            "--no-daemon",
        ])?;
        anyhow::ensure!(
            search.status.success(),
            "streaming={streaming}: search {:?}\nstderr:\n{}",
            search.status,
            String::from_utf8_lossy(&search.stderr),
        );
        let result: Value = serde_json::from_slice(&search.stdout)?;
        let hits = result["hits"].as_array().context("search hits")?;
        anyhow::ensure!(
            !hits.is_empty(),
            "streaming={streaming}: the recovered thread is not searchable"
        );
    }
    Ok(())
}

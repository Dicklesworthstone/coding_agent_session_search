//! GH #549: Bonsai desktop sessions, read through the real `cass` binary.
//! Bonsai keeps one Pi durable-harness SQLite database per session under the
//! platform configuration folder. The store is built with the durable-harness
//! tables at Bonsai's location; its records are generated fixtures in the shape
//! the issue describes, not a user's data.
//!
//! Unix only: on Windows the configuration folder comes from the shell's known
//! folders, which a test cannot point at a temporary home.
#![cfg(unix)]

use coding_agent_search::franken_sync::Connection;
use coding_agent_search::franken_sync::compat::ConnectionExt;
use coding_agent_search::franken_sync::params;
use coding_agent_search::raw_mirror::{RawMirrorCaptureInput, capture_source_file};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// The durable-harness tables (`storage/sqlite/migrations.ts`).
const SCHEMA: &[&str] = &[
    "CREATE TABLE durable_schema (singleton INTEGER PRIMARY KEY CHECK (singleton = 1), version INTEGER NOT NULL CHECK (version >= 0)) STRICT",
    "CREATE TABLE durable_metadata (singleton INTEGER PRIMARY KEY CHECK (singleton = 1), next_id TEXT NOT NULL, next_seq INTEGER NOT NULL) STRICT",
    "CREATE TABLE record_ids (id INTEGER PRIMARY KEY, record_type TEXT NOT NULL) STRICT",
    "CREATE TABLE conversations (id INTEGER PRIMARY KEY, owner_conversation_id INTEGER, owner_task_id INTEGER, record TEXT NOT NULL CHECK (json_valid(record))) STRICT",
    "CREATE TABLE entries (id INTEGER PRIMARY KEY, conversation_id INTEGER NOT NULL, head INTEGER, commit_seq INTEGER NOT NULL, record TEXT NOT NULL CHECK (json_valid(record))) STRICT",
    "CREATE TABLE tasks (id INTEGER PRIMARY KEY, conversation_id INTEGER NOT NULL, kind TEXT NOT NULL, status TEXT NOT NULL, abort_requested INTEGER NOT NULL, background INTEGER NOT NULL, record TEXT NOT NULL) STRICT",
    "CREATE TABLE submissions (id INTEGER PRIMARY KEY, conversation_id INTEGER NOT NULL, request_id TEXT, status TEXT NOT NULL, record TEXT NOT NULL) STRICT",
    "CREATE TABLE documents (id INTEGER PRIMARY KEY, kind TEXT NOT NULL, family INTEGER NOT NULL, key_value TEXT NOT NULL, scope_kind TEXT NOT NULL, owner_id INTEGER NOT NULL, created_at INTEGER NOT NULL, retired_at INTEGER, record TEXT NOT NULL CHECK (json_valid(record))) STRICT",
    "CREATE TABLE document_revisions (document_id INTEGER NOT NULL, seq INTEGER NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('base', 'delta')), version INTEGER NOT NULL, content TEXT NOT NULL CHECK (json_valid(content)), PRIMARY KEY (document_id, seq)) STRICT",
];

const STORE_TIME: i64 = 1_767_600_000_000;

/// `<config>/Bonsai/config/agent/sessions/<session-dir>/<stamp>_<uuid>.sqlite`.
fn store_path(home: &Path) -> PathBuf {
    let config = if cfg!(target_os = "macos") {
        home.join("Library/Application Support")
    } else {
        home.join(".config")
    };
    config
        .join("Bonsai/config/agent/sessions")
        .join("--work-bonsai-repo--")
        .join("2026-01-02T03-04-05-678Z_01234567-89ab-4cde-8f01-23456789abcd.sqlite")
}

/// One session: injected context, a prompt and a reply, and a session
/// document whose name and working folder changed after it was created.
fn write_store(path: &Path, schema_version: i64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let conn = Connection::open(path.to_string_lossy().as_ref()).unwrap();
    for statement in SCHEMA {
        conn.execute(statement).unwrap();
    }
    conn.execute_compat(
        "INSERT INTO durable_schema (singleton, version) VALUES (1, ?1)",
        params![schema_version],
    )
    .unwrap();
    conn.execute_compat(
        "INSERT INTO conversations (id, owner_conversation_id, owner_task_id, record) VALUES (1, NULL, NULL, ?1)",
        params![json!({"id": 1}).to_string()],
    )
    .unwrap();
    let session = json!({"id": 20, "kind": "kay.session", "scope": {"kind": "session"}});
    conn.execute_compat(
        "INSERT INTO documents (id, kind, family, key_value, scope_kind, owner_id, created_at, retired_at, record) \
         VALUES (20, '\"kay.session\"', 0, '', 'session', 0, 1, NULL, ?1)",
        params![session.to_string()],
    )
    .unwrap();
    let revisions = [
        (
            1_i64,
            "base",
            json!({"name": "Original name", "cwd": "/work/bonsai-repo"}),
        ),
        (
            2,
            "delta",
            json!([["s", ["name"], "Bonsai renamed session"]]),
        ),
        (3, "delta", json!([["s", ["cwd"], "/work/bonsai-moved"]])),
    ];
    for (seq, kind, content) in revisions {
        conn.execute_compat(
            "INSERT INTO document_revisions (document_id, seq, kind, version, content) VALUES (20, ?1, ?2, 1, ?3)",
            params![seq, kind.to_string(), content.to_string()],
        )
        .unwrap();
    }
    let entries = [
        (
            10_i64,
            "kay.context-message",
            json!({"role": "user", "content": "bonsaiprobeprimer", "timestamp": STORE_TIME}),
        ),
        (
            11,
            "pi.user",
            json!({"role": "user", "content": "bonsaiprobequestion", "timestamp": STORE_TIME + 1}),
        ),
        (
            12,
            "pi.assistant",
            json!({"role": "assistant", "content": [{"type": "text", "text": "bonsaiprobeanswer"}],
                   "api": "anthropic-messages", "provider": "anthropic", "model": "claude-x",
                   "usage": {"input": 3, "output": 2, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 5},
                   "stopReason": "stop", "timestamp": STORE_TIME + 2}),
        ),
    ];
    for (commit, (id, kind, message)) in (3_i64..).zip(entries) {
        let record = json!({"id": id, "conversationId": 1, "kind": kind, "model": [message]});
        conn.execute_compat(
            "INSERT INTO entries (id, conversation_id, head, commit_seq, record) VALUES (?1, 1, NULL, ?2, ?3)",
            params![id, commit, record.to_string()],
        )
        .unwrap();
    }
}

fn cass(home: &Path, data: &Path) -> assert_cmd::Command {
    let mut command = assert_cmd::Command::new(assert_cmd::cargo::cargo_bin!("cass"));
    command
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("CASS_DATA_DIR", data)
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CASS_AUTO_REFRESH", "0")
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("RUST_MIN_STACK", "134217728")
        .current_dir(home)
        .timeout(std::time::Duration::from_secs(180));
    command
}

fn json_output(command: &mut assert_cmd::Command) -> Value {
    let output = command.assert().success().get_output().stdout.clone();
    serde_json::from_slice(&output).unwrap()
}

/// `--agent bonsai` hits for `needle`, as `(title, workspace, content)`.
fn hits(home: &Path, data: &Path, needle: &str) -> Vec<(String, String, String)> {
    let result = json_output(cass(home, data).args([
        "search",
        needle,
        "--agent",
        "bonsai",
        "--mode",
        "lexical",
        "--json",
        "--no-maintenance",
        "--timeout",
        "10000",
    ]));
    result["hits"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|hit| {
            let text = |key: &str| hit[key].as_str().unwrap_or_default().to_owned();
            (text("title"), text("workspace"), text("content"))
        })
        .collect()
}

fn conversations(home: &Path, data: &Path, agent: &str) -> Value {
    let stats = json_output(cass(home, data).args(["stats", "--json"]));
    stats["by_agent"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["agent"] == agent)
        .map_or(Value::Null, |row| row["count"].clone())
}

/// Runs `cass index --full --json`; returns the Bonsai connector diagnostics
/// and source summary.
fn index_full(home: &Path, data: &Path) -> (Vec<Value>, Value) {
    let report =
        json_output(cass(home, data).args(["index", "--full", "--json", "--no-progress-events"]));
    let stats = &report["indexing_stats"];
    let diagnostics = stats["connector_diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|diagnostic| diagnostic["provider"] == "bonsai")
        .cloned()
        .collect();
    (diagnostics, stats["connector_summary"]["bonsai"].clone())
}

#[test]
fn a_bonsai_session_is_indexed_as_bonsai_with_its_renamed_title_and_moved_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let data = tmp.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let store = store_path(&home);
    write_store(&store, 2);
    let before = fs::read(&store).unwrap();

    let (diagnostics, summary) = index_full(&home, &data);
    assert_eq!(diagnostics, Vec::<Value>::new(), "a readable store");
    assert_eq!(summary["indexed"], 1, "{summary}");
    assert_eq!(conversations(&home, &data, "bonsai"), 1);
    // The Pi durable reader leaves Bonsai's databases to the Bonsai reader.
    assert_eq!(conversations(&home, &data, "pi_durable"), Value::Null);

    let answer = hits(&home, &data, "bonsaiprobeanswer");
    let found = answer
        .iter()
        .find(|(_, _, content)| content.contains("bonsaiprobeanswer"));
    assert!(found.is_some(), "{answer:?}");
    let (title, workspace, _) = found.unwrap();
    assert_eq!(title, "Bonsai renamed session", "{answer:?}");
    assert_eq!(workspace, "/work/bonsai-moved", "{answer:?}");
    for needle in ["bonsaiprobequestion", "bonsaiprobeprimer"] {
        let found = hits(&home, &data, needle);
        assert!(
            found.iter().any(|(_, _, content)| content.contains(needle)),
            "{needle}: {found:?}"
        );
    }
    assert_eq!(
        fs::read(&store).unwrap(),
        before,
        "the reader mutated the store"
    );
}

#[test]
fn a_bonsai_store_is_not_raw_mirrored() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_path(tmp.path());
    write_store(&store, 2);
    let data = tmp.path().join("capture-data");
    for suffix in ["", "-wal", "-shm"] {
        let source = PathBuf::from(format!("{}{suffix}", store.display()));
        let result = capture_source_file(RawMirrorCaptureInput {
            data_dir: &data,
            provider: "bonsai",
            source_id: "fixture",
            origin_kind: "local",
            origin_host: None,
            source_path: &source,
            db_links: &[],
        });
        assert!(result.is_err(), "{suffix:?} was captured");
        let error = result.unwrap_err().to_string();
        assert!(error.contains("disabled_sensitive_container"), "{error}");
    }
    assert!(!data.exists(), "denial must precede mirror initialization");
}

#[test]
fn a_bonsai_store_in_a_newer_format_is_reported_not_indexed() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let data = tmp.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let store = store_path(&home);
    write_store(&store, 4);
    let before = fs::read(&store).unwrap();

    let (diagnostics, summary) = index_full(&home, &data);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic["failure_kind"], "unsupported-store-format");
    assert_eq!(diagnostic["disposition"], "skipped");
    assert_eq!(
        diagnostic["source_path"],
        store.display().to_string(),
        "{diagnostic}"
    );
    let detail = diagnostic["detail"].as_str().unwrap_or_default();
    assert!(
        detail.starts_with("unsupported_version: ") && detail.contains("durable schema version 4"),
        "{diagnostic}"
    );
    assert_eq!(summary["skipped"], 1, "{summary}");
    assert_eq!(summary["indexed"], 0, "{summary}");
    assert_eq!(conversations(&home, &data, "bonsai"), Value::Null);
    assert!(hits(&home, &data, "bonsaiprobeanswer").is_empty());
    assert_eq!(fs::read(&store).unwrap(), before, "the store was modified");
}

#[test]
fn a_corrupt_bonsai_store_does_not_hide_a_readable_one() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let data = tmp.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let store = store_path(&home);
    write_store(&store, 2);
    let corrupt = store
        .parent()
        .unwrap()
        .with_file_name("--work-other--")
        .join("2026-01-03T03-04-05-678Z_89abcdef-0123-4567-89ab-cdef01234567.sqlite");
    fs::create_dir_all(corrupt.parent().unwrap()).unwrap();
    fs::write(
        &corrupt,
        b"bonsaiprobecorrupt: these bytes are not a SQLite database",
    )
    .unwrap();

    // Whether cass reports the unreadable store is the diagnostics' concern;
    // here the readable session must still be indexed, and nothing from the
    // corrupt file may be.
    let output = cass(&home, &data)
        .args(["index", "--full", "--json", "--no-progress-events"])
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&output.stdout);
    assert_eq!(conversations(&home, &data, "bonsai"), 1, "{report}");
    let answer = hits(&home, &data, "bonsaiprobeanswer");
    assert!(
        answer
            .iter()
            .any(|(_, _, content)| content.contains("bonsaiprobeanswer")),
        "{answer:?} {report}"
    );
    assert!(hits(&home, &data, "bonsaiprobecorrupt").is_empty());
}

#[test]
fn two_bonsai_sessions_in_one_project_folder_are_two_conversations() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let data = tmp.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let store = store_path(&home);
    write_store(&store, 2);
    // A second session beside the first. Its conversation is also number 1
    // inside its store, and the folder is the same, so neither the number nor
    // the folder may serve as the session's identity. Its prompt differs, so
    // it is not a copy of the first.
    let second = store
        .with_file_name("2026-01-04T03-04-05-678Z_fedcba98-7654-4321-8fed-cba987654321.sqlite");
    write_store(&second, 2);
    let conn = Connection::open(second.to_string_lossy().as_ref()).unwrap();
    let prompt = json!({"id": 11, "conversationId": 1, "kind": "pi.user",
        "model": [{"role": "user", "content": "bonsaiprobesecondquestion", "timestamp": STORE_TIME + 1}]});
    conn.execute_compat(
        "UPDATE entries SET record = ?1 WHERE id = 11",
        params![prompt.to_string()],
    )
    .unwrap();
    drop(conn);

    let (diagnostics, summary) = index_full(&home, &data);
    assert_eq!(diagnostics, Vec::<Value>::new(), "two readable stores");
    assert_eq!(summary["indexed"], 2, "{summary}");
    assert_eq!(conversations(&home, &data, "bonsai"), 2);
    for needle in ["bonsaiprobequestion", "bonsaiprobesecondquestion"] {
        let found = hits(&home, &data, needle);
        assert!(
            found.iter().any(|(_, _, content)| content.contains(needle)),
            "{needle}: {found:?}"
        );
    }
}

#[test]
fn a_reply_only_in_the_wal_of_a_live_bonsai_session_joins_its_conversation() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let data = tmp.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let store = store_path(&home);
    write_store(&store, 2);
    let (_, summary) = index_full(&home, &data);
    assert_eq!(summary["indexed"], 1, "{summary}");

    // Bonsai keeps its writer open: a later reply is committed to the WAL and
    // not checkpointed into the database while cass indexes.
    let writer = Connection::open(store.to_string_lossy().as_ref()).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")
        .unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let reply = json!({"id": 13, "conversationId": 1, "kind": "pi.assistant",
        "model": [{"role": "assistant", "content": [{"type": "text", "text": "bonsaiprobelatereply"}],
                   "api": "anthropic-messages", "provider": "anthropic", "model": "claude-x",
                   "usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 2},
                   "stopReason": "stop", "timestamp": now}]});
    writer
        .execute_compat(
            "INSERT INTO entries (id, conversation_id, head, commit_seq, record) VALUES (13, 1, NULL, 6, ?1)",
            params![reply.to_string()],
        )
        .unwrap();
    let wal = store.with_extension("sqlite-wal");
    let database = fs::read(&store).unwrap();
    let log = fs::read(&wal).unwrap();
    assert!(log.len() > 32, "the reply is in the WAL");

    json_output(cass(&home, &data).args(["index", "--json", "--no-progress-events"]));
    let late = hits(&home, &data, "bonsaiprobelatereply");
    assert!(
        late.iter()
            .any(|(_, _, content)| content.contains("bonsaiprobelatereply")),
        "{late:?}"
    );
    assert_eq!(
        conversations(&home, &data, "bonsai"),
        1,
        "the reply joins its conversation"
    );
    assert_eq!(
        fs::read(&store).unwrap(),
        database,
        "cass wrote to the database"
    );
    assert_eq!(fs::read(&wal).unwrap(), log, "cass wrote to the WAL");
    drop(writer);
}

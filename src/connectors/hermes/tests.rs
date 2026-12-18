use super::*;
use crate::franken_sync::compat::ConnectionExt;
use crate::franken_sync::{Connection, params};
use std::fs;
use tempfile::TempDir;

fn create_hermes_db(path: &Path) -> Connection {
    let conn = Connection::open(path.to_string_lossy().as_ref()).expect("open hermes db");
    conn.execute(
        "CREATE TABLE sessions (
            id TEXT PRIMARY KEY,
            source TEXT,
            model TEXT,
            title TEXT,
            parent_session_id TEXT,
            started_at REAL,
            ended_at REAL,
            end_reason TEXT,
            message_count INTEGER,
            tool_call_count INTEGER,
            input_tokens INTEGER,
            output_tokens INTEGER,
            transcript_revision INTEGER NOT NULL DEFAULT 0
        )",
    )
    .expect("create sessions");
    conn.execute(
        "CREATE TABLE messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT,
            role TEXT,
            content TEXT,
            tool_calls TEXT,
            tool_name TEXT,
            tool_call_id TEXT,
            reasoning TEXT,
            timestamp REAL
        )",
    )
    .expect("create messages");
    conn.execute("PRAGMA journal_mode=DELETE")
        .expect("use rollback journal without sidecars for the fixture");
    conn
}

fn remove_sidecars(db: &Path) {
    for suffix in ["-wal", "-shm", "-journal"] {
        let path = sidecar_path(db, suffix);
        if path.exists() {
            fs::remove_file(&path).unwrap();
        }
    }
}

fn insert_fixture(conn: &Connection) {
    conn.execute_compat(
        "INSERT INTO sessions
            (id, source, model, title, parent_session_id, started_at, ended_at,
             end_reason, message_count, tool_call_count, input_tokens, output_tokens)
         VALUES (?1, 'cli', 'fixture-model', 'Hermes fixture', NULL,
                 1700000000.0, 1700000002.0, NULL, 2, 0, 3, 4)",
        params!["sess-1"],
    )
    .expect("insert session");
    conn.execute_compat(
        "INSERT INTO messages
            (session_id, role, content, tool_calls, tool_name, tool_call_id, reasoning, timestamp)
         VALUES (?1, 'user', 'hello hermes', NULL, NULL, NULL, NULL, 1700000000.0)",
        params!["sess-1"],
    )
    .expect("insert message");
}

fn context(home: &Path) -> ScanContext {
    let data_dir = home.join("cass-data");
    ScanContext::with_roots(data_dir, vec![ScanRoot::local(home.to_path_buf())], None)
}

#[test]
fn hermes_declares_source_boundaries_and_emits_completion_after_success() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("hermes-home");
    fs::create_dir_all(&home).unwrap();
    let db = home.join("state.db");
    let conn = create_hermes_db(&db);
    insert_fixture(&conn);
    drop(conn);
    remove_sidecars(&db);
    let ctx = context(&home);
    let connector = HermesConnector::new();
    assert!(connector.supports_source_boundaries());

    let mut seen_sources = Vec::new();
    let mut completions = Vec::new();
    let mut conversations = Vec::new();
    let result = {
        let mut should_scan = |source: &DiscoveredSourceFile| {
            seen_sources.push(source.clone());
            true
        };
        let mut complete = |completion: &SourceCompletion| {
            completions.push(completion.clone());
            Ok(())
        };
        let mut hooks = SourceScanHooks {
            should_scan_source: Some(&mut should_scan),
            on_source_complete: Some(&mut complete),
        };
        connector.scan_with_source_boundaries(&ctx, &mut hooks, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })
    };
    result.unwrap();
    assert_eq!(seen_sources.len(), 1);
    assert_eq!(seen_sources[0].role, DiscoveredSourceRole::SqliteDatabase);
    assert_eq!(seen_sources[0].source_path, dunce::canonicalize(&db).unwrap());
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].external_id.as_deref(), Some("sess-1"));
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].source.source_path, seen_sources[0].source_path);
    assert_eq!(completions[0].conversations_emitted, 1);
    assert!(completions[0].required_sidecars.is_empty());
}

#[test]
fn hermes_should_scan_false_opens_nothing_and_emits_nothing() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("hermes-home");
    fs::create_dir_all(&home).unwrap();
    let db = home.join("state.db");
    let conn = create_hermes_db(&db);
    insert_fixture(&conn);
    drop(conn);
    remove_sidecars(&db);
    let ctx = context(&home);
    let connector = HermesConnector::new();

    let mut conversations = Vec::new();
    let mut completions = Vec::new();
    let result = {
        let mut should_scan = |source: &DiscoveredSourceFile| {
            assert_eq!(source.role, DiscoveredSourceRole::SqliteDatabase);
            // If the connector opened or queried after a false admission,
            // deleting the store would surface as a read error.
            fs::remove_file(&db).unwrap();
            false
        };
        let mut complete = |completion: &SourceCompletion| {
            completions.push(completion.clone());
            Ok(())
        };
        let mut hooks = SourceScanHooks {
            should_scan_source: Some(&mut should_scan),
            on_source_complete: Some(&mut complete),
        };
        connector.scan_with_source_boundaries(&ctx, &mut hooks, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })
    };
    result.unwrap();
    assert!(conversations.is_empty());
    assert!(completions.is_empty());
}

#[test]
fn hermes_required_sidecars_include_wal_and_journal_when_present() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("hermes-home");
    fs::create_dir_all(&home).unwrap();
    let db = home.join("state.db");
    let conn = create_hermes_db(&db);
    insert_fixture(&conn);
    drop(conn);
    remove_sidecars(&db);
    let journal = sidecar_path(&db, "-journal");
    fs::write(&journal, b"hot journal placeholder").unwrap();

    let connector = HermesConnector::new();
    let ctx = context(&home);
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(
        sources
            .iter()
            .filter(|source| source.role == DiscoveredSourceRole::SqliteDatabase)
            .count(),
        1
    );
    let journal_source = sources
        .iter()
        .find(|source| source.source_path == dunce::canonicalize(&journal).unwrap())
        .expect("hot journal must be discovered");
    assert_eq!(journal_source.role, DiscoveredSourceRole::MetadataSidecar);
    assert!(journal_source.required_for_reconstruction);
    // Matching completion required sidecars would be produced during a scan,
    // but this synthetic journal is not a valid SQLite rollback journal, so
    // only discovery is asserted here.

    let mut seen = Vec::new();
    let mut complete = |completion: &SourceCompletion| {
        seen.extend(completion.required_sidecars.iter().cloned());
        Ok(())
    };
    let mut hooks = SourceScanHooks {
        should_scan_source: None,
        on_source_complete: Some(&mut complete),
    };
    // A valid rollback-journal store without a hot journal completes cleanly
    // and carries no required sidecars.
    fs::remove_file(&journal).unwrap();
    let result = connector.scan_with_source_boundaries(&ctx, &mut hooks, &mut |_| Ok(()));
    result.unwrap();
    assert!(seen.is_empty());
}

#[test]
fn hermes_failed_store_is_never_completed_but_healthy_sibling_is() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("hermes-home");
    fs::create_dir_all(home.join("profiles/bad")).unwrap();
    fs::create_dir_all(home.join("profiles/good")).unwrap();
    let bad_db = home.join("profiles/bad/state.db");
    let bad_conn = Connection::open(bad_db.to_string_lossy().as_ref()).unwrap();
    bad_conn
        .execute("CREATE TABLE sessions (id TEXT PRIMARY KEY)")
        .unwrap();
    drop(bad_conn);
    let good_db = home.join("profiles/good/state.db");
    let good_conn = create_hermes_db(&good_db);
    insert_fixture(&good_conn);
    drop(good_conn);
    let ctx = context(&home);
    let connector = HermesConnector::new();

    let mut conversations = Vec::new();
    let mut completions = Vec::new();
    let result = {
        let mut complete = |completion: &SourceCompletion| {
            completions.push(completion.clone());
            Ok(())
        };
        let mut hooks = SourceScanHooks {
            should_scan_source: None,
            on_source_complete: Some(&mut complete),
        };
        connector.scan_with_source_boundaries(&ctx, &mut hooks, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })
    };
    assert!(result.is_err(), "malformed store read must surface an error");
    assert_eq!(conversations.len(), 1);
    assert_eq!(completions.len(), 1);
    assert_eq!(
        completions[0].source.source_path,
        dunce::canonicalize(&good_db).unwrap()
    );
    assert_eq!(completions[0].conversations_emitted, 1);
}

#[test]
fn legacy_scan_keeps_best_effort_empty_for_corrupt_store() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("hermes-home");
    fs::create_dir_all(&home).unwrap();
    let db = home.join("state.db");
    fs::write(&db, b"not a sqlite database").unwrap();
    let ctx = context(&home);
    let scanned = HermesConnector::new().scan(&ctx).unwrap();
    assert!(scanned.is_empty());
}

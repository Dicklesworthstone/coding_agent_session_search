//! Conformance harness for the Hermes connector and CASS's profile discovery.
//!
//! Hermes stores sessions in `~/.hermes/state.db` (SQLite). Schema:
//!   `sessions`: id (TEXT PK), source, model, title, parent_session_id,
//!               started_at (REAL secs), ended_at (REAL secs), end_reason,
//!               message_count, tool_call_count, input_tokens, output_tokens
//!   `messages`: session_id (FK), role, content, tool_calls (JSON), tool_name,
//!               tool_call_id, reasoning, timestamp (REAL secs)
//!
//! Hermes was the one connector (of 20) with no test (gauntlet finding
//! CONF-cass-006 / F7-4). This closes that gap with a happy path plus the same
//! resilience edge cases the other SQLite connectors (crush) assert.

use coding_agent_search::connectors::hermes::HermesConnector;
use coding_agent_search::connectors::{
    Connector, DiscoveredSourceFile, DiscoveredSourceRole, NormalizedConversation, Origin,
    Platform, ScanContext, ScanRoot, get_connector_factories,
};
use coding_agent_search::franken_sync::Connection;
use coding_agent_search::franken_sync::compat::{ConnectionExt, RowExt};
use coding_agent_search::franken_sync::params;
use coding_agent_search::indexer::persist::map_to_internal;
use coding_agent_search::model::types::{Agent, AgentKind};
use coding_agent_search::storage::sqlite::SqliteStorage;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};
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
            output_tokens INTEGER
        )",
    )
    .expect("create sessions");
    conn.execute(
        "CREATE TABLE messages (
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
    conn
}

#[allow(clippy::too_many_arguments)]
fn insert_session(
    conn: &Connection,
    id: &str,
    source: Option<&str>,
    model: Option<&str>,
    title: Option<&str>,
    started_at: Option<f64>,
    ended_at: Option<f64>,
    message_count: i64,
    input_tokens: i64,
    output_tokens: i64,
) {
    conn.execute_compat(
        "INSERT INTO sessions
            (id, source, model, title, parent_session_id, started_at, ended_at,
             end_reason, message_count, tool_call_count, input_tokens, output_tokens)
         VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, NULL, ?7, 0, ?8, ?9)",
        params![
            id,
            source,
            model,
            title,
            started_at,
            ended_at,
            message_count,
            input_tokens,
            output_tokens
        ],
    )
    .expect("insert hermes session");
}

fn insert_message(conn: &Connection, session_id: &str, role: &str, content: &str, timestamp: f64) {
    conn.execute_compat(
        "INSERT INTO messages
            (session_id, role, content, tool_calls, tool_name, tool_call_id, reasoning, timestamp)
         VALUES (?1, ?2, ?3, NULL, NULL, NULL, NULL, ?4)",
        params![session_id, role, content, timestamp],
    )
    .expect("insert hermes message");
}

fn scan_db(path: &Path) -> Vec<NormalizedConversation> {
    let connector = HermesConnector::new();
    let ctx = ScanContext::local_default(path.to_path_buf(), None);
    connector.scan(&ctx).expect("hermes scan should not panic")
}

#[test]
fn hermes_happy_path_preserves_session_and_message_fields() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("state.db");
    let conn = create_hermes_db(&db_path);

    insert_session(
        &conn,
        "sess-hermes-1",
        Some("cli"),
        Some("claude-3-5-sonnet"),
        Some("Hermes fixture"),
        Some(1_700_000_000.0), // REAL unix seconds -> 1_700_000_000_000 ms
        Some(1_700_000_002.0),
        2,
        11,
        7,
    );
    insert_message(
        &conn,
        "sess-hermes-1",
        "user",
        "Explain the Hermes state.db format",
        1_700_000_000.0,
    );
    insert_message(
        &conn,
        "sess-hermes-1",
        "assistant",
        "Hermes stores sessions and messages in SQLite.",
        1_700_000_002.0,
    );
    drop(conn);

    let convs = scan_db(&db_path);
    assert_eq!(convs.len(), 1);
    let conv = &convs[0];

    assert_eq!(conv.agent_slug, "hermes");
    assert_eq!(conv.external_id.as_deref(), Some("sess-hermes-1"));
    assert_eq!(conv.title.as_deref(), Some("Hermes fixture"));
    // REAL seconds are converted to unix millis.
    assert_eq!(conv.started_at, Some(1_700_000_000_000));
    assert_eq!(conv.ended_at, Some(1_700_000_002_000));
    // source_path is db_path joined with the url-encoded session id.
    assert_eq!(
        conv.source_path,
        db_path.join(urlencoding::encode("sess-hermes-1").as_ref())
    );
    // Session-level metadata is preserved.
    assert_eq!(conv.metadata["session_id"], "sess-hermes-1");
    assert_eq!(conv.metadata["source"], "cli");
    assert_eq!(conv.metadata["model"], "claude-3-5-sonnet");
    assert_eq!(conv.metadata["input_tokens"], 11);
    assert_eq!(conv.metadata["output_tokens"], 7);

    assert_eq!(conv.messages.len(), 2);
    assert_eq!(conv.messages[0].idx, 0);
    assert_eq!(conv.messages[0].role, "user");
    assert_eq!(conv.messages[0].author.as_deref(), Some("user"));
    assert!(conv.messages[0].content.contains("Hermes state.db"));
    assert_eq!(conv.messages[1].idx, 1);
    assert_eq!(conv.messages[1].role, "assistant");
    // FAD main attributes the session model as the assistant message author
    // (mirrored in extra["model"]); the previous pin left author None at
    // message level with the model only at session level.
    assert_eq!(
        conv.messages[1].author.as_deref(),
        Some("claude-3-5-sonnet")
    );
    assert!(conv.messages[1].content.contains("SQLite"));
}

#[test]
fn hermes_session_without_messages_is_skipped() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("state.db");
    let conn = create_hermes_db(&db_path);

    // A session row with no message rows must not synthesize a conversation.
    insert_session(
        &conn,
        "empty-sess",
        Some("cli"),
        None,
        Some("No messages"),
        Some(1_700_000_000.0),
        Some(1_700_000_000.0),
        0,
        0,
        0,
    );
    drop(conn);

    assert!(
        scan_db(&db_path).is_empty(),
        "a session with zero messages must be skipped"
    );
}

#[test]
fn hermes_session_meta_role_messages_are_skipped() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("state.db");
    let conn = create_hermes_db(&db_path);

    insert_session(
        &conn,
        "meta-sess",
        Some("cli"),
        None,
        Some("Meta filtering"),
        Some(1_700_000_000.0),
        Some(1_700_000_001.0),
        2,
        0,
        0,
    );
    // `session_meta` rows carry bookkeeping, not conversation content; the
    // connector contract drops them.
    insert_message(
        &conn,
        "meta-sess",
        "session_meta",
        "this metadata record must not appear as a message",
        1_700_000_000.0,
    );
    insert_message(
        &conn,
        "meta-sess",
        "user",
        "this is the only real message",
        1_700_000_001.0,
    );
    drop(conn);

    let convs = scan_db(&db_path);
    assert_eq!(convs.len(), 1);
    assert_eq!(
        convs[0].messages.len(),
        1,
        "session_meta row must be dropped"
    );
    assert_eq!(convs[0].messages[0].role, "user");
    assert!(convs[0].messages[0].content.contains("only real message"));
}

#[test]
fn hermes_empty_zero_byte_db_returns_empty_result() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("empty.db");
    fs::write(&db_path, b"").unwrap();

    assert!(scan_db(&db_path).is_empty());
}

#[test]
fn hermes_malformed_schema_returns_empty_result_without_panic() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("malformed.db");
    let conn = Connection::open(db_path.to_string_lossy().as_ref()).expect("open db");
    // `sessions` exists but `messages` is missing — scan must degrade to empty.
    conn.execute("CREATE TABLE sessions (id TEXT PRIMARY KEY)")
        .expect("create incomplete sessions table");
    drop(conn);

    assert!(scan_db(&db_path).is_empty());
}

#[test]
fn hermes_non_utf8_bytes_return_empty_result_without_panic() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("non_utf8.db");
    fs::write(&db_path, [0xff, 0xfe, 0xfd, 0x00, 0x80]).unwrap();

    assert!(scan_db(&db_path).is_empty());
}

fn runtime_connector() -> Box<dyn Connector + Send> {
    let (_, factory) = get_connector_factories()
        .into_iter()
        .find(|(name, _)| *name == "hermes")
        .expect("Hermes must be available through CASS's production registry");
    factory()
}

fn write_store(home: &Path, session_id: &str, content: &str) -> PathBuf {
    fs::create_dir_all(home).expect("create Hermes home");
    let path = home.join("state.db");
    let conn = create_hermes_db(&path);
    insert_session(
        &conn,
        session_id,
        Some("cli"),
        Some("fixture-model"),
        Some(content),
        Some(1_700_000_000.0),
        None,
        1,
        0,
        0,
    );
    insert_message(&conn, session_id, "user", content, 1_700_000_001.0);
    drop(conn);
    path
}

fn explicit_context(data_dir: &Path, roots: &[&Path]) -> ScanContext {
    ScanContext::with_roots(
        data_dir.to_path_buf(),
        roots
            .iter()
            .map(|root| ScanRoot::local(root.to_path_buf()))
            .collect(),
        None,
    )
}

fn assert_capturable_database_bundle(
    sources: &[DiscoveredSourceFile],
    database: &Path,
    selected_root: &ScanRoot,
) {
    let database = dunce::canonicalize(database).unwrap();
    let mut wal_name = database.as_os_str().to_os_string();
    wal_name.push("-wal");
    let wal = PathBuf::from(wal_name);
    assert_eq!(
        sources
            .iter()
            .filter(|source| source.role == DiscoveredSourceRole::SqliteDatabase)
            .map(|source| source.source_path.clone())
            .collect::<Vec<_>>(),
        vec![database.clone()],
        "capture must retain exactly the selected physical database"
    );
    assert!(sources.iter().any(|source| {
        source.source_path == wal
            && source.role == DiscoveredSourceRole::MetadataSidecar
            && source.required_for_reconstruction
    }));
    for source in sources {
        assert_eq!(source.scan_root, database.parent().unwrap());
        assert!(source.source_path.starts_with(&source.scan_root));
        assert_eq!(
            source.source_path,
            dunce::canonicalize(&source.source_path).unwrap(),
            "capture paths must not contain symlink components"
        );
        assert_eq!(source.origin, selected_root.origin);
        assert_eq!(source.platform, selected_root.platform);
    }
}

#[test]
fn hermes_registry_indexes_root_and_profiles_with_stable_distinct_identities() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("hermes-home");
    let stores = [
        (
            "default",
            write_store(&home, "shared-session", "root history"),
        ),
        (
            "dev",
            write_store(&home.join("profiles/dev"), "shared-session", "dev history"),
        ),
        (
            "work",
            write_store(
                &home.join("profiles/work"),
                "shared-session",
                "work history",
            ),
        ),
    ];
    let ctx = explicit_context(&temp.path().join("cass-data"), &[&home]);
    let connector = runtime_connector();
    let conversations = connector.scan(&ctx).expect("scan all Hermes profiles");
    assert_eq!(conversations.len(), 3);
    assert_eq!(
        conversations
            .iter()
            .map(|conversation| conversation
                .external_id
                .as_deref()
                .expect("session identity"))
            .collect::<BTreeSet<_>>()
            .len(),
        3,
        "equal native session IDs in independent stores must never merge"
    );

    for (profile, database) in &stores {
        let conversation = conversations
            .iter()
            .find(|conversation| conversation.metadata["profile"] == *profile)
            .expect("each store must retain its profile attribution");
        assert_eq!(conversation.metadata["session_id"], "shared-session");
        assert_eq!(conversation.source_path, database.join("shared-session"));
        if *profile == "default" {
            assert_eq!(conversation.external_id.as_deref(), Some("shared-session"));
        }
        let mut selectors = vec![database.as_path()];
        if *profile != "default" {
            selectors.push(database.parent().unwrap());
        }
        for selector in selectors {
            let selected = HermesConnector::new()
                .scan(&explicit_context(&ctx.data_dir, &[selector]))
                .expect("scan a single store");
            assert_eq!(selected.len(), 1, "selector: {}", selector.display());
            assert_eq!(selected[0].external_id, conversation.external_id);
            assert_eq!(selected[0].metadata["profile"], *profile);
        }
    }

    let identities = |conversations: &[NormalizedConversation]| {
        conversations
            .iter()
            .map(|conversation| {
                (
                    conversation.source_path.clone(),
                    conversation.external_id.clone(),
                )
            })
            .collect::<BTreeMap<_, _>>()
    };
    let repeated = connector.scan(&ctx).expect("repeat profile scan");
    assert_eq!(repeated.len(), 3);
    assert_eq!(identities(&repeated), identities(&conversations));

    let discovered = connector
        .discover_source_files(&ctx)
        .expect("discover profile databases");
    let actual: BTreeSet<_> = discovered
        .iter()
        .filter(|source| source.role == DiscoveredSourceRole::SqliteDatabase)
        .map(|source| source.source_path.clone())
        .collect();
    let expected: BTreeSet<_> = stores
        .iter()
        .map(|(_, path)| dunce::canonicalize(path).unwrap())
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn hermes_profile_only_homes_keep_explicit_scope_and_do_not_recurse_into_backups() {
    let temp = TempDir::new().unwrap();
    let copied_home = temp.path().join("copied-home");
    let hermes_home = copied_home.join(".hermes");
    let dev = write_store(
        &hermes_home.join("profiles/dev"),
        "dev-session",
        "dev history",
    );
    write_store(&hermes_home.join("backups"), "backup", "unselected backup");
    write_store(
        &hermes_home.join("profiles/dev/backups"),
        "profile-backup",
        "unselected profile backup",
    );
    fs::create_dir_all(hermes_home.join("profiles/empty")).unwrap();
    let data_dir = temp.path().join("cass-data");
    write_store(&data_dir, "unrelated", "unrelated data directory");

    for selected_home in [&copied_home, &hermes_home] {
        let ctx = explicit_context(&data_dir, &[selected_home]);
        let conversations = runtime_connector().scan(&ctx).expect("profile-only home");
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].metadata["profile"], "dev");
        assert_eq!(conversations[0].source_path, dev.join("dev-session"));
    }
    let absent = temp.path().join("missing-home");
    assert!(
        runtime_connector()
            .scan(&explicit_context(&data_dir, &[&absent]))
            .expect("absent explicit home is empty")
            .is_empty(),
        "an empty explicit selection must not fall back to ctx.data_dir or the live home"
    );
}

#[test]
fn hermes_profile_identity_is_store_scoped_and_overlapping_roots_are_deduplicated() {
    let temp = TempDir::new().unwrap();
    let first = temp.path().join("first-home");
    let second = temp.path().join("second-home");
    let first_db = write_store(&first.join("profiles/dev"), "shared-session", "first dev");
    let second_db = write_store(&second.join("profiles/dev"), "shared-session", "second dev");
    let ctx = explicit_context(
        &temp.path().join("cass-data"),
        &[&first, first_db.parent().unwrap(), &first_db, &second],
    );
    let conversations = runtime_connector()
        .scan(&ctx)
        .expect("scan overlapping stores");
    assert_eq!(conversations.len(), 2);
    assert_ne!(conversations[0].external_id, conversations[1].external_id);
    assert!(
        conversations
            .iter()
            .all(|conversation| conversation.metadata["profile"] == "dev")
    );
    for db in [first_db, second_db] {
        assert!(
            conversations
                .iter()
                .any(|conversation| conversation.source_path == db.join("shared-session"))
        );
    }
}

#[cfg(unix)]
#[test]
fn hermes_symlink_aliases_share_one_physical_profile_identity() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("hermes-home");
    let database = write_store(&home.join("profiles/dev"), "session", "physical profile");
    let writer = Connection::open(database.to_string_lossy().as_ref()).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    insert_message(
        &writer,
        "session",
        "assistant",
        "physical WAL",
        1_700_000_002.0,
    );
    assert!(database.with_file_name("state.db-wal").is_file());
    let alias = temp.path().join("home-alias");
    std::os::unix::fs::symlink(&home, &alias).unwrap();
    let alias_db = alias.join("profiles/dev/state.db");
    let data_dir = temp.path().join("cass-data");
    let connector = runtime_connector();
    let direct = connector
        .scan(&explicit_context(&data_dir, &[&database]))
        .unwrap();
    let overlapping = explicit_context(&data_dir, &[&alias, &home, &database, &alias_db]);
    let conversations = connector.scan(&overlapping).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].external_id, direct[0].external_id);
    assert_eq!(conversations[0].metadata["profile"], "dev");
    let sources = connector.discover_source_files(&overlapping).unwrap();
    assert_eq!(
        sources
            .iter()
            .filter(|source| source.role == DiscoveredSourceRole::SqliteDatabase)
            .count(),
        1,
        "aliases must not produce duplicate source captures"
    );
    assert_capturable_database_bundle(&sources, &database, &overlapping.scan_roots[0]);

    let alias_wal = alias_db.with_file_name("state.db-wal");
    let file_alias = temp.path().join("linked-state.db");
    std::os::unix::fs::symlink(&database, &file_alias).unwrap();
    let file_alias_wal = file_alias.with_file_name("linked-state.db-wal");
    assert!(
        !file_alias_wal.exists(),
        "the WAL lives beside the symlink target"
    );
    for selected in [&alias, &alias_db, &alias_wal, &file_alias, &file_alias_wal] {
        let root = ScanRoot::remote(
            selected.to_path_buf(),
            Origin::remote_with_host("hermes-mirror", "workstation"),
            Some(Platform::Linux),
        );
        let ctx = ScanContext::with_roots(data_dir.clone(), vec![root.clone()], None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_capturable_database_bundle(&sources, &database, &root);
    }
}

#[test]
fn hermes_incremental_scan_keeps_old_profiles_and_reads_exact_profile_wal() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("hermes-home");
    let dev = write_store(&home.join("profiles/dev"), "old-session", "original prompt");
    let old_profile = write_store(
        &home.join("profiles/archive"),
        "old-archive",
        "previously missed history",
    );
    let writer = Connection::open(dev.to_string_lossy().as_ref()).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    let database_before = fs::read(&dev).unwrap();
    insert_message(
        &writer,
        "old-session",
        "assistant",
        "new WAL answer",
        1_700_000_002.0,
    );
    let wal = dev.with_file_name("state.db-wal");
    assert!(
        fs::metadata(&wal).unwrap().len() > 32,
        "fixture must retain committed WAL frames"
    );
    assert_eq!(
        fs::read(&dev).unwrap(),
        database_before,
        "new message must be in the WAL only"
    );

    let cutoff = 1_700_000_010_000_u64;
    for db in [&dev, &old_profile] {
        fs::File::options()
            .write(true)
            .open(db)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_millis(cutoff - 1))
            .unwrap();
    }
    fs::File::options()
        .write(true)
        .open(&wal)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(cutoff + 1))
        .unwrap();
    let data_dir = temp.path().join("cass-data");
    let mut ctx = explicit_context(&data_dir, &[&home]);
    ctx.since_ts = Some(i64::try_from(cutoff).unwrap());
    let conversations = runtime_connector()
        .scan(&ctx)
        .expect("incremental profile scan");
    assert_eq!(
        conversations.len(),
        2,
        "the first profile-aware refresh must recover histories older than the global watermark"
    );
    let updated = conversations
        .iter()
        .find(|conversation| conversation.metadata["profile"] == "dev")
        .unwrap();
    assert_eq!(updated.messages.len(), 2);
    assert_eq!(updated.messages[1].content, "new WAL answer");

    let mut exact = explicit_context(&data_dir, &[&wal]);
    exact.since_ts = ctx.since_ts;
    let selected = runtime_connector()
        .scan(&exact)
        .expect("exact profile WAL scan");
    assert_eq!(
        selected.len(),
        1,
        "a WAL event must not expand to sibling profiles"
    );
    assert_eq!(selected[0].external_id, updated.external_id);
    assert_eq!(selected[0].metadata["profile"], "dev");
    assert_eq!(selected[0].messages[1].content, "new WAL answer");
    for selected in [&dev, &wal] {
        let root = ScanRoot::local(selected.to_path_buf());
        let ctx = ScanContext::with_roots(data_dir.clone(), vec![root.clone()], None);
        let sources = runtime_connector().discover_source_files(&ctx).unwrap();
        assert_capturable_database_bundle(&sources, &dev, &root);
    }
}

#[test]
fn hermes_corrupt_profile_does_not_hide_healthy_stores() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("hermes-home");
    write_store(&home, "root-session", "root history");
    write_store(
        &home.join("profiles/z-healthy"),
        "healthy-session",
        "healthy profile history",
    );
    let corrupt = home.join("profiles/a-corrupt/state.db");
    fs::create_dir_all(corrupt.parent().unwrap()).unwrap();
    fs::write(&corrupt, b"corrupt Hermes database").unwrap();
    let mut conversations = Vec::new();
    // A selected corrupt store may report a partial error, but every healthy
    // store must still reach the consumer, including profiles ordered after it.
    let _scan_result = runtime_connector().scan_with_callback(
        &explicit_context(&temp.path().join("cass-data"), &[&home]),
        &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        },
    );
    assert_eq!(conversations.len(), 2);
    assert_eq!(
        conversations
            .iter()
            .map(|conversation| conversation.metadata["profile"].as_str().unwrap())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["default", "z-healthy"])
    );
}

#[test]
fn hermes_profile_upgrade_preserves_legacy_rows_without_merging_root_or_other_profiles() {
    assert_hermes_profile_upgrade(true);
}

#[test]
fn hermes_default_only_watch_preserves_legacy_profile_before_later_profile_scan() {
    assert_hermes_profile_upgrade(false);
}

fn assert_hermes_profile_upgrade(batched: bool) {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("hermes-home");
    let root_db = write_store(&home, "shared-session", "default conversation");
    let dev_db = write_store(
        &home.join("profiles/dev"),
        "shared-session",
        "legacy development conversation",
    );
    let work_db = write_store(
        &home.join("profiles/work"),
        "shared-session",
        "independent work conversation",
    );
    let data_dir = temp.path().join("cass-data");
    let mut legacy = franken_agent_detection::HermesConnector::new()
        .scan(&explicit_context(&data_dir, &[&dev_db]))
        .expect("read profile with the current parser");
    assert_eq!(legacy.len(), 1);
    // FAD main now pre-qualifies a profile store's external_id as
    // profile/{name}/{id}; the pre-upgrade parser emitted the bare session id,
    // which is what legacy indexed rows hold. Simulate that legacy row
    // explicitly from metadata instead of relying on the parser's old output.
    assert_eq!(
        legacy[0].external_id.as_deref(),
        Some("profile/dev/shared-session"),
        "FAD main qualifies profile external ids itself"
    );
    legacy[0].external_id = legacy[0].metadata["session_id"].as_str().map(str::to_owned);
    assert_eq!(legacy[0].external_id.as_deref(), Some("shared-session"));

    let archive = SqliteStorage::open(&temp.path().join("archive.db")).unwrap();
    let agent_id = archive
        .ensure_agent(&Agent {
            id: None,
            slug: "hermes".to_owned(),
            name: "Hermes".to_owned(),
            version: None,
            kind: AgentKind::Cli,
        })
        .unwrap();
    let original = archive
        .insert_conversation_tree(agent_id, None, &map_to_internal(&legacy[0]))
        .expect("persist the existing bare-ID profile history");
    let original_message_id: i64 = archive
        .raw()
        .query_row_map("SELECT id FROM messages", &[], |row| row.get_typed(0))
        .unwrap();
    let ctx = explicit_context(&data_dir, &[&home]);
    let connector = runtime_connector();
    let mut conversations = connector.scan(&ctx).expect("scan all stores after upgrade");
    // Watch queues and persistence batches need not retain discovery order.
    conversations.sort_by_key(|conversation| conversation.metadata["profile"] != "default");
    assert_eq!(conversations[0].metadata["profile"], "default");
    if !batched {
        let default_only = connector
            .scan(&explicit_context(&data_dir, &[&root_db]))
            .expect("a watch event can select the default database alone");
        assert_eq!(default_only.len(), 1);
        let outcome = archive
            .insert_conversation_tree(agent_id, None, &map_to_internal(&default_only[0]))
            .expect("persist a default-only event before any profile packet");
        assert_ne!(outcome.conversation_id, original.conversation_id);
        let intermediate = archive.list_conversations(10, 0).unwrap();
        assert_eq!(intermediate.len(), 2);
        let preserved = intermediate
            .iter()
            .find(|conversation| conversation.id == Some(original.conversation_id))
            .expect("the legacy profile row must survive the default-only event");
        assert_ne!(preserved.external_id.as_deref(), Some("shared-session"));
        assert_eq!(preserved.source_path, dev_db.join("shared-session"));
        assert_eq!(preserved.metadata_json["profile"], "dev");
        assert_eq!(preserved.metadata_json["session_id"], "shared-session");
    }
    let mapped: Vec<_> = conversations.iter().map(map_to_internal).collect();
    let outcomes = if batched {
        let batch: Vec<_> = mapped
            .iter()
            .map(|conversation| (agent_id, None, conversation))
            .collect();
        archive
            .insert_conversations_batched(&batch)
            .expect("persist the default-first aggregate batch")
    } else {
        mapped
            .iter()
            .map(|conversation| {
                archive
                    .insert_conversation_tree(agent_id, None, conversation)
                    .expect("persist the later profile-aware history")
            })
            .collect()
    };
    assert_eq!(outcomes.len(), 3);
    let mut first_ids = BTreeMap::new();
    for (conversation, outcome) in conversations.iter().zip(outcomes) {
        let profile = conversation.metadata["profile"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(first_ids.insert(profile, outcome.conversation_id).is_none());
    }
    assert_eq!(first_ids.len(), 3);
    assert_eq!(first_ids["dev"], original.conversation_id);
    assert_ne!(first_ids["default"], original.conversation_id);
    assert_ne!(first_ids["work"], original.conversation_id);
    assert_ne!(first_ids["default"], first_ids["work"]);
    let persisted = archive.list_conversations(10, 0).unwrap();
    assert_eq!(persisted.len(), 3);
    for (profile, id) in &first_ids {
        let conversation = persisted
            .iter()
            .find(|conversation| conversation.id == Some(*id))
            .unwrap();
        assert_eq!(conversation.metadata_json["profile"], profile.as_str());
        assert_eq!(conversation.metadata_json["session_id"], "shared-session");
    }

    for conversation in connector.scan(&ctx).expect("repeat upgraded scan") {
        let outcome = archive
            .insert_conversation_tree(agent_id, None, &map_to_internal(&conversation))
            .expect("replay the upgraded profile");
        let profile = conversation.metadata["profile"].as_str().unwrap();
        assert_eq!(outcome.conversation_id, first_ids[profile]);
    }
    let rows = archive
        .raw()
        .query(
            "SELECT c.id,c.source_path,m.id,m.content FROM conversations c
             JOIN messages m ON m.conversation_id=c.id ORDER BY c.source_path,m.idx",
        )
        .unwrap();
    assert_eq!(
        rows.len(),
        3,
        "upgrade and replay must not duplicate messages"
    );
    let by_path: BTreeMap<_, _> = rows
        .into_iter()
        .map(|row| {
            (
                row.get_typed::<String>(1).unwrap(),
                (
                    row.get_typed::<i64>(0).unwrap(),
                    row.get_typed::<i64>(2).unwrap(),
                    row.get_typed::<String>(3).unwrap(),
                ),
            )
        })
        .collect();
    for (database, profile, content) in [
        (&root_db, "default", "default conversation"),
        (&dev_db, "dev", "legacy development conversation"),
        (&work_db, "work", "independent work conversation"),
    ] {
        let path = database
            .join("shared-session")
            .to_string_lossy()
            .into_owned();
        let (conversation_id, message_id, stored_content) = &by_path[&path];
        assert_eq!(*conversation_id, first_ids[profile]);
        assert_eq!(stored_content, content);
        if profile == "dev" {
            assert_eq!(*message_id, original_message_id);
        }
    }
}

fn isolated_command(program: &Path, home: &Path, hermes_home: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", "")
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("APPDATA", home.join("AppData/Roaming"))
        .env("LOCALAPPDATA", home.join("AppData/Local"))
        .env("HERMES_HOME", hermes_home)
        .env("CASS_DATA_DIR", home.join("cass-data"))
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_INLINE_ANALYTICS_UPDATES", "1")
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("RUST_MIN_STACK", "134217728")
        .current_dir(home);
    if let Ok(system_root) = dotenvy::var("SystemRoot") {
        command.env("SystemRoot", system_root);
    }
    command
}

#[test]
fn hermes_configured_profile_only_home_is_detected_with_literal_path_separators() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let hermes_home = home.join("custom,hermes;home");
    write_store(
        &hermes_home.join("profiles/dev"),
        "dev-session",
        "configured profile",
    );
    write_store(
        &home.join(".hermes"),
        "unrelated-default",
        "unrelated default history",
    );
    let mut child = isolated_command(&std::env::current_exe().unwrap(), home, &hermes_home);
    child
        .args([
            "--exact",
            "hermes_configured_profile_only_home_child",
            "--nocapture",
        ])
        .env("CASS_HERMES_PROFILE_TEST_CHILD", "1")
        .env("CASS_HERMES_PROFILE_TEST_HOME", home);
    let output = assert_cmd::Command::from_std(child)
        .timeout(Duration::from_secs(60))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "isolated profile detection failed: {output:?}"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("CASS_HERMES_PROFILE_CHILD_OK"));
}

#[test]
fn hermes_configured_profile_only_home_child() {
    if dotenvy::var("CASS_HERMES_PROFILE_TEST_CHILD")
        .ok()
        .as_deref()
        != Some("1")
    {
        return;
    }
    let home = PathBuf::from(dotenvy::var("CASS_HERMES_PROFILE_TEST_HOME").unwrap());
    let hermes_home = PathBuf::from(dotenvy::var("HERMES_HOME").unwrap());
    let connector = runtime_connector();
    let detection = connector.detect();
    assert!(
        detection.detected,
        "profile-only Hermes home must be detected"
    );
    let canonical_home = hermes_home.canonicalize().unwrap();
    assert!(
        detection
            .root_paths
            .iter()
            .any(|root| root.canonicalize().ok().as_ref() == Some(&canonical_home)),
        "detection must include the home directory so newly created profiles can be watched"
    );
    let ctx = ScanContext::local_default(home.join("cass-data"), None);
    let conversations = connector.scan(&ctx).expect("configured profile-only scan");
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].metadata["profile"], "dev");
    assert_eq!(conversations[0].metadata["session_id"], "dev-session");
    assert!(conversations[0].source_path.starts_with(hermes_home));
    eprintln!("CASS_HERMES_PROFILE_CHILD_OK");
}

#[test]
fn hermes_non_db_filename_override_preserves_precedence_and_explicit_scope() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let hermes_home = home.join("configured-home");
    write_store(&hermes_home, "home-session", "unselected configured root");
    write_store(
        &hermes_home.join("profiles/selected"),
        "selected-session",
        "explicitly selected profile",
    );
    write_store(
        &home.join(".hermes"),
        "default-session",
        "unselected default root",
    );
    write_store(
        &home.join("cass-data"),
        "unrelated-state",
        "unselected data directory",
    );
    let database = home.join("history.sqlite");
    let conn = create_hermes_db(&database);
    insert_session(
        &conn,
        "override-session",
        Some("cli"),
        None,
        Some("database override"),
        Some(1_700_000_000.0),
        None,
        1,
        0,
        0,
    );
    insert_message(
        &conn,
        "override-session",
        "user",
        "explicit database override",
        1_700_000_001.0,
    );
    drop(conn);
    let mut child = isolated_command(&std::env::current_exe().unwrap(), home, &hermes_home);
    child
        .args([
            "--exact",
            "hermes_non_db_filename_override_child",
            "--nocapture",
        ])
        .env("CASS_HERMES_OVERRIDE_TEST_CHILD", "1")
        .env("CASS_HERMES_PROFILE_TEST_HOME", home)
        .env("HERMES_SQLITE_DB", database);
    let output = assert_cmd::Command::from_std(child)
        .timeout(Duration::from_secs(60))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "isolated database override failed: {output:?}"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("CASS_HERMES_OVERRIDE_CHILD_OK"));
}

#[test]
fn hermes_non_db_filename_override_child() {
    if dotenvy::var("CASS_HERMES_OVERRIDE_TEST_CHILD")
        .ok()
        .as_deref()
        != Some("1")
    {
        return;
    }
    let home = PathBuf::from(dotenvy::var("CASS_HERMES_PROFILE_TEST_HOME").unwrap());
    let database = PathBuf::from(dotenvy::var("HERMES_SQLITE_DB").unwrap());
    let hermes_home = PathBuf::from(dotenvy::var("HERMES_HOME").unwrap());
    let data_dir = home.join("cass-data");
    let connector = runtime_connector();
    let detection = connector.detect();
    assert!(detection.detected);
    assert_eq!(detection.root_paths.len(), 1);
    assert_eq!(
        detection.root_paths[0].canonicalize().unwrap(),
        database.canonicalize().unwrap()
    );
    let ctx = ScanContext::local_default(data_dir.clone(), None);
    let conversations = connector.scan(&ctx).expect("non-.db configured database");
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].metadata["session_id"], "override-session");
    assert_eq!(
        conversations[0].source_path,
        database.join("override-session")
    );

    // A checkpoint may have already unlinked the exact sidecar selected by
    // watch-once. Keep the configured owner even for arbitrary DB filenames.
    for suffix in ["-wal", "-journal", "-shm"] {
        let mut sidecar = database.as_os_str().to_os_string();
        sidecar.push(suffix);
        let selected = PathBuf::from(sidecar);
        let conversations = connector
            .scan(&explicit_context(&data_dir, &[&selected]))
            .expect("reconcile the selected override's SQLite sidecar");
        assert_eq!(conversations.len(), 1);
        assert_eq!(
            conversations[0].source_path,
            database.join("override-session")
        );
    }

    let selected_home = hermes_home.join("profiles/selected");
    let selected_db = selected_home.join("state.db");
    for selected in [&selected_home, &selected_db] {
        let explicit = explicit_context(&data_dir, &[selected]);
        let conversations = connector
            .scan(&explicit)
            .expect("explicit profile wins over global override");
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].metadata["profile"], "selected");
        assert_eq!(conversations[0].metadata["session_id"], "selected-session");
        assert_eq!(
            conversations[0].source_path,
            selected_db.join("selected-session")
        );
        let sources = connector.discover_source_files(&explicit).unwrap();
        assert_eq!(
            sources
                .iter()
                .filter(|source| source.role == DiscoveredSourceRole::SqliteDatabase)
                .map(|source| source.source_path.clone())
                .collect::<Vec<_>>(),
            vec![dunce::canonicalize(&selected_db).unwrap()]
        );
    }
    assert!(
        connector
            .scan(&explicit_context(&data_dir, &[&home.join("missing.db")]))
            .expect("missing explicit database must remain scoped")
            .is_empty()
    );
    eprintln!("CASS_HERMES_OVERRIDE_CHILD_OK");
}

fn cli_json(home: &Path, hermes_home: &Path, args: &[&str]) -> Value {
    let mut command = isolated_command(Path::new(env!("CARGO_BIN_EXE_cass")), home, hermes_home);
    command.args(["--color", "never"]).args(args);
    let output = assert_cmd::Command::from_std(command)
        .timeout(Duration::from_secs(180))
        .output()
        .expect("run CASS against isolated Hermes stores");
    assert!(output.status.success(), "CASS {args:?} failed: {output:?}");
    serde_json::from_slice(&output.stdout).expect("CASS JSON response")
}

#[test]
fn hermes_cli_indexes_and_searches_same_id_profiles_without_replay_duplicates() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let hermes_home = home.join("custom-hermes");
    for (relative, content) in [
        ("", "hermesprofileneedle default conversation"),
        (
            "profiles/dev",
            "hermesprofileneedle development conversation",
        ),
        ("profiles/work", "hermesprofileneedle work conversation"),
    ] {
        write_store(&hermes_home.join(relative), "shared-session", content);
    }
    let result = cli_json(home, &hermes_home, &["index", "--full", "--json"]);
    assert_eq!(result["success"], true, "{result}");
    let canonical = || {
        let archive =
            SqliteStorage::open_readonly(&home.join("cass-data/agent_search.db")).unwrap();
        // The public reader decodes both metadata_bin and historical JSON.
        let mut conversations = archive.list_conversations(10, 0).unwrap();
        conversations.retain(|conversation| conversation.agent_slug == "hermes");
        conversations.sort_by(|left, right| left.source_path.cmp(&right.source_path));
        let mut rows = Vec::new();
        for conversation in conversations {
            let id = conversation.id.unwrap();
            let external_id = conversation.external_id.unwrap();
            let identity_metadata = serde_json::json!({
                "profile": conversation.metadata_json["profile"],
                "session_id": conversation.metadata_json["session_id"],
            });
            for message in archive.fetch_messages(id).unwrap() {
                rows.push((
                    id,
                    external_id.clone(),
                    identity_metadata.clone(),
                    message.id.unwrap(),
                    message.content,
                ));
            }
        }
        rows
    };
    let before = canonical();
    assert_eq!(before.len(), 3);
    assert_eq!(
        before
            .iter()
            .map(|row| row.0)
            .collect::<BTreeSet<_>>()
            .len(),
        3,
        "independent profiles must occupy independent canonical conversations"
    );
    assert_eq!(
        before
            .iter()
            .map(|row| &row.1)
            .collect::<BTreeSet<_>>()
            .len(),
        3
    );
    let profiles: BTreeSet<_> = before
        .iter()
        .map(|row| {
            let metadata = &row.2;
            assert_eq!(metadata["session_id"], "shared-session");
            metadata["profile"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(
        profiles,
        BTreeSet::from(["default".to_owned(), "dev".to_owned(), "work".to_owned()])
    );

    let search = cli_json(
        home,
        &hermes_home,
        &[
            "search",
            "hermesprofileneedle",
            "--agent",
            "hermes",
            "--mode",
            "lexical",
            "--json",
            "--no-maintenance",
        ],
    );
    assert_eq!(search["hits"].as_array().map(Vec::len), Some(3), "{search}");
    assert_ne!(
        search.pointer("/budget/timed_out").and_then(Value::as_bool),
        Some(true)
    );
    let replay = cli_json(home, &hermes_home, &["index", "--full", "--json"]);
    assert_eq!(replay["success"], true, "{replay}");
    assert_eq!(
        canonical(),
        before,
        "reindexing must preserve canonical conversation and message identities"
    );
}

/// Run `cass index` once and return its trace events.
fn index_hermes(home: &Path, hermes_home: &Path, step: &str, args: &[&str]) -> Vec<Value> {
    let trace = home.join(format!("{step}.trace.jsonl"));
    let mut command = isolated_command(Path::new(env!("CARGO_BIN_EXE_cass")), home, hermes_home);
    command
        .env(
            "CASS_TRACE_FILTER",
            "warn,coding_agent_search::indexer=debug,coding_agent_search::connectors::hermes=info",
        )
        .arg("--trace-file")
        .arg(&trace)
        .args([
            "--color",
            "never",
            "index",
            "--json",
            "--no-progress-events",
        ])
        .args(args);
    let output = assert_cmd::Command::from_std(command)
        .timeout(Duration::from_secs(180))
        .output()
        .expect("run CASS against isolated Hermes stores");
    assert!(output.status.success(), "CASS index failed: {output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).expect("CASS JSON response");
    assert_eq!(report["success"], true, "{report}");
    assert_eq!(
        report["indexing_stats"]["scan_had_errors"], false,
        "{report}"
    );
    let log = fs::read_to_string(&trace).expect("index trace");
    log.lines()
        .map(|line| {
            let event: Value = serde_json::from_str(line).expect("trace event");
            assert_ne!(event["event"], "trace_truncated", "{log}");
            event
        })
        .collect()
}

/// Index once and list the sessions `(parsed, reused)` in each store read.
fn index_hermes_sessions(
    home: &Path,
    hermes_home: &Path,
    step: &str,
    args: &[&str],
) -> Vec<(u64, u64)> {
    let mut stores: Vec<_> = index_hermes(home, hermes_home, step, args)
        .iter()
        .map(|event| &event["fields"])
        .filter(|fields| fields["message"] == "hermes_store_read")
        .map(|fields| {
            (
                fields["parsed"].as_u64().expect("parsed count"),
                fields["reused"].as_u64().expect("reused count"),
            )
        })
        .collect();
    stores.sort_unstable();
    stores
}

/// Index once and count this run's Hermes source decisions as
/// `(skipped, parsed)`.
fn index_hermes_sources(home: &Path, hermes_home: &Path, step: &str) -> (usize, usize) {
    let (mut skipped, mut parsed) = (0, 0);
    for event in index_hermes(home, hermes_home, step, &[]) {
        if event["fields"]["message"] == "source_ingest_observation"
            && event["fields"]["connector"] == "hermes"
        {
            if event["fields"]["skipped"].as_bool().expect("skipped flag") {
                skipped += 1;
            } else {
                parsed += 1;
            }
        }
    }
    (skipped, parsed)
}

/// #618: a second `cass index` over unchanged Hermes stores read every
/// session again. Unchanged stores are now reused; a changed one is reread.
#[test]
fn hermes_cli_reuses_unchanged_stores_and_rereads_only_a_changed_one() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let hermes_home = home.join("custom-hermes");
    let mut databases = Vec::new();
    for (relative, session, content) in [
        ("", "root-session", "hermesreuse root"),
        ("profiles/dev", "dev-session", "hermesreuse dev"),
        ("profiles/work", "work-session", "hermesreuse work"),
    ] {
        databases.push(write_store(&hermes_home.join(relative), session, content));
    }
    assert_eq!(index_hermes_sources(home, &hermes_home, "first"), (0, 3));
    assert_eq!(
        index_hermes_sources(home, &hermes_home, "unchanged"),
        (3, 0)
    );

    let conn = Connection::open(databases[1].to_string_lossy().as_ref()).expect("reopen dev store");
    insert_message(
        &conn,
        "dev-session",
        "assistant",
        "hermesreuse appended",
        1_700_000_002.0,
    );
    drop(conn);
    assert_eq!(index_hermes_sources(home, &hermes_home, "changed"), (2, 1));

    let archive = SqliteStorage::open_readonly(&home.join("cass-data/agent_search.db")).unwrap();
    let mut contents = BTreeSet::new();
    for conversation in archive.list_conversations(10, 0).unwrap() {
        if conversation.agent_slug == "hermes" {
            for message in archive.fetch_messages(conversation.id.unwrap()).unwrap() {
                contents.insert(message.content);
            }
        }
    }
    assert_eq!(
        contents,
        BTreeSet::from(
            [
                "hermesreuse root",
                "hermesreuse dev",
                "hermesreuse appended",
                "hermesreuse work",
            ]
            .map(String::from)
        )
    );
}

/// A store as current Hermes writes it: message rows have ids, and rewriting
/// one advances its session's revision. One user message per session.
fn write_revisioned_store(home: &Path, sessions: &[(&str, &str)]) -> PathBuf {
    fs::create_dir_all(home).expect("create Hermes home");
    let path = home.join("state.db");
    let conn = Connection::open(path.to_string_lossy().as_ref()).expect("open hermes db");
    conn.execute_batch(
        "CREATE TABLE sessions (
            id TEXT PRIMARY KEY, source TEXT, model TEXT, title TEXT,
            parent_session_id TEXT, started_at REAL, ended_at REAL, end_reason TEXT,
            message_count INTEGER, tool_call_count INTEGER,
            input_tokens INTEGER, output_tokens INTEGER,
            transcript_revision INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, role TEXT,
            content TEXT, tool_calls TEXT, tool_name TEXT, tool_call_id TEXT,
            reasoning TEXT, timestamp REAL
        );
        CREATE TABLE gateway_state (key TEXT PRIMARY KEY, value TEXT);
        CREATE TRIGGER messages_transcript_revision_update
        AFTER UPDATE OF role, content, tool_calls, tool_call_id, tool_name, reasoning
        ON messages
        BEGIN
            UPDATE sessions SET transcript_revision = transcript_revision + 1
            WHERE id = new.session_id;
        END;",
    )
    .expect("create Hermes schema");
    for (id, content) in sessions {
        insert_session(
            &conn,
            id,
            Some("cli"),
            Some("fixture-model"),
            Some(content),
            Some(1_700_000_000.0),
            None,
            1,
            0,
            0,
        );
        insert_message(&conn, id, "user", content, 1_700_000_001.0);
    }
    drop(conn);
    path
}

fn archived_hermes_contents(home: &Path) -> Vec<String> {
    let archive = SqliteStorage::open_readonly(&home.join("cass-data/agent_search.db")).unwrap();
    let mut contents = Vec::new();
    for conversation in archive.list_conversations(20, 0).unwrap() {
        if conversation.agent_slug == "hermes" {
            for message in archive.fetch_messages(conversation.id.unwrap()).unwrap() {
                contents.push(message.content);
            }
        }
    }
    contents.sort_unstable();
    contents
}

/// #618: a store in active use changes on nearly every run. Only the sessions
/// that changed are read again.
#[test]
fn hermes_cli_rereads_only_the_changed_sessions_of_an_active_store() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let hermes_home = home.join("custom-hermes");
    write_revisioned_store(&hermes_home, &[("quiet", "hermesactive quiet")]);
    let active = write_revisioned_store(
        &hermes_home.join("profiles/dev"),
        &[
            ("one", "hermesactive one"),
            ("two", "hermesactive two"),
            ("three", "hermesactive three"),
        ],
    );
    let change = |sql: &str| {
        let conn = Connection::open(active.to_string_lossy().as_ref()).expect("reopen store");
        conn.execute_batch(sql).expect("change the active store");
    };
    let sessions = |step: &str| index_hermes_sessions(home, &hermes_home, step, &[]);

    let unread: [(u64, u64); 0] = [];

    assert_eq!(sessions("first"), [(1, 0), (3, 0)]);
    assert_eq!(sessions("unchanged"), unread);

    change(
        "INSERT INTO messages (session_id, role, content, timestamp)
         VALUES ('two', 'assistant', 'hermesactive appendedneedle', 1700000002.0)",
    );
    assert_eq!(sessions("appended"), [(1, 2)]);
    let search = cli_json(
        home,
        &hermes_home,
        &[
            "search",
            "appendedneedle",
            "--agent",
            "hermes",
            "--mode",
            "lexical",
            "--json",
            "--no-maintenance",
        ],
    );
    assert_eq!(search["hits"].as_array().map(Vec::len), Some(1), "{search}");
    assert_eq!(
        archived_hermes_contents(home),
        [
            "hermesactive appendedneedle",
            "hermesactive one",
            "hermesactive quiet",
            "hermesactive three",
            "hermesactive two",
        ]
    );

    // A write outside every session leaves nothing to read, and the store is
    // recorded as it now stands.
    change("INSERT INTO gateway_state VALUES ('heartbeat', '1')");
    assert_eq!(sessions("unrelated"), [(0, 3)]);
    assert_eq!(sessions("after-unrelated"), unread);

    change("UPDATE messages SET content = 'hermesactive rewritten' WHERE session_id = 'one'");
    assert_eq!(sessions("rewritten"), [(1, 2)]);

    // The archive keeps a session its store no longer has.
    change(
        "DELETE FROM messages WHERE session_id = 'three';
         DELETE FROM sessions WHERE id = 'three';",
    );
    assert_eq!(sessions("deleted"), [(0, 2)]);
    assert_eq!(sessions("after-deleted"), unread);
    assert!(archived_hermes_contents(home).contains(&"hermesactive three".to_owned()));

    assert_eq!(
        index_hermes_sessions(home, &hermes_home, "full", &["--full"]),
        [(1, 0), (2, 0)],
        "a full index must read every session"
    );
}

/// A store from before Hermes counted revisions cannot show that a message was
/// rewritten in place, so a change to it still means reading all of it.
#[test]
fn hermes_cli_rereads_a_changed_store_without_revisions_in_full() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let hermes_home = home.join("custom-hermes");
    let database = write_store(&hermes_home, "one", "hermesold one");
    let change = |id: &str, content: &str| {
        let conn = Connection::open(database.to_string_lossy().as_ref()).expect("reopen store");
        insert_session(
            &conn,
            id,
            None,
            None,
            None,
            Some(1_700_000_000.0),
            None,
            1,
            0,
            0,
        );
        insert_message(&conn, id, "user", content, 1_700_000_001.0);
    };
    change("two", "hermesold two");
    let sessions = |step: &str| index_hermes_sessions(home, &hermes_home, step, &[]);
    assert_eq!(sessions("first"), [(2, 0)]);
    assert!(sessions("unchanged").is_empty());
    change("three", "hermesold three");
    assert_eq!(sessions("changed"), [(3, 0)]);
}

/// Excluding an agent purges its history. Including it again must bring back
/// what its store still holds, though the store never changed.
#[test]
fn hermes_cli_restores_a_purged_agent_whose_store_is_unchanged() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let hermes_home = home.join("custom-hermes");
    write_revisioned_store(
        &hermes_home,
        &[("one", "hermespurge one"), ("two", "hermespurge two")],
    );
    let sessions = |step: &str| index_hermes_sessions(home, &hermes_home, step, &[]);
    assert_eq!(sessions("first"), [(2, 0)]);
    for action in ["exclude", "include"] {
        let mut command =
            isolated_command(Path::new(env!("CARGO_BIN_EXE_cass")), home, &hermes_home);
        command.args(["sources", "agents", action, "hermes"]);
        let output = assert_cmd::Command::from_std(command)
            .timeout(Duration::from_secs(180))
            .output()
            .expect("run CASS against an isolated Hermes store");
        assert!(output.status.success(), "{action} failed: {output:?}");
        assert_eq!(archived_hermes_contents(home), Vec::<String>::new());
    }
    assert_eq!(sessions("included-again"), [(2, 0)]);
    assert_eq!(
        archived_hermes_contents(home),
        ["hermespurge one", "hermespurge two"]
    );
}

/// #618: each Hermes store is one source boundary, so an indexer's ledger can
/// skip an unchanged store instead of re-reading every store on every run.
mod source_boundaries {
    use super::*;
    use franken_agent_detection::connectors::{SourceCompletion, SourceScanHooks};

    fn three_store_home(temp: &Path) -> PathBuf {
        let home = temp.join("hermes-home");
        write_store(&home, "root-session", "root history");
        write_store(&home.join("profiles/dev"), "dev-session", "dev history");
        write_store(&home.join("profiles/work"), "work-session", "work history");
        home
    }

    /// One source-boundary scan: `admit` decides each store and `deliver`
    /// receives each conversation. Returns the scan result and completions.
    fn boundary_scan(
        ctx: &ScanContext,
        admit: &mut dyn FnMut(&DiscoveredSourceFile) -> bool,
        deliver: &mut dyn FnMut(&NormalizedConversation) -> anyhow::Result<()>,
    ) -> (anyhow::Result<()>, Vec<SourceCompletion>) {
        let connector = runtime_connector();
        let mut completions = Vec::new();
        let mut complete = |completion: &SourceCompletion| {
            completions.push(completion.clone());
            Ok(())
        };
        let mut hooks = SourceScanHooks {
            should_scan_source: Some(admit),
            on_source_complete: Some(&mut complete),
        };
        let result = connector.scan_with_source_boundaries(ctx, &mut hooks, &mut |conversation| {
            deliver(&conversation)
        });
        (result, completions)
    }

    #[test]
    fn hermes_completes_each_store_and_reads_only_admitted_stores() {
        let temp = TempDir::new().unwrap();
        let home = three_store_home(temp.path());
        let ctx = explicit_context(&temp.path().join("cass-data"), &[&home]);
        assert!(runtime_connector().supports_source_boundaries());

        let mut contents = BTreeSet::new();
        let (result, completions) = boundary_scan(&ctx, &mut |_| true, &mut |conversation| {
            contents.insert(conversation.messages[0].content.clone());
            Ok(())
        });
        result.expect("first boundary scan");
        assert_eq!(
            contents,
            BTreeSet::from(["root history", "dev history", "work history"].map(String::from))
        );
        assert_eq!(
            completions.len(),
            3,
            "one completion per store: {completions:?}"
        );
        let discovered = runtime_connector().discover_source_files(&ctx).unwrap();
        for completion in &completions {
            assert_eq!(completion.conversations_emitted, 1, "{completion:?}");
            assert_eq!(completion.source.role, DiscoveredSourceRole::SqliteDatabase);
            assert!(
                discovered.contains(&completion.source),
                "a completion must name the store exactly as discovery does: {completion:?}"
            );
            assert!(
                completion
                    .required_sidecars
                    .iter()
                    .all(|sidecar| sidecar.required_for_reconstruction),
                "{completion:?}"
            );
        }

        // A ledger holding every store admits none, and nothing is read.
        let held: BTreeSet<PathBuf> = completions
            .iter()
            .map(|completion| completion.source.source_path.clone())
            .collect();
        let mut delivered = 0_usize;
        let (result, again) = boundary_scan(
            &ctx,
            &mut |source| !held.contains(&source.source_path),
            &mut |_| {
                delivered += 1;
                Ok(())
            },
        );
        result.expect("fully reused scan");
        assert_eq!((delivered, again.len()), (0, 0));

        // Admitting one store reads and completes only that store.
        let mut contents = Vec::new();
        let (result, only) = boundary_scan(
            &ctx,
            &mut |source| source.source_path.ends_with("profiles/dev/state.db"),
            &mut |conversation| {
                contents.push(conversation.messages[0].content.clone());
                Ok(())
            },
        );
        result.expect("one admitted store");
        assert_eq!(contents, ["dev history"]);
        assert_eq!(only.len(), 1, "{only:?}");
        assert!(
            only[0]
                .source
                .source_path
                .ends_with("profiles/dev/state.db")
        );
    }

    #[test]
    fn hermes_store_written_while_read_is_not_completed() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("hermes-home");
        let database = write_store(&home, "root-session", "root history");
        let ctx = explicit_context(&temp.path().join("cass-data"), &[&home]);

        let mut written = false;
        let (result, completions) = boundary_scan(&ctx, &mut |_| true, &mut |_| {
            if !written {
                let conn = Connection::open(database.to_string_lossy().as_ref())
                    .expect("reopen Hermes db");
                insert_message(
                    &conn,
                    "root-session",
                    "assistant",
                    "written mid-read",
                    1_700_000_002.0,
                );
                drop(conn);
                written = true;
            }
            Ok(())
        });
        result.expect("scan during a write");
        assert!(written);
        assert!(
            completions.is_empty(),
            "a store written during its read must stay eligible for the next scan: {completions:?}"
        );

        // Unchanged since, the next read is certified and includes the write.
        let mut messages = 0_usize;
        let (result, completions) = boundary_scan(&ctx, &mut |_| true, &mut |conversation| {
            messages += conversation.messages.len();
            Ok(())
        });
        result.expect("rescan");
        assert_eq!(messages, 2);
        assert_eq!(completions.len(), 1, "{completions:?}");
    }

    #[test]
    fn hermes_store_that_cannot_be_read_is_not_completed() {
        let temp = TempDir::new().unwrap();
        let home = three_store_home(temp.path());
        let corrupt = home.join("profiles/dev/state.db");
        fs::write(&corrupt, b"corrupt Hermes database").unwrap();
        let ctx = explicit_context(&temp.path().join("cass-data"), &[&home]);

        let mut contents = BTreeSet::new();
        let (result, completions) = boundary_scan(&ctx, &mut |_| true, &mut |conversation| {
            contents.insert(conversation.messages[0].content.clone());
            Ok(())
        });
        result.expect("a corrupt store must not stop the others");
        assert_eq!(
            contents,
            BTreeSet::from(["root history", "work history"].map(String::from))
        );
        assert_eq!(completions.len(), 2, "{completions:?}");
        assert!(
            completions
                .iter()
                .all(|completion| !completion.source.source_path.ends_with("dev/state.db")),
            "{completions:?}"
        );
    }

    #[test]
    fn hermes_store_is_not_completed_when_delivery_fails() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("hermes-home");
        write_store(&home, "root-session", "root history");
        let ctx = explicit_context(&temp.path().join("cass-data"), &[&home]);

        let (result, completions) = boundary_scan(&ctx, &mut |_| true, &mut |_| {
            anyhow::bail!("delivery refused")
        });
        assert!(result.is_err());
        assert!(completions.is_empty(), "{completions:?}");
    }
}

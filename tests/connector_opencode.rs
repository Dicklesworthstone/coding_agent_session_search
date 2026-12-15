//! Tests for the OpenCode connector's JSON and SQLite storage formats.

use coding_agent_search::connectors::opencode::OpenCodeConnector;
use coding_agent_search::connectors::{Connector, ScanContext};
use coding_agent_search::franken_sync::Connection;
use coding_agent_search::franken_sync::compat::ConnectionExt;
use coding_agent_search::franken_sync::params;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// Helper to create a JSON-based OpenCode storage structure
fn create_test_storage(dir: &std::path::Path, sessions: &[TestSession]) -> std::io::Result<()> {
    // Create directories
    fs::create_dir_all(dir.join("session"))?;
    fs::create_dir_all(dir.join("message"))?;
    fs::create_dir_all(dir.join("part"))?;

    for session in sessions {
        // Create project dir
        let project_dir = dir.join("session").join(&session.project_id);
        fs::create_dir_all(&project_dir)?;

        // Write session file
        let session_json = serde_json::json!({
            "id": session.id,
            "title": session.title,
            "directory": session.directory,
            "projectID": session.project_id,
            "time": {
                "created": session.created,
                "updated": session.updated
            }
        });
        fs::write(
            project_dir.join(format!("{}.json", session.id)),
            serde_json::to_string_pretty(&session_json)?,
        )?;

        // Create message directory for this session
        let msg_dir = dir.join("message").join(&session.id);
        fs::create_dir_all(&msg_dir)?;

        for msg in &session.messages {
            // Write message file
            let msg_json = serde_json::json!({
                "id": msg.id,
                "sessionID": session.id,
                "role": msg.role,
                "modelID": msg.model_id,
                "time": {
                    "created": msg.created
                }
            });
            fs::write(
                msg_dir.join(format!("{}.json", msg.id)),
                serde_json::to_string_pretty(&msg_json)?,
            )?;

            // Create part directory and write parts
            let part_dir = dir.join("part").join(&msg.id);
            fs::create_dir_all(&part_dir)?;

            for (i, part) in msg.parts.iter().enumerate() {
                let part_json = serde_json::json!({
                    "id": format!("part{}", i),
                    "messageID": msg.id,
                    "type": part.part_type,
                    "text": part.text,
                    "state": part.state.as_ref().map(|s| serde_json::json!({
                        "output": s
                    }))
                });
                fs::write(
                    part_dir.join(format!("part{}.json", i)),
                    serde_json::to_string_pretty(&part_json)?,
                )?;
            }
        }
    }

    Ok(())
}

struct TestSession {
    id: String,
    project_id: String,
    title: Option<String>,
    directory: Option<String>,
    created: Option<i64>,
    updated: Option<i64>,
    messages: Vec<TestMessage>,
}

struct TestMessage {
    id: String,
    role: String,
    model_id: Option<String>,
    created: Option<i64>,
    parts: Vec<TestPart>,
}

struct TestPart {
    part_type: String,
    text: Option<String>,
    state: Option<String>,
}

fn create_drizzle_opencode_db(path: &Path) -> Connection {
    let conn = Connection::open(path.to_string_lossy().as_ref()).expect("open opencode db");
    conn.execute_batch(
        "CREATE TABLE session (
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            slug TEXT NOT NULL,
            directory TEXT NOT NULL,
            title TEXT NOT NULL,
            version TEXT NOT NULL,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL
        );
        CREATE TABLE message (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            data TEXT NOT NULL
        );
        CREATE TABLE part (
            id TEXT PRIMARY KEY,
            message_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            data TEXT NOT NULL
        );",
    )
    .expect("create opencode drizzle tables");
    conn
}

fn sqlite_sidecar(database: &Path, suffix: &str) -> PathBuf {
    let mut path = database.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

/// Since FAD 224184d (pinned by e3455ac81 for #590), discovery reports each
/// OpenCode database followed by its existing `-wal` and `-shm` files, which
/// sit beside the resolved database and carry the database's origin. Check
/// exactly that shape, and return the databases in discovery order.
fn discovered_opencode_databases(
    sources: &[coding_agent_search::connectors::DiscoveredSourceFile],
) -> anyhow::Result<Vec<&coding_agent_search::connectors::DiscoveredSourceFile>> {
    use coding_agent_search::connectors::DiscoveredSourceRole;

    let mut databases = Vec::new();
    let mut rest = sources;
    while let Some((database, tail)) = rest.split_first() {
        anyhow::ensure!(
            database.role == DiscoveredSourceRole::SqliteDatabase,
            "a store must start with its database: {database:?}"
        );
        let resolved = fs::canonicalize(&database.source_path)?;
        let sidecars: Vec<PathBuf> = ["-wal", "-shm"]
            .into_iter()
            .map(|suffix| sqlite_sidecar(&resolved, suffix))
            .filter(|path| path.is_file())
            .collect();
        anyhow::ensure!(
            tail.len() >= sidecars.len(),
            "{database:?} lacks its sidecars {sidecars:?}"
        );
        let (own, tail) = tail.split_at(sidecars.len());
        for (source, expected) in own.iter().zip(&sidecars) {
            anyhow::ensure!(
                source.role == DiscoveredSourceRole::MetadataSidecar
                    && &source.source_path == expected
                    && source.origin == database.origin,
                "{source:?} is not the sidecar {expected:?} of {database:?}"
            );
        }
        databases.push(database);
        rest = tail;
    }
    Ok(databases)
}

const GH590_CREATED_AT: i64 = 1_700_000_000_000;

/// Synthetic OpenCode 2.4 fixture following GH #590's published schema.
/// Earlier inline content and newer split parts coexist during an upgrade.
fn gh590_session_part_database(path: &Path) -> anyhow::Result<Connection> {
    fs::create_dir_all(path.parent().expect("fixture database parent"))?;
    let conn = create_drizzle_opencode_db(path);
    conn.execute_batch(
        "CREATE TABLE session_v2 (
            id TEXT PRIMARY KEY, project_id TEXT NOT NULL,
            slug TEXT NOT NULL, directory TEXT NOT NULL, title TEXT,
            version TEXT NOT NULL, time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL
        );
        CREATE TABLE session_message (
            id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
            type TEXT NOT NULL, seq INTEGER NOT NULL,
            time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
            data TEXT NOT NULL
        );
        CREATE TABLE session_part (
            message_id TEXT NOT NULL, session_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT,
            time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY (message_id, ordinal),
            FOREIGN KEY (message_id) REFERENCES session_message(id) ON DELETE CASCADE,
            FOREIGN KEY (session_id) REFERENCES session_v2(id) ON DELETE CASCADE
        );",
    )?;
    conn.execute_compat(
        "INSERT INTO session_v2 VALUES (
            'ses_gh590', 'project', 'gh590', '/work/gh590',
            'OpenCode split parts', '2.4.4', ?1, ?2
        )",
        params![GH590_CREATED_AT, GH590_CREATED_AT + 10_000],
    )?;
    // IDs deliberately disagree with sequence order. The synthetic message
    // follows a missing assistant in affected archives, creating an idx gap.
    let messages = [
        (
            "msg_z_user",
            "user",
            10,
            serde_json::json!({"text":"gh590promptneedle"}),
        ),
        (
            "msg_a_answer",
            "assistant",
            20,
            serde_json::json!({
                "time":{"created":GH590_CREATED_AT + 2_000,"completed":GH590_CREATED_AT + 3_000},
                "agent":"build", "model":{"id":"provider/model-id","providerID":"openrouter","variant":"high"},
                "content":[], "finish":"tool-calls", "cost":0.0015,
                "tokens":{"input":15539,"output":62,"reasoning":7,"cache":{"read":2048,"write":3}}
            }),
        ),
        (
            "msg_y_synthetic",
            "synthetic",
            30,
            serde_json::json!({"text":"gh590syntheticneedle"}),
        ),
        // Missing content, with a tool that has not produced output yet.
        (
            "msg_b_tool",
            "assistant",
            40,
            serde_json::json!({
                "model":{"id":"provider/model-id","providerID":"openrouter"},
                "tokens":{"input":11,"output":3,"reasoning":0,"cache":{"read":0,"write":0}}
            }),
        ),
        (
            "msg_c_inline",
            "assistant",
            50,
            serde_json::json!({
                "model":{"id":"provider/model-id","providerID":"openrouter"},
                "content":[{"type":"text","text":"gh590inlineneedle"}],
                "tokens":{"input":5,"output":2,"reasoning":0,"cache":{"read":0,"write":0}}
            }),
        ),
    ];
    for (id, kind, seq, data) in messages {
        conn.execute_compat(
            "INSERT INTO session_message VALUES (?1, 'ses_gh590', ?2, ?3, ?4, ?4, ?5)",
            params![
                id,
                kind,
                seq,
                GH590_CREATED_AT + seq * 100,
                data.to_string()
            ],
        )?;
    }
    // Reverse insertion order and multi-digit ordinals distinguish numeric
    // part ordering from rowid, lexical ordering and timestamp ordering.
    for (message, ordinal, data) in [
        (
            "msg_a_answer",
            12,
            serde_json::json!({"type":"text","text":"gh590answerneedle"}),
        ),
        (
            "msg_a_answer",
            7,
            serde_json::json!({
                "type":"tool", "id":"call_execute", "name":"execute", "executed":false,
                "state":{"status":"completed", "input":{"command":"printf gh590inputneedle"},
                    "content":[{"type":"text","text":"gh590outputneedle"}]}
            }),
        ),
        (
            "msg_a_answer",
            3,
            serde_json::json!({"type":"reasoning","text":"gh590reasoningneedle"}),
        ),
        (
            "msg_a_answer",
            1,
            serde_json::json!({"type":"text","text":"first segment"}),
        ),
        (
            "msg_b_tool",
            0,
            serde_json::json!({
                "type":"tool", "id":"call_inspect", "name":"inspect",
                "state":{"status":"running", "input":{"path":"src/main.rs"}}
            }),
        ),
        // Downgrade/re-upgrade histories can keep both storage forms. The
        // provider orders split parts before the surviving inline suffix.
        (
            "msg_c_inline",
            0,
            serde_json::json!({"type":"text","text":"gh590splitprefixneedle"}),
        ),
    ] {
        conn.execute_compat(
            "INSERT INTO session_part VALUES (?1, 'ses_gh590', ?2, ?3, ?4, ?5, ?5, ?6)",
            params![
                message,
                ordinal,
                data["type"].as_str(),
                data["id"].as_str(),
                GH590_CREATED_AT + 100 - ordinal,
                data.to_string()
            ],
        )?;
    }
    Ok(conn)
}

fn gh590_scan(
    path: &Path,
) -> anyhow::Result<coding_agent_search::connectors::NormalizedConversation> {
    use coding_agent_search::connectors::{Origin, ScanRoot};

    // Older connectors consult the ambient home even for an explicit local
    // root. A remote-origin fixture root disables that fallback without
    // mutating process-global environment while other tests are running.
    let mut root = ScanRoot::local(path.to_path_buf());
    root.origin = Origin::remote("gh590-fixture");
    let ctx = ScanContext::with_roots(
        path.parent()
            .expect("fixture database parent")
            .to_path_buf(),
        vec![root],
        None,
    );
    let mut conversations = OpenCodeConnector::new().scan(&ctx)?;
    assert_eq!(conversations.len(), 1);
    Ok(conversations.remove(0))
}

fn gh590_fail_pending_tool(conn: &Connection) -> anyhow::Result<()> {
    // OpenCode writes an error without requiring state.content. Parent
    // session and message timestamps can remain unchanged for part updates.
    conn.execute_compat(
        "UPDATE session_part SET data = ?1, time_updated = ?2
         WHERE message_id = 'msg_b_tool' AND ordinal = 0",
        params![
            serde_json::json!({
                "type":"tool", "id":"call_inspect", "name":"inspect",
                "state":{"status":"error", "input":{"path":"src/main.rs"},
                    "error":{"type":"tool_execution", "message":"gh590errorneedle"}}
            })
            .to_string(),
            GH590_CREATED_AT + 10_500
        ],
    )?;
    Ok(())
}

#[test]
fn gh590_split_parts_preserve_assistant_order_invocations_and_api_usage() -> anyhow::Result<()> {
    use coding_agent_search::connectors::{TokenDataSource, extract_tokens_for_agent};

    let dir = TempDir::new()?;
    let path = dir.path().join("opencode.db");
    gh590_session_part_database(&path)?.close()?;
    let conversation = gh590_scan(&path)?;
    assert_eq!(conversation.metadata["opencode_schema"], "v2");
    assert_eq!(conversation.source_path, path.join("ses_gh590"));
    assert_eq!(conversation.messages.len(), 5);
    assert_eq!(
        conversation
            .messages
            .iter()
            .map(|m| m.idx)
            .collect::<Vec<_>>(),
        vec![0, 1, 2, 3, 4]
    );
    assert_eq!(conversation.messages[0].content, "gh590promptneedle");
    assert_eq!(conversation.messages[2].role, "user");
    assert_eq!(conversation.messages[2].content, "gh590syntheticneedle");
    let answer = &conversation.messages[1];
    assert_eq!(answer.role, "assistant");
    assert_eq!(answer.author.as_deref(), Some("provider/model-id"));
    assert_eq!(answer.created_at, Some(GH590_CREATED_AT + 2_000));
    assert_eq!(
        answer.content,
        "first segment\n\n[Reasoning]\ngh590reasoningneedle\n\n[Tool Output]\ngh590outputneedle\n\ngh590answerneedle"
    );
    assert_eq!(answer.invocations.len(), 1);
    assert_eq!(answer.invocations[0].name, "execute");
    assert_eq!(
        answer.invocations[0].call_id.as_deref(),
        Some("call_execute")
    );
    assert_eq!(
        answer.invocations[0].arguments,
        Some(serde_json::json!({"command":"printf gh590inputneedle"}))
    );
    let usage = extract_tokens_for_agent("opencode", &answer.extra, &answer.content, &answer.role);
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.model_name.as_deref(), Some("provider/model-id"));
    assert_eq!(usage.provider.as_deref(), Some("openrouter"));
    assert_eq!(usage.input_tokens, Some(15539));
    assert_eq!(usage.output_tokens, Some(62));
    assert_eq!(usage.thinking_tokens, Some(7));
    assert_eq!(usage.cache_read_tokens, Some(2048));
    assert_eq!(usage.cache_creation_tokens, Some(3));
    assert!(usage.has_tool_calls);
    assert_eq!(usage.tool_call_count, 1);
    let tool = &conversation.messages[3];
    assert_eq!(tool.role, "assistant");
    assert_eq!(tool.content, "[Tool: inspect]");
    assert_eq!(tool.invocations.len(), 1);
    assert_eq!(tool.invocations[0].call_id.as_deref(), Some("call_inspect"));
    assert_eq!(
        tool.invocations[0].arguments,
        Some(serde_json::json!({"path":"src/main.rs"}))
    );
    assert_eq!(
        conversation.messages[4].content,
        "gh590splitprefixneedle\n\ngh590inlineneedle"
    );
    let writer = Connection::open(path.to_string_lossy().as_ref())?;
    gh590_fail_pending_tool(&writer)?;
    writer.close()?;
    let failed = gh590_scan(&path)?;
    assert_eq!(failed.messages[3].content, "[Tool Error]\ngh590errorneedle");
    assert_eq!(failed.messages[3].invocations.len(), 1);
    assert_eq!(
        failed.messages[3].invocations[0].arguments,
        Some(serde_json::json!({"path":"src/main.rs"}))
    );
    Ok(())
}

fn gh590_cass(home: &Path, data: &Path, streaming: &str) -> assert_cmd::Command {
    let mut command = assert_cmd::Command::new(assert_cmd::cargo::cargo_bin!("cass"));
    command
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("APPDATA", home.join("AppData/Roaming"))
        .env("LOCALAPPDATA", home.join("AppData/Local"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env(
            "OPENCODE_SQLITE_DB",
            home.join(".local/share/opencode/opencode.db"),
        )
        .env("CASS_DATA_DIR", data)
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CASS_AUTO_REFRESH", "0")
        // `cass index` defers analytics writes unless they are requested
        // inline (c56e245d1); CASS_DEFER_ANALYTICS_UPDATES=0 only declines an
        // explicit deferral. The API usage assertions need the inline writes.
        .env("CASS_INLINE_ANALYTICS_UPDATES", "1")
        .env("CASS_STREAMING_INDEX", streaming)
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("RUST_MIN_STACK", "134217728")
        .env("RAYON_NUM_THREADS", "2")
        .current_dir(home)
        .timeout(std::time::Duration::from_secs(180));
    if let Ok(system_root) = dotenvy::var("SystemRoot") {
        command.env("SystemRoot", system_root);
    }
    command
}

fn gh590_hits(
    home: &Path,
    data: &Path,
    streaming: &str,
    needle: &str,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let output = gh590_cass(home, data, streaming)
        .args([
            "search",
            needle,
            "--agent",
            "opencode",
            "--mode",
            "lexical",
            "--json",
            "--no-maintenance",
            "--timeout",
            "10000",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let result: serde_json::Value = serde_json::from_slice(&output)?;
    Ok(result["hits"].as_array().expect("search results").clone())
}

/// Affected archives contain compacted message indices: the synthetic turn
/// occupies the missing assistant's future slot. A rescan must repair those
/// positions, retain native identities, and restore both search and analytics.
#[test]
fn gh590_plain_index_repairs_old_archives_without_changing_the_source() -> anyhow::Result<()> {
    use coding_agent_search::franken_sync::compat::RowExt;
    use coding_agent_search::model::types::{Agent, AgentKind};
    use coding_agent_search::storage::sqlite::FrankenStorage;
    use std::collections::BTreeMap;
    use std::time::{Duration, UNIX_EPOCH};

    let api_usage = |storage: &FrankenStorage| -> anyhow::Result<Vec<i64>> {
        let rows = storage.raw().query(
            "SELECT SUM(input_tokens), SUM(output_tokens), SUM(thinking_tokens),
                SUM(cache_read_tokens), SUM(cache_creation_tokens), COUNT(*)
             FROM token_usage WHERE data_source = 'api'",
        )?;
        Ok((0..6)
            .map(|column| rows[0].get_typed(column))
            .collect::<Result<_, _>>()?)
    };
    for streaming in ["0", "1"] {
        let dir = TempDir::new()?;
        let home = dir.path().join("home");
        let data = dir.path().join("data");
        fs::create_dir_all(&data)?;
        let source = home.join(".local/share/opencode/opencode.db");
        gh590_session_part_database(&source)?.close()?;
        fs::File::options()
            .write(true)
            .open(&source)?
            .set_modified(UNIX_EPOCH + Duration::from_millis(GH590_CREATED_AT as u64))?;
        let original_source = (fs::read(&source)?, fs::metadata(&source)?.modified()?);

        // Seed exactly the messages an old connector retained, through the
        // production canonical insertion API. The native database already
        // contains all parts and remains unchanged throughout recovery.
        let mut partial = gh590_scan(&source)?;
        partial.messages.retain(|message| {
            message.role == "user" || message.extra["message_id"] == "msg_c_inline"
        });
        // The formerly pinned connector retained native identity but not
        // model/API usage metadata, including for its surviving inline turn.
        for message in &mut partial.messages {
            if message.extra["message_id"] == "msg_c_inline" {
                message.content = "gh590inlineneedle".to_owned();
            }
            message
                .extra
                .as_object_mut()
                .expect("message metadata")
                .retain(|key, _| {
                    matches!(key.as_str(), "message_id" | "session_id" | "type" | "seq")
                });
        }
        coding_agent_search::connectors::reindex_messages(&mut partial.messages);
        assert_eq!(partial.messages.len(), 3);
        let partial = coding_agent_search::indexer::persist::map_to_internal(&partial);
        let archive = data.join("agent_search.db");
        let storage = FrankenStorage::open(&archive)?;
        let agent = storage.ensure_agent(&Agent {
            id: None,
            slug: "opencode".into(),
            name: "OpenCode".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let workspace = storage.ensure_workspace(Path::new("/work/gh590"), None)?;
        let initial = storage.insert_conversation_tree(agent, Some(workspace), &partial)?;
        let conversation_id = initial.conversation_id;
        let previous_ids: BTreeMap<_, _> = storage
            .fetch_messages(conversation_id)?
            .into_iter()
            .map(|message| {
                (
                    message.extra_json["message_id"]
                        .as_str()
                        .unwrap()
                        .to_string(),
                    message.id,
                )
            })
            .collect();
        let watermark = GH590_CREATED_AT + 86_400_000;
        storage.set_last_scan_ts(watermark)?;
        storage.set_connector_last_scan_ts("opencode", watermark)?;
        storage.raw().execute(
            "UPDATE meta SET value = 'inline-session-message-v2' WHERE key = 'scan_contract:connector:opencode'",
        )?;
        assert!(storage.connector_scan_states(&["opencode"])?["opencode"].scan_contract_pending);
        storage.close()?;

        gh590_cass(&home, &data, streaming)
            .args(["index", "--json", "--no-progress-events"])
            .assert()
            .success();
        let storage = FrankenStorage::open_readonly(&archive)?;
        assert_eq!(storage.list_conversations(10, 0)?.len(), 1);
        let restored = storage.fetch_messages(conversation_id)?;
        assert_eq!(restored.len(), 5, "streaming={streaming}: {restored:?}");
        assert_eq!(
            restored
                .iter()
                .map(|message| message.extra_json["message_id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![
                "msg_z_user",
                "msg_a_answer",
                "msg_y_synthetic",
                "msg_b_tool",
                "msg_c_inline"
            ],
            "the repaired transcript retains provider sequence order"
        );
        assert_eq!(
            restored
                .iter()
                .map(|message| message.idx)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 4]
        );
        for message in &restored {
            if let Some(previous_id) =
                previous_ids.get(message.extra_json["message_id"].as_str().unwrap())
            {
                assert_eq!(
                    &message.id, previous_id,
                    "existing native identities stay stable"
                );
            }
        }
        assert_eq!(restored[1].extra_json["cass"]["tool_call_count"], 1);
        assert_eq!(restored[3].extra_json["cass"]["tool_call_count"], 1);
        assert_eq!(restored[3].content, "[Tool: inspect]");
        assert!(!storage.connector_scan_states(&["opencode"])?["opencode"].scan_contract_pending);
        assert_eq!(
            api_usage(&storage)?,
            vec![15555, 67, 7, 2048, 3, 3],
            "each assistant's API usage is indexed once"
        );
        drop(storage);

        for needle in [
            "gh590promptneedle",
            "gh590syntheticneedle",
            "gh590answerneedle",
            "gh590reasoningneedle",
            "gh590outputneedle",
            "gh590splitprefixneedle",
            "gh590inlineneedle",
        ] {
            let hits = gh590_hits(&home, &data, streaming, needle)?;
            assert_eq!(hits.len(), 1, "streaming={streaming}, {needle}: {hits:?}");
            assert_eq!(hits[0]["conversation_id"], conversation_id);
            assert_eq!(hits[0]["agent"], "opencode");
        }
        // Both the next incremental pass and an explicit full reindex are
        // idempotent after the one-time repair.
        for args in [vec!["index", "--json"], vec!["index", "--full", "--json"]] {
            gh590_cass(&home, &data, streaming)
                .args(args)
                .assert()
                .success();
            let storage = FrankenStorage::open_readonly(&archive)?;
            assert_eq!(
                serde_json::to_value(storage.fetch_messages(conversation_id)?)?,
                serde_json::to_value(&restored)?,
                "repeat indexing preserves canonical identities and content"
            );
            assert_eq!(
                api_usage(&storage)?,
                vec![15555, 67, 7, 2048, 3, 3],
                "repeat indexing must not duplicate API usage"
            );
        }
        assert_eq!(
            (fs::read(&source)?, fs::metadata(&source)?.modified()?),
            original_source
        );

        // A tool failure can change only its split part. Its diagnostic
        // must replace the pending placeholder in the same canonical row.
        let writer = Connection::open(source.to_string_lossy().as_ref())?;
        gh590_fail_pending_tool(&writer)?;
        writer.close()?;
        let failed_source = (fs::read(&source)?, fs::metadata(&source)?.modified()?);
        gh590_cass(&home, &data, streaming)
            .args(["index", "--json", "--no-progress-events"])
            .assert()
            .success();
        let storage = FrankenStorage::open_readonly(&archive)?;
        let failed = storage.fetch_messages(conversation_id)?;
        assert_eq!(failed.len(), restored.len());
        assert_eq!(failed[3].id, restored[3].id);
        assert_eq!(failed[3].created_at, restored[3].created_at);
        assert_eq!(failed[3].content, "[Tool Error]\ngh590errorneedle");
        assert_eq!(failed[3].extra_json["cass"]["tool_call_count"], 1);
        assert_eq!(api_usage(&storage)?, vec![15555, 67, 7, 2048, 3, 3]);
        drop(storage);
        let hits = gh590_hits(&home, &data, streaming, "gh590errorneedle")?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["content"], failed[3].content);
        assert_eq!(hits[0]["conversation_id"], conversation_id);
        assert_eq!(
            (fs::read(&source)?, fs::metadata(&source)?.modified()?),
            failed_source
        );

        // OpenCode then completes the retried tool in place, keeping the same
        // native message ID, sequence and creation time. This revises both
        // searchable text and API usage without allocating another message.
        let writer = Connection::open(source.to_string_lossy().as_ref())?;
        writer.execute_compat(
            "UPDATE session_part SET data = ?1, time_updated = ?2
             WHERE message_id = 'msg_b_tool' AND ordinal = 0",
            params![
                serde_json::json!({
                    "type":"tool", "id":"call_inspect", "name":"inspect",
                    "state":{"status":"completed", "input":{"path":"src/main.rs"},
                        "content":[{"type":"text","text":"gh590completedneedle"}]}
                })
                .to_string(),
                GH590_CREATED_AT + 11_000
            ],
        )?;
        writer.execute_compat(
            "UPDATE session_message SET data = ?1, time_updated = ?2 WHERE id = 'msg_b_tool'",
            params![
                serde_json::json!({
                    "content":[], "finish":"stop",
                    "time":{"created":GH590_CREATED_AT + 4_000,"completed":GH590_CREATED_AT + 11_000},
                    "model":{"id":"provider/model-id","providerID":"openrouter"},
                    "tokens":{"input":31,"output":8,"reasoning":2,"cache":{"read":4,"write":1}}
                }).to_string(),
                GH590_CREATED_AT + 11_000
            ],
        )?;
        writer.close()?;
        let completed_source = (fs::read(&source)?, fs::metadata(&source)?.modified()?);
        gh590_cass(&home, &data, streaming)
            .args(["index", "--json", "--no-progress-events"])
            .assert()
            .success();
        let storage = FrankenStorage::open_readonly(&archive)?;
        let completed = storage.fetch_messages(conversation_id)?;
        assert_eq!(completed.len(), restored.len());
        assert_eq!(
            completed
                .iter()
                .map(|message| message.id)
                .collect::<Vec<_>>(),
            restored
                .iter()
                .map(|message| message.id)
                .collect::<Vec<_>>()
        );
        assert_eq!(completed[3].content, "[Tool Output]\ngh590completedneedle");
        assert_eq!(completed[3].extra_json["cass"]["tool_call_count"], 1);
        assert_eq!(api_usage(&storage)?, vec![15575, 72, 9, 2052, 4, 3]);
        drop(storage);
        let hits = gh590_hits(&home, &data, streaming, "gh590completedneedle")?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["content"], completed[3].content);
        assert_eq!(hits[0]["conversation_id"], conversation_id);
        assert!(
            gh590_hits(&home, &data, streaming, "inspect")?.is_empty(),
            "the prior tool-only placeholder must leave the lexical index"
        );
        assert!(
            gh590_hits(&home, &data, streaming, "gh590errorneedle")?.is_empty(),
            "the replaced failure diagnostic must leave the lexical index"
        );
        gh590_cass(&home, &data, streaming)
            .args(["index", "--json"])
            .assert()
            .success();
        let storage = FrankenStorage::open_readonly(&archive)?;
        assert_eq!(
            serde_json::to_value(storage.fetch_messages(conversation_id)?)?,
            serde_json::to_value(completed)?
        );
        assert_eq!(api_usage(&storage)?, vec![15575, 72, 9, 2052, 4, 3]);
        assert_eq!(
            (fs::read(&source)?, fs::metadata(&source)?.modified()?),
            completed_source
        );
    }
    Ok(())
}

/// A completed v2 scan can still have omitted hybrid content and error-only
/// tool results. Repair those archived rows even when another store fails,
/// then retry the unreadable store without requiring a new source timestamp.
#[test]
fn gh590_plain_index_repairs_v2_content_despite_an_unreadable_store() -> anyhow::Result<()> {
    use coding_agent_search::model::types::{Agent, AgentKind};
    use coding_agent_search::storage::sqlite::FrankenStorage;
    use std::time::{Duration, UNIX_EPOCH};

    for streaming in ["0", "1"] {
        let dir = TempDir::new()?;
        let home = dir.path().join("home");
        let data = dir.path().join("data");
        fs::create_dir_all(&data)?;
        let source = home.join(".local/share/opencode/opencode.db");
        let good = gh590_session_part_database(&source)?;
        gh590_fail_pending_tool(&good)?;
        good.close()?;

        // The secondary store includes stale copies plus one distinct
        // session with an unreadable split part. Healthy native ownership
        // must survive this later error without reviving the stale copies.
        let broken_source = home.join(".config/opencode/opencode.db");
        let broken = gh590_session_part_database(&broken_source)?;
        broken.execute_compat(
            "INSERT INTO session_v2 VALUES (
                'ses_gh590_broken', 'project', 'broken', '/work/gh590',
                'Unreadable split part', '2.4.4', ?1, ?1
            )",
            params![GH590_CREATED_AT],
        )?;
        broken.execute_compat(
            "INSERT INTO session_message VALUES (
                'msg_gh590_broken', 'ses_gh590_broken', 'assistant', 1, ?1, ?1, ?2
            )",
            params![
                GH590_CREATED_AT,
                serde_json::json!({"content":[]}).to_string()
            ],
        )?;
        broken.execute_compat(
            "INSERT INTO session_part VALUES (
                'msg_gh590_broken', 'ses_gh590_broken', 0, 'text', NULL, ?1, ?1, X'80'
            )",
            params![GH590_CREATED_AT],
        )?;
        broken.close()?;
        let old_mtime = UNIX_EPOCH + Duration::from_millis(GH590_CREATED_AT as u64);
        let mut originals = Vec::new();
        for path in [&source, &broken_source] {
            fs::File::options()
                .write(true)
                .open(path)?
                .set_modified(old_mtime)?;
            originals.push((
                path.clone(),
                fs::read(path)?,
                fs::metadata(path)?.modified()?,
            ));
        }

        // Seed the exact omissions left by the first session_part reader,
        // with its successful scan contract and all canonical IDs in place.
        let mut previous = gh590_scan(&source)?;
        for message in &mut previous.messages {
            match message.extra["message_id"].as_str() {
                Some("msg_b_tool") => message.content = "[Tool: inspect]".to_owned(),
                Some("msg_c_inline") => message.content = "gh590inlineneedle".to_owned(),
                _ => {}
            }
        }
        let previous = coding_agent_search::indexer::persist::map_to_internal(&previous);
        let archive = data.join("agent_search.db");
        let storage = FrankenStorage::open(&archive)?;
        let agent = storage.ensure_agent(&Agent {
            id: None,
            slug: "opencode".into(),
            name: "OpenCode".into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let workspace = storage.ensure_workspace(Path::new("/work/gh590"), None)?;
        let conversation_id = storage
            .insert_conversation_tree(agent, Some(workspace), &previous)?
            .conversation_id;
        let previous_ids = storage
            .fetch_messages(conversation_id)?
            .iter()
            .map(|message| message.id)
            .collect::<Vec<_>>();
        let watermark = GH590_CREATED_AT + 86_400_000;
        storage.set_last_scan_ts(watermark)?;
        storage.set_connector_last_scan_ts("opencode", watermark)?;
        storage.raw().execute(
            "UPDATE meta SET value = 'session-part-v2' WHERE key = 'scan_contract:connector:opencode'",
        )?;
        assert!(storage.connector_scan_states(&["opencode"])?["opencode"].scan_contract_pending);
        storage.close()?;

        let output = gh590_cass(&home, &data, streaming)
            .args(["index", "--json", "--no-progress-events"])
            .output()?;
        assert_eq!(
            output.status.code(),
            Some(9),
            "streaming={streaming}: {output:?}"
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let connector = report["indexing_stats"]["connectors"]
            .as_array()
            .expect("connector summaries")
            .iter()
            .find(|connector| connector["name"] == "opencode")
            .expect("OpenCode scan report");
        assert!(
            connector["error"]
                .as_str()
                .expect("store read error")
                .contains(broken_source.to_string_lossy().as_ref()),
            "streaming={streaming}: {connector}"
        );
        let storage = FrankenStorage::open_readonly(&archive)?;
        let state = storage.connector_scan_states(&["opencode"])?["opencode"];
        assert_eq!(state.last_scan_ts, Some(watermark));
        assert!(
            state.scan_contract_pending,
            "the failed store remains retryable"
        );
        assert_eq!(storage.list_conversations(10, 0)?.len(), 1);
        let restored = storage.fetch_messages(conversation_id)?;
        assert_eq!(
            restored
                .iter()
                .map(|message| message.id)
                .collect::<Vec<_>>(),
            previous_ids
        );
        assert_eq!(restored[3].content, "[Tool Error]\ngh590errorneedle");
        assert_eq!(
            restored[4].content,
            "gh590splitprefixneedle\n\ngh590inlineneedle"
        );
        drop(storage);
        for needle in [
            "gh590errorneedle",
            "gh590splitprefixneedle",
            "gh590inlineneedle",
        ] {
            let hits = gh590_hits(&home, &data, streaming, needle)?;
            assert_eq!(hits.len(), 1, "streaming={streaming}, {needle}: {hits:?}");
            assert_eq!(hits[0]["conversation_id"], conversation_id);
        }
        for (path, bytes, mtime) in &originals {
            assert_eq!(&fs::read(path)?, bytes);
            assert_eq!(&fs::metadata(path)?.modified()?, mtime);
        }

        let writer = Connection::open(broken_source.to_string_lossy().as_ref())?;
        writer.execute_compat(
            "UPDATE session_part SET data = ?1 WHERE message_id = 'msg_gh590_broken'",
            params![serde_json::json!({"type":"text","text":"gh590recoveredneedle"}).to_string()],
        )?;
        writer.close()?;
        fs::File::options()
            .write(true)
            .open(&broken_source)?
            .set_modified(old_mtime)?;
        gh590_cass(&home, &data, streaming)
            .args(["index", "--json", "--no-progress-events"])
            .assert()
            .success();
        let storage = FrankenStorage::open_readonly(&archive)?;
        let state = storage.connector_scan_states(&["opencode"])?["opencode"];
        assert!(!state.scan_contract_pending);
        assert!(
            state
                .last_scan_ts
                .is_some_and(|timestamp| timestamp > watermark)
        );
        assert_eq!(storage.list_conversations(10, 0)?.len(), 2);
        assert_eq!(
            serde_json::to_value(storage.fetch_messages(conversation_id)?)?,
            serde_json::to_value(&restored)?,
            "retry keeps the already repaired canonical rows unchanged"
        );
        drop(storage);
        let hits = gh590_hits(&home, &data, streaming, "gh590recoveredneedle")?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["content"], "gh590recoveredneedle");
        assert_ne!(hits[0]["conversation_id"], conversation_id);
        assert_eq!(fs::read(&source)?, originals[0].1);
        assert_eq!(fs::metadata(&source)?.modified()?, originals[0].2);
    }
    Ok(())
}

// The child owns its OpenCode environment. Changing the parent environment
// would race other libtest threads that resolve the same default database.
#[test]
fn named_local_opencode_source_is_scoped_to_its_configured_roots() -> anyhow::Result<()> {
    use coding_agent_search::connectors::{ScanRoot, get_connector_factories};

    const FIXTURE: &str = "CASS_TEST_OPENCODE_NAMED_LOCAL_FIXTURE";
    let Some(dir) = std::env::var_os(FIXTURE) else {
        let fixture = TempDir::new()?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "named_local_opencode_source_is_scoped_to_its_configured_roots",
            ])
            .env(FIXTURE, fixture.path())
            .env("HOME", fixture.path())
            .env("USERPROFILE", fixture.path())
            .env("XDG_DATA_HOME", fixture.path().join("xdg"))
            .env("XDG_CONFIG_HOME", fixture.path().join("config"))
            .env("APPDATA", fixture.path().join("appdata"))
            .env("LOCALAPPDATA", fixture.path().join("local"))
            .env("OPENCODE_SQLITE_DB", fixture.path().join("default.db"))
            .env_remove("OPENCODE_STORAGE_ROOT")
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        anyhow::ensure!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return Ok(());
    };
    let dir = PathBuf::from(dir);
    let selected = dir.join("backup");
    fs::create_dir(&selected)?;
    let selected_db = selected.join("opencode.db");
    for (db, id) in [
        (dir.join("default.db"), "default"),
        (selected_db.clone(), "selected"),
    ] {
        let conn = create_drizzle_opencode_db(&db);
        conn.execute_compat(
            "INSERT INTO session VALUES (?1, 'project', 'slug', '/work', 'title', 'v1', 1234, 1234)",
            params![id],
        )?;
        conn.execute_compat(
            "INSERT INTO message VALUES ('msg', ?1, 1234, 1234, '{\"role\":\"user\"}')",
            params![id],
        )?;
        conn.execute_compat(
            "INSERT INTO part VALUES ('part', 'msg', ?1, 1234, 1234, '{\"type\":\"text\",\"text\":\"marker\"}')",
            params![id],
        )?;
    }

    let connector = get_connector_factories()
        .into_iter()
        .find(|(name, _)| *name == "opencode")
        .expect("OpenCode factory")
        .1();
    let empty = dir.join("other");
    fs::create_dir(&empty)?;
    let default = ScanContext::local_default(empty.clone(), None);
    let ordinary = connector.scan(&default)?;
    assert_eq!(ordinary.len(), 1);
    assert_eq!(ordinary[0].external_id.as_deref(), Some("default"));

    // A targeted retry of one database with the ordinary local source ID
    // must not read the unrelated default.db exposed to this process.
    let explicit = ScanContext::with_roots(
        selected_db.clone(),
        vec![ScanRoot::local(selected_db.clone())],
        None,
    );
    let files = connector.discover_source_files(&explicit)?;
    let databases = discovered_opencode_databases(&files)?;
    assert_eq!(databases.len(), 1);
    assert_eq!(databases[0].source_path, selected_db);
    assert_eq!(databases[0].origin, explicit.scan_roots[0].origin);
    let conversations = connector.scan(&explicit)?;
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].external_id.as_deref(), Some("selected"));

    for path in [selected.clone(), selected_db.clone(), empty.clone()] {
        let mut root = ScanRoot::local(path.clone());
        root.origin.source_id = "local-backup".into();
        let scoped = ScanContext::with_roots(path.clone(), vec![root.clone()], None);
        let sources = connector.discover_source_files(&scoped)?;
        let conversations = connector.scan(&scoped)?;
        if path == empty {
            assert!(sources.is_empty());
            assert!(conversations.is_empty());
        } else {
            let databases = discovered_opencode_databases(&sources)?;
            assert_eq!(databases.len(), 1);
            assert_eq!(databases[0].source_path, selected_db);
            assert_eq!(databases[0].origin, root.origin);
            assert_eq!(conversations.len(), 1);
            assert_eq!(conversations[0].external_id.as_deref(), Some("selected"));
        }
    }
    // A caller explicitly combining named and default local inputs retains
    // both stores. A real SSH root already disables the ambient fallback.
    let mut named = ScanRoot::local(selected);
    named.origin.source_id = "local-backup".into();
    for (origin, expected) in [
        (coding_agent_search::connectors::Origin::local(), 2),
        (coding_agent_search::connectors::Origin::remote("mirror"), 1),
    ] {
        let mut other = ScanRoot::local(empty.clone());
        other.origin = origin;
        let ctx = ScanContext::with_roots(empty.clone(), vec![named.clone(), other], None);
        let sources = connector.discover_source_files(&ctx)?;
        let databases = discovered_opencode_databases(&sources)?;
        assert_eq!(databases.len(), expected);
        assert!(
            databases
                .iter()
                .any(|source| source.source_path == selected_db && source.origin == named.origin)
        );
        assert_eq!(connector.scan(&ctx)?.len(), expected);
    }
    Ok(())
}

/// A named root owns its database's WAL and shared-memory files. The reader
/// reports them beside the resolved database, also when the configured path
/// is the database file itself, a symlink to it, a directory holding such a
/// symlink, or a symlink to the store's directory.
#[cfg(unix)]
#[test]
fn named_local_opencode_root_owns_its_database_sidecars() -> anyhow::Result<()> {
    use coding_agent_search::connectors::{DiscoveredSourceRole, ScanRoot};

    let dir = TempDir::new()?;
    let store = dir.path().join("store");
    fs::create_dir(&store)?;
    let database = store.join("opencode.db");
    let writer = create_drizzle_opencode_db(&database);
    writer.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
         INSERT INTO session VALUES ('linked', 'project', 'slug', '/work', 'title', 'v1', 1234, 1234);
         INSERT INTO message VALUES ('msg', 'linked', 1234, 1234, '{\"role\":\"user\"}');
         INSERT INTO part VALUES ('part', 'msg', 'linked', 1234, 1234, '{\"type\":\"text\",\"text\":\"marker\"}');",
    )?;
    let wal = sqlite_sidecar(&fs::canonicalize(&database)?, "-wal");
    assert!(
        fs::metadata(&wal)?.len() > 32,
        "the open writer keeps a WAL"
    );
    let linked = dir.path().join("linked");
    fs::create_dir(&linked)?;
    let alias = linked.join("opencode.db");
    std::os::unix::fs::symlink(&database, &alias)?;
    // A configured directory that is itself a symlink to the store's directory.
    let linked_store = dir.path().join("linked-store");
    std::os::unix::fs::symlink(&store, &linked_store)?;

    let connector = OpenCodeConnector::new();
    for (path, expected) in [
        (linked_store.clone(), linked_store.join("opencode.db")),
        (database.clone(), database.clone()),
        (alias.clone(), alias.clone()),
        (linked.clone(), alias.clone()),
    ] {
        let mut root = ScanRoot::local(path.clone());
        root.origin.source_id = "local-backup".into();
        let ctx = ScanContext::with_roots(path.clone(), vec![root.clone()], None);
        let sources = connector
            .discover_source_files(&ctx)
            .map_err(|error| anyhow::anyhow!("{path:?}: {error:#}"))?;
        let databases = discovered_opencode_databases(&sources)?;
        assert_eq!(databases.len(), 1, "{path:?}: {sources:?}");
        assert_eq!(databases[0].source_path, expected);
        assert_eq!(databases[0].origin, root.origin);
        assert!(
            sources.iter().any(|source| source.source_path == wal
                && source.role == DiscoveredSourceRole::MetadataSidecar),
            "{path:?}: {sources:?}"
        );
        let conversations = connector.scan(&ctx)?;
        assert_eq!(conversations.len(), 1, "{path:?}");
        assert_eq!(conversations[0].external_id.as_deref(), Some("linked"));
    }
    drop(writer);
    Ok(())
}

#[test]
fn explicit_opencode_wal_watch_indexes_a_commit_with_unchanged_main_file() -> anyhow::Result<()> {
    use std::time::Duration;

    let home = TempDir::new()?;
    let store = home.path().join(".local/share/opencode");
    fs::create_dir_all(&store)?;
    let database = store.join("opencode.db");
    let writer = create_drizzle_opencode_db(&database);
    writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")?;

    let append_session = |id: &str| -> anyhow::Result<()> {
        writer.execute_compat(
            "INSERT INTO session VALUES (?1, 'project', 'slug', '/work', 'history', 'v1', 1234, 1234)",
            params![id],
        )?;
        writer.execute_compat(
            "INSERT INTO message VALUES (?1, ?1, 1234, 1234, '{\"role\":\"user\"}')",
            params![id],
        )?;
        let text = serde_json::json!({"type": "text", "text": id}).to_string();
        writer.execute_compat(
            "INSERT INTO part VALUES (?1, ?1, ?1, 1234, 1234, ?2)",
            params![id, text],
        )?;
        Ok(())
    };
    let command = || {
        let mut cmd = assert_cmd::Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        cmd.env_clear()
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("PATH", "")
            .env("APPDATA", home.path().join("AppData/Roaming"))
            .env("LOCALAPPDATA", home.path().join("AppData/Local"))
            .env("XDG_CONFIG_HOME", home.path().join(".config"))
            .env("XDG_DATA_HOME", home.path().join(".local/share"))
            .env("CASS_DATA_DIR", home.path().join("cass-data"))
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .env("CASS_AUTO_REFRESH", "0")
            .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
            .env("RUST_MIN_STACK", "134217728")
            .env("RAYON_NUM_THREADS", "2")
            .current_dir(home.path())
            .timeout(Duration::from_secs(120));
        if let Some(root) = std::env::var_os("SystemRoot") {
            cmd.env("SystemRoot", root);
        }
        cmd
    };
    let hits = |needle: &str| -> anyhow::Result<Vec<serde_json::Value>> {
        let out = command()
            .args([
                "search",
                needle,
                "--mode",
                "lexical",
                "--json",
                "--no-maintenance",
            ])
            .output()?;
        anyhow::ensure!(out.status.success(), "search failed: {out:?}");
        let body: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        Ok(body["hits"].as_array().expect("search hit array").clone())
    };

    append_session("firstopencodewalneedle")?;
    command()
        .args(["index", "--full", "--json"])
        .assert()
        .success();
    assert_eq!(hits("firstopencodewalneedle")?.len(), 1);

    let main_before = (fs::read(&database)?, fs::metadata(&database)?.modified()?);
    let wal = store.join("opencode.db-wal");
    append_session("secondopencodewalneedle")?;
    assert!(fs::metadata(&wal)?.len() > 32);
    assert_eq!(
        (fs::read(&database)?, fs::metadata(&database)?.modified()?),
        main_before
    );
    assert!(hits("secondopencodewalneedle")?.is_empty());
    command()
        .args(["index", "--watch-once"])
        .arg(&wal)
        .args(["--json", "--no-progress-events"])
        .assert()
        .success();
    let found = hits("secondopencodewalneedle")?;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["agent"], "opencode");
    assert_eq!(found[0]["content"], "secondopencodewalneedle");
    assert_eq!(hits("firstopencodewalneedle")?.len(), 1);
    Ok(())
}

#[test]
fn opencode_parses_json_fixture() {
    let fixture_root = PathBuf::from("tests/fixtures/opencode_json");
    let conn = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: fixture_root.clone(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = conn.scan(&ctx).expect("scan");
    assert_eq!(convs.len(), 1);
    let c = &convs[0];
    assert_eq!(c.title.as_deref(), Some("OpenCode JSON Session"));
    assert_eq!(c.messages.len(), 2);
    assert_eq!(c.workspace, Some(PathBuf::from("/tmp/test-project")));
}

#[test]
fn opencode_parses_drizzle_sqlite_schema() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("opencode.db");
    let conn = create_drizzle_opencode_db(&db_path);

    conn.execute_compat(
        "INSERT INTO session (
            id, project_id, slug, directory, title, version, time_created, time_updated
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            "ses_drizzle_1",
            "proj_drizzle",
            "drizzle-session",
            "/work/opencode",
            "Generate data-lib AGENTS.md",
            "1.14.46",
            1_769_920_193_873_i64,
            1_769_920_194_000_i64
        ],
    )
    .expect("insert session");
    conn.execute_compat(
        "INSERT INTO message (id, session_id, time_created, time_updated, data)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            "msg_user_1",
            "ses_drizzle_1",
            1_769_920_193_900_i64,
            1_769_920_193_950_i64,
            r#"{"role":"user","path":{"cwd":"/work/opencode","root":"/work/opencode"}}"#
        ],
    )
    .expect("insert message");
    conn.execute_compat(
        "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            "part_text_1",
            "msg_user_1",
            "ses_drizzle_1",
            1_769_920_193_910_i64,
            1_769_920_193_910_i64,
            r#"{"id":"part_text_1","type":"text","text":"Explain the current OpenCode Drizzle schema"}"#
        ],
    )
    .expect("insert part");
    drop(conn);

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector
        .scan(&ctx)
        .expect("opencode drizzle sqlite scan should succeed");

    assert_eq!(convs.len(), 1);
    let conv = &convs[0];
    assert_eq!(conv.agent_slug, "opencode");
    assert_eq!(conv.external_id.as_deref(), Some("ses_drizzle_1"));
    assert_eq!(conv.title.as_deref(), Some("Generate data-lib AGENTS.md"));
    assert_eq!(conv.workspace, Some(PathBuf::from("/work/opencode")));
    assert_eq!(conv.messages.len(), 1);
    assert_eq!(conv.messages[0].role, "user");
    assert!(conv.messages[0].content.contains("OpenCode Drizzle schema"));
}

/// GH #504: OpenCode 2.0.x keeps new sessions only in `session_v2` /
/// `session_message` (next to the 1.x tables); a 1.x session migrated to 2.x
/// keeps its id in both. Both must come out of a real connector scan, once each.
#[test]
fn opencode_scan_indexes_v2_only_and_migrated_sessions_once() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("opencode.db");
    let conn = create_drizzle_opencode_db(&db_path);
    conn.execute_batch(
        "CREATE TABLE session_v2 (
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            parent_id TEXT,
            slug TEXT NOT NULL,
            directory TEXT NOT NULL,
            title TEXT,
            version TEXT NOT NULL,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            time_archived INTEGER
        );
        CREATE TABLE session_message (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            type TEXT NOT NULL,
            seq INTEGER NOT NULL,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            data TEXT NOT NULL
        );",
    )
    .expect("create opencode 2.x tables");

    // The migrated session: 1.x rows ...
    conn.execute_compat(
        "INSERT INTO session (id, project_id, slug, directory, title, version, time_created, time_updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            "ses_migrated",
            "proj_v2",
            "migrated",
            "/work/opencode",
            "1.x title",
            "1.14.46",
            1_769_920_193_873_i64,
            1_769_920_194_000_i64
        ],
    )
    .expect("insert 1.x session");
    conn.execute_compat(
        "INSERT INTO message (id, session_id, time_created, time_updated, data)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            "msg_v1",
            "ses_migrated",
            1_769_920_193_900_i64,
            1_769_920_193_900_i64,
            r#"{"role":"user"}"#
        ],
    )
    .expect("insert 1.x message");
    conn.execute_compat(
        "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            "part_v1",
            "msg_v1",
            "ses_migrated",
            1_769_920_193_910_i64,
            1_769_920_193_910_i64,
            r#"{"type":"text","text":"copy left behind in the 1.x tables"}"#
        ],
    )
    .expect("insert 1.x part");
    // ... and its 2.x copy, plus a session that exists only in 2.x.
    for (id, title) in [
        ("ses_migrated", "2.x title"),
        ("ses_v2only", "Started on 2.x"),
    ] {
        conn.execute_compat(
            "INSERT INTO session_v2 (id, project_id, slug, directory, title, version, time_created, time_updated)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id,
                "proj_v2",
                id,
                "/work/opencode",
                title,
                "2.0.16",
                1_790_000_000_000_i64,
                1_790_000_010_000_i64
            ],
        )
        .expect("insert 2.x session");
    }
    let rows = [
        (
            "msg_m1",
            "ses_migrated",
            "user",
            1,
            r#"{"text":"migrated prompt in 2.x"}"#,
        ),
        (
            "msg_s0",
            "ses_v2only",
            "agent-switched",
            0,
            r#"{"agent":"build"}"#,
        ),
        (
            "msg_s1",
            "ses_v2only",
            "user",
            1,
            r#"{"text":"unmistakable v2 only phrase"}"#,
        ),
        (
            "msg_s2",
            "ses_v2only",
            "assistant",
            2,
            r#"{"model":{"id":"gpt-5","providerID":"openai"},"content":[{"type":"text","text":"answered on 2.x"}]}"#,
        ),
        (
            "msg_s3",
            "ses_v2only",
            "idle",
            3,
            r#"{"outcome":"succeeded"}"#,
        ),
    ];
    for (id, session_id, kind, seq, data) in rows {
        conn.execute_compat(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                session_id,
                kind,
                seq,
                1_790_000_000_000_i64 + seq,
                1_790_000_000_000_i64 + seq,
                data
            ],
        )
        .expect("insert 2.x message");
    }
    drop(conn);

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let mut convs = connector
        .scan(&ctx)
        .expect("opencode 2.x scan should succeed");
    convs.sort_by(|a, b| a.external_id.cmp(&b.external_id));

    let ids: Vec<Option<&str>> = convs.iter().map(|c| c.external_id.as_deref()).collect();
    assert_eq!(ids, vec![Some("ses_migrated"), Some("ses_v2only")]);

    let migrated = &convs[0];
    assert_eq!(migrated.title.as_deref(), Some("2.x title"));
    let migrated_text: Vec<&str> = migrated
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .collect();
    assert_eq!(migrated_text, vec!["migrated prompt in 2.x"]);

    let v2_only = &convs[1];
    assert_eq!(v2_only.title.as_deref(), Some("Started on 2.x"));
    assert_eq!(v2_only.workspace, Some(PathBuf::from("/work/opencode")));
    let turns: Vec<(&str, &str)> = v2_only
        .messages
        .iter()
        .map(|m| (m.role.as_str(), m.content.as_str()))
        .collect();
    assert_eq!(
        turns,
        vec![
            ("user", "unmistakable v2 only phrase"),
            ("assistant", "answered on 2.x")
        ]
    );
    assert_eq!(v2_only.messages[1].author.as_deref(), Some("gpt-5"));
}

#[test]
fn opencode_parses_created_storage() {
    let dir = TempDir::new().unwrap();
    create_test_storage(
        dir.path(),
        &[TestSession {
            id: "test-session-1".into(),
            project_id: "proj1".into(),
            title: Some("My Test Session".into()),
            directory: Some("/home/user/project".into()),
            created: Some(1000),
            updated: Some(5000),
            messages: vec![
                TestMessage {
                    id: "msg1".into(),
                    role: "user".into(),
                    model_id: None,
                    created: Some(1000),
                    parts: vec![TestPart {
                        part_type: "text".into(),
                        text: Some("Hello world".into()),
                        state: None,
                    }],
                },
                TestMessage {
                    id: "msg2".into(),
                    role: "assistant".into(),
                    model_id: Some("claude-3".into()),
                    created: Some(2000),
                    parts: vec![TestPart {
                        part_type: "text".into(),
                        text: Some("Hi there!".into()),
                        state: None,
                    }],
                },
            ],
        }],
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);

    let c = &convs[0];
    assert_eq!(c.title, Some("My Test Session".to_string()));
    assert_eq!(c.workspace, Some(PathBuf::from("/home/user/project")));
    assert_eq!(c.messages.len(), 2);
    assert_eq!(c.messages[0].content, "Hello world");
    assert_eq!(c.messages[1].content, "Hi there!");
    assert_eq!(c.messages[1].author, Some("claude-3".to_string()));
}

#[test]
fn opencode_handles_multiple_sessions() {
    let dir = TempDir::new().unwrap();
    create_test_storage(
        dir.path(),
        &[
            TestSession {
                id: "session-a".into(),
                project_id: "proj1".into(),
                title: Some("Session A".into()),
                directory: None,
                created: Some(1000),
                updated: None,
                messages: vec![TestMessage {
                    id: "msg-a1".into(),
                    role: "user".into(),
                    model_id: None,
                    created: Some(1000),
                    parts: vec![TestPart {
                        part_type: "text".into(),
                        text: Some("Message A".into()),
                        state: None,
                    }],
                }],
            },
            TestSession {
                id: "session-b".into(),
                project_id: "proj2".into(),
                title: Some("Session B".into()),
                directory: None,
                created: Some(2000),
                updated: None,
                messages: vec![TestMessage {
                    id: "msg-b1".into(),
                    role: "user".into(),
                    model_id: None,
                    created: Some(2000),
                    parts: vec![TestPart {
                        part_type: "text".into(),
                        text: Some("Message B".into()),
                        state: None,
                    }],
                }],
            },
        ],
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 2);

    let titles: Vec<_> = convs.iter().filter_map(|c| c.title.as_deref()).collect();
    assert!(titles.contains(&"Session A"));
    assert!(titles.contains(&"Session B"));
}

#[test]
fn opencode_handles_tool_parts() {
    let dir = TempDir::new().unwrap();
    create_test_storage(
        dir.path(),
        &[TestSession {
            id: "tool-session".into(),
            project_id: "proj1".into(),
            title: Some("Tool Session".into()),
            directory: None,
            created: Some(1000),
            updated: None,
            messages: vec![TestMessage {
                id: "tool-msg".into(),
                role: "assistant".into(),
                model_id: None,
                created: Some(1000),
                parts: vec![
                    TestPart {
                        part_type: "text".into(),
                        text: Some("Let me check that file.".into()),
                        state: None,
                    },
                    TestPart {
                        part_type: "tool".into(),
                        text: None,
                        state: Some("file contents here".into()),
                    },
                ],
            }],
        }],
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);

    let content = &convs[0].messages[0].content;
    assert!(content.contains("Let me check that file."));
    assert!(content.contains("[Tool Output]"));
    assert!(content.contains("file contents here"));
}

#[test]
fn opencode_handles_reasoning_parts() {
    let dir = TempDir::new().unwrap();
    create_test_storage(
        dir.path(),
        &[TestSession {
            id: "reasoning-session".into(),
            project_id: "proj1".into(),
            title: Some("Reasoning Session".into()),
            directory: None,
            created: Some(1000),
            updated: None,
            messages: vec![TestMessage {
                id: "reasoning-msg".into(),
                role: "assistant".into(),
                model_id: None,
                created: Some(1000),
                parts: vec![
                    TestPart {
                        part_type: "reasoning".into(),
                        text: Some("I need to think about this...".into()),
                        state: None,
                    },
                    TestPart {
                        part_type: "text".into(),
                        text: Some("The answer is 42.".into()),
                        state: None,
                    },
                ],
            }],
        }],
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);

    let content = &convs[0].messages[0].content;
    assert!(content.contains("[Reasoning]"));
    assert!(content.contains("I need to think about this..."));
    assert!(content.contains("The answer is 42."));
}

#[test]
fn opencode_sets_correct_agent_slug() {
    let dir = TempDir::new().unwrap();
    create_test_storage(
        dir.path(),
        &[TestSession {
            id: "slug-test".into(),
            project_id: "proj1".into(),
            title: Some("Test".into()),
            directory: None,
            created: Some(1000),
            updated: None,
            messages: vec![TestMessage {
                id: "msg".into(),
                role: "user".into(),
                model_id: None,
                created: Some(1000),
                parts: vec![TestPart {
                    part_type: "text".into(),
                    text: Some("test".into()),
                    state: None,
                }],
            }],
        }],
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0].agent_slug, "opencode");
}

#[test]
fn opencode_handles_empty_storage() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("session")).unwrap();
    fs::create_dir_all(dir.path().join("message")).unwrap();
    fs::create_dir_all(dir.path().join("part")).unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert!(convs.is_empty());
}

#[test]
fn opencode_handles_missing_storage() {
    let dir = TempDir::new().unwrap();
    // Don't create any directories

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert!(convs.is_empty());
}

#[test]
fn opencode_orders_messages_by_timestamp() {
    let dir = TempDir::new().unwrap();
    create_test_storage(
        dir.path(),
        &[TestSession {
            id: "order-session".into(),
            project_id: "proj1".into(),
            title: Some("Order Test".into()),
            directory: None,
            created: Some(1000),
            updated: None,
            messages: vec![
                TestMessage {
                    id: "msg-late".into(),
                    role: "user".into(),
                    model_id: None,
                    created: Some(3000),
                    parts: vec![TestPart {
                        part_type: "text".into(),
                        text: Some("third".into()),
                        state: None,
                    }],
                },
                TestMessage {
                    id: "msg-early".into(),
                    role: "user".into(),
                    model_id: None,
                    created: Some(1000),
                    parts: vec![TestPart {
                        part_type: "text".into(),
                        text: Some("first".into()),
                        state: None,
                    }],
                },
                TestMessage {
                    id: "msg-middle".into(),
                    role: "user".into(),
                    model_id: None,
                    created: Some(2000),
                    parts: vec![TestPart {
                        part_type: "text".into(),
                        text: Some("second".into()),
                        state: None,
                    }],
                },
            ],
        }],
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);

    let msgs = &convs[0].messages;
    assert_eq!(msgs[0].content, "first");
    assert_eq!(msgs[1].content, "second");
    assert_eq!(msgs[2].content, "third");
}

#[test]
fn opencode_assigns_sequential_indices() {
    let dir = TempDir::new().unwrap();
    create_test_storage(
        dir.path(),
        &[TestSession {
            id: "idx-session".into(),
            project_id: "proj1".into(),
            title: Some("Index Test".into()),
            directory: None,
            created: Some(1000),
            updated: None,
            messages: vec![
                TestMessage {
                    id: "m0".into(),
                    role: "user".into(),
                    model_id: None,
                    created: Some(1000),
                    parts: vec![TestPart {
                        part_type: "text".into(),
                        text: Some("first".into()),
                        state: None,
                    }],
                },
                TestMessage {
                    id: "m1".into(),
                    role: "assistant".into(),
                    model_id: None,
                    created: Some(2000),
                    parts: vec![TestPart {
                        part_type: "text".into(),
                        text: Some("second".into()),
                        state: None,
                    }],
                },
                TestMessage {
                    id: "m2".into(),
                    role: "user".into(),
                    model_id: None,
                    created: Some(3000),
                    parts: vec![TestPart {
                        part_type: "text".into(),
                        text: Some("third".into()),
                        state: None,
                    }],
                },
            ],
        }],
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);

    let msgs = &convs[0].messages;
    for (i, msg) in msgs.iter().enumerate() {
        assert_eq!(msg.idx, i as i64);
    }
}

#[test]
fn opencode_title_fallback_to_first_message() {
    let dir = TempDir::new().unwrap();
    create_test_storage(
        dir.path(),
        &[TestSession {
            id: "no-title".into(),
            project_id: "proj1".into(),
            title: None, // No title
            directory: None,
            created: Some(1000),
            updated: None,
            messages: vec![TestMessage {
                id: "msg".into(),
                role: "user".into(),
                model_id: None,
                created: Some(1000),
                parts: vec![TestPart {
                    part_type: "text".into(),
                    text: Some("This is the first message content".into()),
                    state: None,
                }],
            }],
        }],
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);

    // Title should fall back to first line of first message
    assert_eq!(
        convs[0].title,
        Some("This is the first message content".to_string())
    );
}

#[test]
fn opencode_computes_started_ended_at() {
    let dir = TempDir::new().unwrap();
    create_test_storage(
        dir.path(),
        &[TestSession {
            id: "time-session".into(),
            project_id: "proj1".into(),
            title: Some("Time Test".into()),
            directory: None,
            created: Some(500),  // Session created at 500
            updated: Some(4000), // Session updated at 4000
            messages: vec![
                TestMessage {
                    id: "m0".into(),
                    role: "user".into(),
                    model_id: None,
                    created: Some(1000),
                    parts: vec![TestPart {
                        part_type: "text".into(),
                        text: Some("first".into()),
                        state: None,
                    }],
                },
                TestMessage {
                    id: "m1".into(),
                    role: "assistant".into(),
                    model_id: None,
                    created: Some(3000),
                    parts: vec![TestPart {
                        part_type: "text".into(),
                        text: Some("last".into()),
                        state: None,
                    }],
                },
            ],
        }],
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);

    // started_at comes from session time.created
    assert_eq!(convs[0].started_at, Some(500));
    // ended_at comes from session time.updated
    assert_eq!(convs[0].ended_at, Some(4000));
}

#[test]
fn opencode_skips_sessions_without_messages() {
    let dir = TempDir::new().unwrap();

    // Create session dir but no messages
    let project_dir = dir.path().join("session").join("proj1");
    fs::create_dir_all(&project_dir).unwrap();

    let session_json = serde_json::json!({
        "id": "empty-session",
        "title": "Empty Session",
        "projectID": "proj1"
    });
    fs::write(
        project_dir.join("empty-session.json"),
        serde_json::to_string_pretty(&session_json).unwrap(),
    )
    .unwrap();

    // Create empty message directory
    fs::create_dir_all(dir.path().join("message").join("empty-session")).unwrap();
    fs::create_dir_all(dir.path().join("part")).unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();

    // Should skip sessions without messages
    assert!(convs.is_empty());
}

#[test]
fn opencode_metadata_contains_session_id() {
    let dir = TempDir::new().unwrap();
    create_test_storage(
        dir.path(),
        &[TestSession {
            id: "meta-test".into(),
            project_id: "proj1".into(),
            title: Some("Meta Test".into()),
            directory: None,
            created: Some(1000),
            updated: None,
            messages: vec![TestMessage {
                id: "msg".into(),
                role: "user".into(),
                model_id: None,
                created: Some(1000),
                parts: vec![TestPart {
                    part_type: "text".into(),
                    text: Some("test".into()),
                    state: None,
                }],
            }],
        }],
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);

    let metadata = &convs[0].metadata;
    assert_eq!(
        metadata.get("session_id").and_then(|v| v.as_str()),
        Some("meta-test")
    );
    assert_eq!(
        metadata.get("project_id").and_then(|v| v.as_str()),
        Some("proj1")
    );
}

#[test]
fn opencode_external_id_is_session_id() {
    let dir = TempDir::new().unwrap();
    create_test_storage(
        dir.path(),
        &[TestSession {
            id: "external-id-test".into(),
            project_id: "proj1".into(),
            title: Some("External ID Test".into()),
            directory: None,
            created: Some(1000),
            updated: None,
            messages: vec![TestMessage {
                id: "msg".into(),
                role: "user".into(),
                model_id: None,
                created: Some(1000),
                parts: vec![TestPart {
                    part_type: "text".into(),
                    text: Some("test".into()),
                    state: None,
                }],
            }],
        }],
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);

    assert_eq!(convs[0].external_id.as_deref(), Some("external-id-test"));
}

// =============================================================================
// Edge Case Tests (TST.CON)
// =============================================================================

#[test]
fn opencode_handles_corrupted_session_json() {
    let dir = TempDir::new().unwrap();

    // Create session dir with corrupted JSON
    let project_dir = dir.path().join("session").join("proj1");
    fs::create_dir_all(&project_dir).unwrap();
    fs::create_dir_all(dir.path().join("message")).unwrap();
    fs::create_dir_all(dir.path().join("part")).unwrap();

    // Write corrupted JSON (not valid JSON)
    fs::write(
        project_dir.join("corrupted-session.json"),
        "{ this is not valid json at all",
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    // Should not panic, just skip the corrupted file
    let convs = connector.scan(&ctx).unwrap();
    assert!(convs.is_empty());
}

#[test]
fn opencode_handles_partial_session_data() {
    let dir = TempDir::new().unwrap();

    // Create session with minimal required fields only
    let project_dir = dir.path().join("session").join("proj1");
    fs::create_dir_all(&project_dir).unwrap();
    fs::create_dir_all(dir.path().join("message")).unwrap();
    fs::create_dir_all(dir.path().join("part")).unwrap();

    // Session JSON with only id and projectID (no title, no directory, no time)
    let session_json = serde_json::json!({
        "id": "minimal-session",
        "projectID": "proj1"
    });
    fs::write(
        project_dir.join("minimal-session.json"),
        serde_json::to_string_pretty(&session_json).unwrap(),
    )
    .unwrap();

    // Add a message
    let msg_dir = dir.path().join("message").join("minimal-session");
    fs::create_dir_all(&msg_dir).unwrap();
    let msg_json = serde_json::json!({
        "id": "msg1",
        "sessionID": "minimal-session",
        "role": "user"
    });
    fs::write(
        msg_dir.join("msg1.json"),
        serde_json::to_string_pretty(&msg_json).unwrap(),
    )
    .unwrap();

    // Add a part
    let part_dir = dir.path().join("part").join("msg1");
    fs::create_dir_all(&part_dir).unwrap();
    let part_json = serde_json::json!({
        "id": "part1",
        "messageID": "msg1",
        "type": "text",
        "text": "Hello from partial session"
    });
    fs::write(
        part_dir.join("part1.json"),
        serde_json::to_string_pretty(&part_json).unwrap(),
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);

    let c = &convs[0];
    // Bead 7k7pl: assert the TITLE FALLBACK content, not just its
    // presence. The test name (`..._falls_back_to_first_message...`)
    // + the inline comment state a clear contract: title equals a
    // prefix of the first message content when no explicit title is
    // set. A regression that fell back to a placeholder like
    // `"(untitled)"` or empty-string would slip past `.is_some()`
    // but fires here.
    let title = c
        .title
        .as_deref()
        .expect("opencode must fall back to first-message content as title");
    assert!(
        title.contains("Hello from partial session"),
        "title should contain (a prefix of) the first message content; \
         got title={title:?}"
    );
    // Workspace should be None since directory wasn't provided
    assert!(c.workspace.is_none());
    assert_eq!(c.messages.len(), 1);
    assert!(c.messages[0].content.contains("Hello from partial session"));
}

#[test]
fn opencode_handles_unicode_content() {
    let dir = TempDir::new().unwrap();
    create_test_storage(
        dir.path(),
        &[TestSession {
            id: "unicode-session".into(),
            project_id: "proj1".into(),
            title: Some("Unicode Test 你好".into()),
            directory: Some("/home/用户/项目".into()),
            created: Some(1000),
            updated: None,
            messages: vec![
                TestMessage {
                    id: "msg1".into(),
                    role: "user".into(),
                    model_id: None,
                    created: Some(1000),
                    parts: vec![TestPart {
                        part_type: "text".into(),
                        text: Some("Hello 世界! 🚀 émojis and Ümlauts café".into()),
                        state: None,
                    }],
                },
                TestMessage {
                    id: "msg2".into(),
                    role: "assistant".into(),
                    model_id: Some("claude-3".into()),
                    created: Some(2000),
                    parts: vec![TestPart {
                        part_type: "text".into(),
                        text: Some("日本語 한국어 ภาษาไทย العربية".into()),
                        state: None,
                    }],
                },
            ],
        }],
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);

    let c = &convs[0];
    // Title should preserve Unicode
    assert!(c.title.as_ref().unwrap().contains("你好"));
    // Workspace path should preserve Unicode
    assert!(
        c.workspace
            .as_ref()
            .unwrap()
            .to_str()
            .unwrap()
            .contains("用户")
    );
    // Messages should preserve Unicode
    assert!(c.messages[0].content.contains("世界"));
    assert!(c.messages[0].content.contains("🚀"));
    assert!(c.messages[0].content.contains("café"));
    assert!(c.messages[1].content.contains("日本語"));
    assert!(c.messages[1].content.contains("العربية"));
}

#[test]
fn opencode_handles_very_long_session() {
    let dir = TempDir::new().unwrap();

    // Create a session with many messages to test performance
    let mut messages = Vec::new();
    for i in 0..200 {
        messages.push(TestMessage {
            id: format!("msg{}", i),
            role: if i % 2 == 0 {
                "user".into()
            } else {
                "assistant".into()
            },
            model_id: if i % 2 == 1 {
                Some("claude-3".into())
            } else {
                None
            },
            created: Some(1000 + i as i64),
            parts: vec![TestPart {
                part_type: "text".into(),
                text: Some(format!(
                    "Message number {} with some content to make it realistic",
                    i
                )),
                state: None,
            }],
        });
    }

    create_test_storage(
        dir.path(),
        &[TestSession {
            id: "long-session".into(),
            project_id: "proj1".into(),
            title: Some("Long Session Test".into()),
            directory: None,
            created: Some(1000),
            updated: Some(2000),
            messages,
        }],
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };

    let start = std::time::Instant::now();
    let convs = connector.scan(&ctx).unwrap();
    let elapsed = start.elapsed();

    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0].messages.len(), 200);

    // Verify indices are sequential
    for (i, msg) in convs[0].messages.iter().enumerate() {
        assert_eq!(msg.idx, i as i64);
    }

    // Should complete in reasonable time (< 5 seconds)
    assert!(
        elapsed.as_secs() < 5,
        "Parsing 200 messages took too long: {:?}",
        elapsed
    );
}

#[test]
fn opencode_handles_empty_message_parts() {
    let dir = TempDir::new().unwrap();
    create_test_storage(
        dir.path(),
        &[TestSession {
            id: "empty-parts-session".into(),
            project_id: "proj1".into(),
            title: Some("Empty Parts Test".into()),
            directory: None,
            created: Some(1000),
            updated: None,
            messages: vec![
                TestMessage {
                    id: "valid-msg".into(),
                    role: "user".into(),
                    model_id: None,
                    created: Some(1000),
                    parts: vec![TestPart {
                        part_type: "text".into(),
                        text: Some("Valid message".into()),
                        state: None,
                    }],
                },
                TestMessage {
                    id: "empty-parts-msg".into(),
                    role: "assistant".into(),
                    model_id: None,
                    created: Some(2000),
                    parts: vec![], // No parts
                },
            ],
        }],
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);

    // Should have at least the valid message
    assert!(!convs[0].messages.is_empty());
    assert!(
        convs[0]
            .messages
            .iter()
            .any(|m| m.content.contains("Valid message"))
    );
}

#[test]
fn opencode_handles_null_text_parts() {
    let dir = TempDir::new().unwrap();
    create_test_storage(
        dir.path(),
        &[TestSession {
            id: "null-text-session".into(),
            project_id: "proj1".into(),
            title: Some("Null Text Test".into()),
            directory: None,
            created: Some(1000),
            updated: None,
            messages: vec![TestMessage {
                id: "null-text-msg".into(),
                role: "assistant".into(),
                model_id: None,
                created: Some(1000),
                parts: vec![
                    TestPart {
                        part_type: "text".into(),
                        text: None, // Null text
                        state: None,
                    },
                    TestPart {
                        part_type: "text".into(),
                        text: Some("Valid text".into()),
                        state: None,
                    },
                ],
            }],
        }],
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);

    // Should have the message with valid text
    assert!(!convs[0].messages.is_empty());
    assert!(convs[0].messages[0].content.contains("Valid text"));
}

#[test]
fn opencode_handles_deeply_nested_project_dirs() {
    let dir = TempDir::new().unwrap();

    // Create deeply nested project structure
    let deep_project_id = "very/deeply/nested/project";
    let project_dir = dir.path().join("session").join(deep_project_id);
    fs::create_dir_all(&project_dir).unwrap();
    fs::create_dir_all(dir.path().join("message")).unwrap();
    fs::create_dir_all(dir.path().join("part")).unwrap();

    let session_json = serde_json::json!({
        "id": "nested-session",
        "title": "Nested Project Session",
        "projectID": deep_project_id,
        "directory": "/home/user/nested/project"
    });
    fs::write(
        project_dir.join("nested-session.json"),
        serde_json::to_string_pretty(&session_json).unwrap(),
    )
    .unwrap();

    // Add message
    let msg_dir = dir.path().join("message").join("nested-session");
    fs::create_dir_all(&msg_dir).unwrap();
    let msg_json = serde_json::json!({
        "id": "msg1",
        "sessionID": "nested-session",
        "role": "user"
    });
    fs::write(
        msg_dir.join("msg1.json"),
        serde_json::to_string_pretty(&msg_json).unwrap(),
    )
    .unwrap();

    // Add part
    let part_dir = dir.path().join("part").join("msg1");
    fs::create_dir_all(&part_dir).unwrap();
    let part_json = serde_json::json!({
        "id": "part1",
        "messageID": "msg1",
        "type": "text",
        "text": "Content from nested project"
    });
    fs::write(
        part_dir.join("part1.json"),
        serde_json::to_string_pretty(&part_json).unwrap(),
    )
    .unwrap();

    let connector = OpenCodeConnector::new();
    let ctx = ScanContext {
        data_dir: dir.path().to_path_buf(),
        scan_roots: Vec::new(),
        since_ts: None,
        progress_tick: None,
    };
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);

    let c = &convs[0];
    assert_eq!(c.title, Some("Nested Project Session".to_string()));
    assert!(
        c.messages[0]
            .content
            .contains("Content from nested project")
    );
}

/// GH #601: OpenCode 1.14.x creates a `session_message` table with no `seq`
/// column next to its authoritative 1.x `message`/`part` tables (OpenCode's own
/// later migration empties that table before adding `seq`). Such a store, empty
/// or populated, must index cleanly from the 1.x tables instead of failing every
/// run with `no such column: seq` (exit 9).
#[test]
fn gh601_opencode_1x_store_with_seqless_session_message_indexes_cleanly() -> anyhow::Result<()> {
    for populated in [false, true] {
        let dir = TempDir::new()?;
        let home = dir.path().join("home");
        let data = dir.path().join("data");
        fs::create_dir_all(&data)?;
        let source = home.join(".local/share/opencode/opencode.db");
        fs::create_dir_all(source.parent().expect("opencode dir"))?;
        let conn = create_drizzle_opencode_db(&source);
        conn.execute_batch(
            "CREATE TABLE session_message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                type TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                data TEXT NOT NULL
            );",
        )?;
        if populated {
            conn.execute_compat(
                "INSERT INTO session (
                    id, project_id, slug, directory, title, version, time_created, time_updated
                 ) VALUES ('ses_gh601', 'proj_gh601', 'gh601', '/work/gh601', 'gh601 session',
                           '1.14.48', 1769920193873, 1769920194000)",
                params![],
            )?;
            conn.execute_compat(
                "INSERT INTO message (id, session_id, time_created, time_updated, data)
                 VALUES ('msg_gh601', 'ses_gh601', 1769920193900, 1769920193950,
                         '{\"role\":\"user\",\"path\":{\"cwd\":\"/work/gh601\",\"root\":\"/work/gh601\"}}')",
                params![],
            )?;
            conn.execute_compat(
                "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
                 VALUES ('prt_gh601', 'msg_gh601', 'ses_gh601', 1769920193910, 1769920193910,
                         '{\"id\":\"prt_gh601\",\"type\":\"text\",\"text\":\"gh601seqlessneedle\"}')",
                params![],
            )?;
        }
        drop(conn);

        for args in [vec!["index", "--full", "--json"], vec!["index", "--json"]] {
            let output = gh590_cass(&home, &data, "1")
                .args(&args)
                .output()
                .expect("run cass index");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "populated={populated} {args:?} exited {:?}\nstdout: {stdout}\nstderr: {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                !stdout.contains("no such column"),
                "populated={populated} {args:?}: {stdout}"
            );
        }
        let hits = gh590_hits(&home, &data, "1", "gh601seqlessneedle")?;
        assert_eq!(
            hits.len(),
            usize::from(populated),
            "populated={populated}: {hits:?}"
        );
    }
    Ok(())
}

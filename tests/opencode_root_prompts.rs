//! Integration and real-CLI tests for GH #613:
//! OpenCode root human prompts vs synthetic/generated messages and child sessions.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use anyhow::Result;
use coding_agent_search::connectors::{NormalizedConversation, NormalizedMessage};
use coding_agent_search::franken_sync::Connection;
use coding_agent_search::franken_sync::compat::{ConnectionExt, RowExt};
use coding_agent_search::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
use coding_agent_search::search::query::{FieldMask, SearchClient, SearchFilters};
use coding_agent_search::search::tantivy::{TantivyIndex, expected_index_dir};
use coding_agent_search::storage::sqlite::FrankenStorage;
use serde_json::{Value, json};
use tempfile::TempDir;

const CREATED_AT: i64 = 1_776_300_000_000;

fn create_gh613_opencode_db(db_path: &Path, include_assistant: bool) -> Result<()> {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(db_path.to_string_lossy().as_ref())?;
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
             time_updated INTEGER NOT NULL
         );
         CREATE TABLE session_message (
             id TEXT PRIMARY KEY,
             session_id TEXT NOT NULL,
             type TEXT NOT NULL,
             seq INTEGER NOT NULL,
             time_created INTEGER NOT NULL,
             time_updated INTEGER NOT NULL,
             data TEXT NOT NULL
         );
         CREATE TABLE session_part (
             message_id TEXT NOT NULL,
             session_id TEXT NOT NULL,
             ordinal INTEGER NOT NULL,
             type TEXT NOT NULL,
             call_id TEXT,
             time_created INTEGER NOT NULL,
             time_updated INTEGER NOT NULL,
             data TEXT NOT NULL,
             PRIMARY KEY (message_id, ordinal)
         );",
    )?;

    conn.execute_batch(&format!(
        "INSERT INTO session_v2 VALUES
             ('ses_root', 'project', NULL, 'root', '/work', 'Root', '2.5.0', {CREATED_AT}, {CREATED_AT}),
             ('ses_child', 'project', 'ses_root', 'child', '/work', 'Child', '2.5.0', {t1}, {t1});
         INSERT INTO session_message VALUES
             ('msg_human', 'ses_root', 'user', 1, {CREATED_AT}, {CREATED_AT}, '{{\"text\":\"maplehuman\"}}'),
             ('msg_synth', 'ses_root', 'synthetic', 2, {t2}, {t2}, '{{\"text\":\"maplecontext\"}}'),
             ('msg_child', 'ses_child', 'user', 1, {t3}, {t3}, '{{\"text\":\"maplechild\"}}');",
        t1 = CREATED_AT + 1_000,
        t2 = CREATED_AT + 2_000,
        t3 = CREATED_AT + 3_000,
    ))?;

    if include_assistant {
        conn.execute_batch(&format!(
            "INSERT INTO session_message VALUES
                 ('msg_asst', 'ses_root', 'assistant', 3, {t4}, {t4}, '{{\"model\":{{\"id\":\"claude-sonnet\",\"providerID\":\"anthropic\"}},\"content\":[]}}');
             INSERT INTO session_part VALUES
                 ('msg_asst', 'ses_root', 0, 'text', NULL, {t4}, {t4}, '{{\"type\":\"text\",\"text\":\"mapleassistant\"}}');",
            t4 = CREATED_AT + 4_000,
        ))?;
    }

    conn.close()?;
    Ok(())
}

fn isolated_cass(
    home: &Path,
    data_dir: &Path,
    skip_subagents: &str,
    streaming: &str,
) -> assert_cmd::Command {
    let mut cmd = assert_cmd::Command::new(assert_cmd::cargo::cargo_bin!("cass"));
    cmd.env_clear()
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
        .env("CASS_DATA_DIR", data_dir)
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_SKIP_SUBAGENTS", skip_subagents)
        .env("CASS_STREAMING_INDEX", streaming)
        .env("CODING_AGENT_SEARCH_NO_UPDATE_PROMPT", "1")
        .env("RUST_MIN_STACK", "134217728")
        .env("RAYON_NUM_THREADS", "2")
        .current_dir(home)
        .timeout(std::time::Duration::from_secs(180));
    if let Ok(system_root) = dotenvy::var("SystemRoot") {
        cmd.env("SystemRoot", system_root);
    }
    cmd
}

fn run_search_json(
    home: &Path,
    data_dir: &Path,
    query: &str,
    extra_args: &[&str],
) -> Result<Value> {
    let mut args = vec![
        "search",
        query,
        "--mode",
        "lexical",
        "--json",
        "--no-maintenance",
        "--timeout",
        "10000",
    ];
    args.extend_from_slice(extra_args);
    let output = isolated_cass(home, data_dir, "0", "0")
        .args(&args)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    Ok(serde_json::from_slice(&output)?)
}

fn hit_contents(payload: &Value) -> BTreeSet<String> {
    payload["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .filter_map(|hit| hit["content"].as_str().map(ToOwned::to_owned))
        .collect()
}

#[test]
fn gh613_fresh_index_default_keeps_all_and_root_prompts_filters_cleanly() -> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path().join("home");
    let data_dir = tmp.path().join("archive");
    let opencode_db = home.join(".local/share/opencode/opencode.db");
    create_gh613_opencode_db(&opencode_db, true)?;
    let opencode_bytes_before = fs::read(&opencode_db)?;

    isolated_cass(&home, &data_dir, "0", "0")
        .args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success();

    assert_eq!(
        fs::read(&opencode_db)?,
        opencode_bytes_before,
        "indexing must not mutate opencode.db"
    );

    // Verify fresh indexing persisted parent_id in canonical conversation metadata.
    let db_path = data_dir.join("agent_search.db");
    let storage = FrankenStorage::open_readonly(&db_path)?;
    let convs = storage.list_conversations(10, 0)?;
    assert_eq!(convs.len(), 2);
    let mut meta_by_id = std::collections::HashMap::new();
    for conv in convs {
        meta_by_id.insert(conv.external_id.expect("external_id"), conv.metadata_json);
    }
    assert_eq!(meta_by_id["ses_root"]["parent_id"], Value::Null);
    assert_eq!(meta_by_id["ses_child"]["parent_id"], json!("ses_root"));
    drop(storage);

    // 1. Default search keeps all message kinds searchable.
    let default_payload = run_search_json(&home, &data_dir, "maple", &[])?;
    assert_eq!(
        hit_contents(&default_payload),
        BTreeSet::from([
            "mapleassistant".to_string(),
            "maplechild".to_string(),
            "maplecontext".to_string(),
            "maplehuman".to_string(),
        ])
    );

    // 2. --root-prompts returns ONLY the root human prompt and honest counts/meta.
    let filtered_payload = run_search_json(
        &home,
        &data_dir,
        "maple",
        &["--root-prompts", "--robot-meta"],
    )?;
    assert_eq!(
        hit_contents(&filtered_payload),
        BTreeSet::from(["maplehuman".to_string()])
    );
    assert_eq!(filtered_payload["count"], 1);
    assert_eq!(filtered_payload["total_matches"], 1);
    assert_eq!(
        filtered_payload["_meta"]["effective"]["filters"]["root_prompts"],
        json!(true)
    );

    // 3. Negative controls: synthetic, child, and assistant terms return 0 hits.
    for excluded_term in ["maplecontext", "maplechild", "mapleassistant"] {
        let negative = run_search_json(&home, &data_dir, excluded_term, &["--root-prompts"])?;
        assert!(
            hit_contents(&negative).is_empty(),
            "expected 0 hits for excluded term {excluded_term}, got: {negative}"
        );
    }

    assert_eq!(
        fs::read(&opencode_db)?,
        opencode_bytes_before,
        "searching must not mutate opencode.db"
    );

    // 4. Verify SQLite FTS5 fallback, SQLite message scan fallback (*wildcard*),
    //    and empty-query browse_by_date also honor root_prompts_only.
    let no_index = tmp.path().join("absent-lexical-index");
    let sqlite_only =
        SearchClient::open(&no_index, Some(&db_path))?.expect("open sqlite-only search client");
    let root_filters = SearchFilters {
        root_prompts_only: true,
        ..Default::default()
    };

    // Prefix query (`maple*`) exercises SQLite FTS5 directly (since tokens are
    // `maplehuman`/`maplecontext`/`maplechild`/`mapleassistant`).
    let fts_default =
        sqlite_only.search("maple*", SearchFilters::default(), 20, 0, FieldMask::FULL)?;
    assert_eq!(fts_default.len(), 4);
    let fts_root = sqlite_only.search("maple*", root_filters.clone(), 20, 0, FieldMask::FULL)?;
    assert_eq!(
        fts_root
            .iter()
            .map(|h| h.content.as_str())
            .collect::<Vec<_>>(),
        vec!["maplehuman"]
    );

    // Leading+trailing wildcard forces the SQLite source-table scan fallback.
    let scan_default =
        sqlite_only.search("*maple*", SearchFilters::default(), 20, 0, FieldMask::FULL)?;
    assert_eq!(scan_default.len(), 4);
    let scan_root = sqlite_only.search("*maple*", root_filters.clone(), 20, 0, FieldMask::FULL)?;
    assert_eq!(
        scan_root
            .iter()
            .map(|h| h.content.as_str())
            .collect::<Vec<_>>(),
        vec!["maplehuman"]
    );

    let browse_default =
        sqlite_only.browse_by_date(SearchFilters::default(), 10, 0, true, FieldMask::FULL)?;
    assert_eq!(browse_default.len(), 2);
    let browse_root = sqlite_only.browse_by_date(root_filters, 10, 0, true, FieldMask::FULL)?;
    assert_eq!(
        browse_root
            .iter()
            .map(|h| h.content.as_str())
            .collect::<Vec<_>>(),
        vec!["maplehuman"]
    );

    Ok(())
}

#[test]
fn gh613_pre_patch_archive_without_parent_id_filters_without_reindexing() -> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path().join("home");
    let data_dir = tmp.path().join("archive-pre012");
    let opencode_db = home.join(".local/share/opencode/opencode.db");
    create_gh613_opencode_db(&opencode_db, false)?;
    let opencode_bytes_before = fs::read(&opencode_db)?;

    isolated_cass(&home, &data_dir, "0", "0")
        .args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success();

    // Rewrite conversations metadata (both metadata_bin and metadata_json) to
    // match the exact pre-patch 0.12.0 shape (no `parent_id` key), without
    // reindexing afterwards.
    let db_path = data_dir.join("agent_search.db");
    let conn = Connection::open(db_path.to_string_lossy().as_ref())?;
    conn.execute_batch(
        "UPDATE conversations
         SET metadata_bin = NULL,
             metadata_json = '{\"session_id\":\"ses_root\",\"project_id\":\"project\",\"source\":\"sqlite\",\"opencode_schema\":\"v2\"}'
         WHERE external_id = 'ses_root';
         UPDATE conversations
         SET metadata_bin = NULL,
             metadata_json = '{\"session_id\":\"ses_child\",\"project_id\":\"project\",\"source\":\"sqlite\",\"opencode_schema\":\"v2\"}'
         WHERE external_id = 'ses_child';",
    )?;
    conn.close()?;

    let storage = FrankenStorage::open_readonly(&db_path)?;
    let convs = storage.list_conversations(10, 0)?;
    assert_eq!(convs.len(), 2);
    assert!(
        convs
            .iter()
            .all(|conv| conv.metadata_json.get("parent_id").is_none()),
        "pre-patch fixture must omit parent_id from canonical conversation metadata"
    );
    drop(storage);

    // WITHOUT reindexing: default search still returns all 3, and --root-prompts
    // resolves session_v2.parent_id read-only from opencode.db and returns ONLY maplehuman!
    let default_payload = run_search_json(&home, &data_dir, "maple", &[])?;
    assert_eq!(
        hit_contents(&default_payload),
        BTreeSet::from([
            "maplechild".to_string(),
            "maplecontext".to_string(),
            "maplehuman".to_string(),
        ])
    );

    let filtered_payload = run_search_json(&home, &data_dir, "maple", &["--root-prompts"])?;
    assert_eq!(
        hit_contents(&filtered_payload),
        BTreeSet::from(["maplehuman".to_string()])
    );
    assert_eq!(
        fs::read(&opencode_db)?,
        opencode_bytes_before,
        "zero-reindex fallback must read opencode.db strictly read-only"
    );

    Ok(())
}

fn to_normalized(slug: &str, conv: &Conversation) -> NormalizedConversation {
    NormalizedConversation {
        agent_slug: slug.to_string(),
        external_id: conv.external_id.clone(),
        title: conv.title.clone(),
        workspace: Some("/work".into()),
        source_path: conv.source_path.clone(),
        started_at: conv.started_at,
        ended_at: conv.ended_at,
        metadata: conv.metadata_json.clone(),
        messages: conv
            .messages
            .iter()
            .map(|m| NormalizedMessage {
                idx: m.idx,
                role: match &m.role {
                    MessageRole::User => "user".to_string(),
                    MessageRole::Agent => "assistant".to_string(),
                    MessageRole::Tool => "tool".to_string(),
                    MessageRole::System => "system".to_string(),
                    MessageRole::Other(other) => other.clone(),
                },
                author: m.author.clone(),
                created_at: m.created_at,
                content: m.content.clone(),
                extra: m.extra_json.clone(),
                snippets: vec![],
                invocations: vec![],
            })
            .collect(),
    }
}

#[test]
fn gh613_fresh_persisted_parent_id_filters_offline_without_opencode_db() -> Result<()> {
    let tmp = TempDir::new()?;
    let data_dir = tmp.path().join("offline-archive");
    fs::create_dir_all(&data_dir)?;
    let db_path = data_dir.join("agent_search.db");
    let index_dir = expected_index_dir(&data_dir);

    let storage = FrankenStorage::open(&db_path)?;
    let agent_id = storage.ensure_agent(&Agent {
        id: None,
        slug: "opencode".to_string(),
        name: "OpenCode".to_string(),
        version: None,
        kind: AgentKind::Cli,
    })?;
    let ws_id = storage.ensure_workspace(Path::new("/work"), None)?;

    let mut t_index = TantivyIndex::open_or_create(&index_dir)?;

    // Source paths intentionally point to a nonexistent opencode.db to prove
    // persisted metadata_json["parent_id"] works with zero external file access.
    let root_conv = Conversation {
        id: None,
        agent_slug: "opencode".to_string(),
        workspace: Some("/work".into()),
        external_id: Some("ses_root".to_string()),
        title: Some("Root".to_string()),
        source_path: "/nonexistent/opencode/opencode.db/ses_root".into(),
        started_at: Some(CREATED_AT),
        ended_at: Some(CREATED_AT + 2_000),
        approx_tokens: None,
        metadata_json: json!({
            "session_id": "ses_root",
            "source": "sqlite",
            "parent_id": null
        }),
        messages: vec![
            Message {
                id: None,
                idx: 0,
                role: MessageRole::User,
                author: None,
                created_at: Some(CREATED_AT),
                content: "maplehuman".to_string(),
                extra_json: json!({"type": "user", "session_id": "ses_root"}),
                snippets: vec![],
            },
            Message {
                id: None,
                idx: 1,
                role: MessageRole::User,
                author: None,
                created_at: Some(CREATED_AT + 1_000),
                content: "maplecontext".to_string(),
                extra_json: json!({"type": "synthetic", "session_id": "ses_root"}),
                snippets: vec![],
            },
        ],
        source_id: "local".to_string(),
        origin_host: None,
    };
    let root_outcome = storage.insert_conversation_tree(agent_id, Some(ws_id), &root_conv)?;
    t_index.add_conversation_with_id(
        &to_normalized("opencode", &root_conv),
        Some(root_outcome.conversation_id),
    )?;

    let child_conv = Conversation {
        id: None,
        agent_slug: "opencode".to_string(),
        workspace: Some("/work".into()),
        external_id: Some("ses_child".to_string()),
        title: Some("Child".to_string()),
        source_path: "/nonexistent/opencode/opencode.db/ses_child".into(),
        started_at: Some(CREATED_AT + 3_000),
        ended_at: Some(CREATED_AT + 3_000),
        approx_tokens: None,
        metadata_json: json!({
            "session_id": "ses_child",
            "source": "sqlite",
            "parent_id": "ses_root"
        }),
        messages: vec![Message {
            id: None,
            idx: 0,
            role: MessageRole::User,
            author: None,
            created_at: Some(CREATED_AT + 3_000),
            content: "maplechild".to_string(),
            extra_json: json!({"type": "user", "session_id": "ses_child"}),
            snippets: vec![],
        }],
        source_id: "local".to_string(),
        origin_host: None,
    };
    let child_outcome = storage.insert_conversation_tree(agent_id, Some(ws_id), &child_conv)?;
    t_index.add_conversation_with_id(
        &to_normalized("opencode", &child_conv),
        Some(child_outcome.conversation_id),
    )?;
    t_index.commit()?;

    let client = SearchClient::open(&index_dir, Some(&db_path))?.expect("open search client");

    // Verify unfiltered + filtered cache isolation in both directions.
    let all_first = client.search("maple", SearchFilters::default(), 20, 0, FieldMask::FULL)?;
    assert_eq!(all_first.len(), 3);

    let root_filters = SearchFilters {
        root_prompts_only: true,
        ..Default::default()
    };
    let filtered = client.search("maple", root_filters.clone(), 20, 0, FieldMask::FULL)?;
    assert_eq!(
        filtered
            .iter()
            .map(|h| h.content.as_str())
            .collect::<Vec<_>>(),
        vec!["maplehuman"]
    );

    // Repeating unfiltered after filtered must still return all 3 (no cache collision).
    let all_after = client.search("maple", SearchFilters::default(), 20, 0, FieldMask::FULL)?;
    assert_eq!(all_after.len(), 3);

    Ok(())
}

#[test]
fn gh613_skip_subagents_toggle_honors_opencode_parent_id_in_batch_and_streaming() -> Result<()> {
    for streaming in ["0", "1"] {
        let tmp = TempDir::new()?;
        let home = tmp.path().join("home");
        let opencode_db = home.join(".local/share/opencode/opencode.db");
        create_gh613_opencode_db(&opencode_db, false)?;

        // CASS_SKIP_SUBAGENTS=0 retains all three messages.
        let archive_0 = tmp.path().join(format!("archive-0-s{streaming}"));
        isolated_cass(&home, &archive_0, "0", streaming)
            .args(["index", "--full", "--json", "--data-dir"])
            .arg(&archive_0)
            .assert()
            .success();

        let conn_0 =
            Connection::open(archive_0.join("agent_search.db").to_string_lossy().as_ref())?;
        let rows_0: BTreeSet<(String, String)> = conn_0
            .query_map_collect("SELECT role, content FROM messages", &[], |row| {
                Ok((row.get_typed(0)?, row.get_typed(1)?))
            })?
            .into_iter()
            .collect();
        conn_0.close()?;
        assert_eq!(
            rows_0,
            BTreeSet::from([
                ("user".to_string(), "maplehuman".to_string()),
                ("user".to_string(), "maplecontext".to_string()),
                ("user".to_string(), "maplechild".to_string()),
            ]),
            "streaming={streaming}: CASS_SKIP_SUBAGENTS=0 must index root + synthetic + child"
        );
        assert_eq!(
            hit_contents(&run_search_json(
                &home,
                &archive_0,
                "maple",
                &["--root-prompts"]
            )?),
            BTreeSet::from(["maplehuman".to_string()])
        );

        // CASS_SKIP_SUBAGENTS=1 skips the child session (parent_id = 'ses_root')
        // while keeping the root session intact.
        let archive_1 = tmp.path().join(format!("archive-1-s{streaming}"));
        isolated_cass(&home, &archive_1, "1", streaming)
            .args(["index", "--full", "--json", "--data-dir"])
            .arg(&archive_1)
            .assert()
            .success();

        let conn_1 =
            Connection::open(archive_1.join("agent_search.db").to_string_lossy().as_ref())?;
        let rows_1: BTreeSet<(String, String)> = conn_1
            .query_map_collect("SELECT role, content FROM messages", &[], |row| {
                Ok((row.get_typed(0)?, row.get_typed(1)?))
            })?
            .into_iter()
            .collect();
        conn_1.close()?;
        assert_eq!(
            rows_1,
            BTreeSet::from([
                ("user".to_string(), "maplehuman".to_string()),
                ("user".to_string(), "maplecontext".to_string()),
            ]),
            "streaming={streaming}: CASS_SKIP_SUBAGENTS=1 must skip ses_child while retaining ses_root"
        );
        assert_eq!(
            hit_contents(&run_search_json(&home, &archive_1, "maple", &[])?),
            BTreeSet::from(["maplehuman".to_string(), "maplecontext".to_string()])
        );
        assert_eq!(
            hit_contents(&run_search_json(
                &home,
                &archive_1,
                "maple",
                &["--root-prompts"]
            )?),
            BTreeSet::from(["maplehuman".to_string()])
        );
    }

    Ok(())
}

#[test]
fn gh613_mixed_agents_root_prompts_keeps_non_opencode_roots_and_excludes_subagents() -> Result<()> {
    let tmp = TempDir::new()?;
    let data_dir = tmp.path().join("mixed-archive");
    fs::create_dir_all(&data_dir)?;
    let db_path = data_dir.join("agent_search.db");
    let index_dir = expected_index_dir(&data_dir);

    let storage = FrankenStorage::open(&db_path)?;
    let ws_id = storage.ensure_workspace(Path::new("/work"), None)?;
    let mut t_index = TantivyIndex::open_or_create(&index_dir)?;

    let mut add_conv = |slug: &str,
                        name: &str,
                        ext_id: &str,
                        source_path: &str,
                        metadata_json: Value,
                        messages: Vec<Message>|
     -> Result<()> {
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: slug.to_string(),
            name: name.to_string(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let conv = Conversation {
            id: None,
            agent_slug: slug.to_string(),
            workspace: Some("/work".into()),
            external_id: Some(ext_id.to_string()),
            title: Some(ext_id.to_string()),
            source_path: source_path.into(),
            started_at: Some(CREATED_AT),
            ended_at: Some(CREATED_AT + 1_000),
            approx_tokens: None,
            metadata_json,
            messages,
            source_id: "local".to_string(),
            origin_host: None,
        };
        let outcome = storage.insert_conversation_tree(agent_id, Some(ws_id), &conv)?;
        t_index
            .add_conversation_with_id(&to_normalized(slug, &conv), Some(outcome.conversation_id))?;
        Ok(())
    };

    let msg = |idx: i64, role: MessageRole, content: &str, extra_json: Value| Message {
        id: None,
        idx,
        role,
        author: None,
        created_at: Some(CREATED_AT + idx * 100),
        content: content.to_string(),
        extra_json,
        snippets: vec![],
    };

    add_conv(
        "opencode",
        "OpenCode",
        "oc_root",
        "/archive/opencode.db/oc_root",
        json!({"session_id": "oc_root", "parent_id": null}),
        vec![
            msg(
                0,
                MessageRole::User,
                "mapleopencode",
                json!({"type": "user"}),
            ),
            msg(
                1,
                MessageRole::User,
                "maplesynth",
                json!({"type": "synthetic"}),
            ),
        ],
    )?;
    add_conv(
        "opencode",
        "OpenCode",
        "oc_child",
        "/archive/opencode.db/oc_child",
        json!({"session_id": "oc_child", "parent_id": "oc_root"}),
        vec![msg(
            0,
            MessageRole::User,
            "mapleopencodechild",
            json!({"type": "user"}),
        )],
    )?;
    add_conv(
        "claude_code",
        "Claude Code",
        "cc_root",
        "/home/u/.claude/projects/proj/session-1.jsonl",
        json!({}),
        vec![
            msg(0, MessageRole::User, "mapleclaude", json!({})),
            msg(1, MessageRole::Agent, "mapleclaudeasst", json!({})),
        ],
    )?;
    add_conv(
        "claude_code",
        "Claude Code",
        "cc_sub",
        "/home/u/.claude/projects/proj/session-1/subagents/agent-1.jsonl",
        json!({}),
        vec![msg(0, MessageRole::User, "mapleclaudesub", json!({}))],
    )?;
    add_conv(
        "shelley",
        "Shelley",
        "sh_root",
        "/home/u/.shelley/sessions.sqlite3#sh_root",
        json!({"source": "shelley", "shelley": {"parent_conversation_id": null}}),
        vec![msg(0, MessageRole::User, "mapleshelley", json!({}))],
    )?;
    add_conv(
        "shelley",
        "Shelley",
        "sh_child",
        "/home/u/.shelley/sessions.sqlite3#sh_child",
        json!({"source": "shelley", "shelley": {"parent_conversation_id": "sh_root"}}),
        vec![msg(0, MessageRole::User, "mapleshelleysub", json!({}))],
    )?;
    add_conv(
        "codex",
        "Codex",
        "cx_root",
        "/home/u/.codex/sessions/rollout-1.jsonl",
        json!({}),
        vec![msg(0, MessageRole::User, "maplecodex", json!({}))],
    )?;

    t_index.commit()?;

    let client = SearchClient::open(&index_dir, Some(&db_path))?.expect("open search client");

    let all_hits = client.search("maple", SearchFilters::default(), 50, 0, FieldMask::FULL)?;
    assert_eq!(all_hits.len(), 9, "default search must keep all 9 hits");

    let root_hits = client.search(
        "maple",
        SearchFilters {
            root_prompts_only: true,
            ..Default::default()
        },
        50,
        0,
        FieldMask::FULL,
    )?;
    let root_contents: BTreeSet<String> = root_hits.into_iter().map(|h| h.content).collect();
    assert_eq!(
        root_contents,
        BTreeSet::from([
            "mapleclaude".to_string(),
            "maplecodex".to_string(),
            "mapleopencode".to_string(),
            "mapleshelley".to_string(),
        ])
    );

    Ok(())
}
